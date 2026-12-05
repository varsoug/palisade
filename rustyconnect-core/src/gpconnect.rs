//! Minimal client for the GP Connect service's desktop IPC (Windows only).
//!
//! `gpclient connect` hands the tunnel to the `GPConnect` Windows service;
//! the service exposes a credential-leased, Noise-secured WebSocket that
//! desktop clients (gpgui) use for control messages such as `Disconnect`.
//! Speaking it lets us tear the VPN down through the vendor's own path
//! instead of restarting the whole service, and read the authoritative
//! tunnel state (including the tunnel IPv4) from the attach snapshot.
//!
//! Wire protocol mirrors `crates/gpapi` in yuezk/GlobalProtect-openconnect
//! (Apache-2.0/MIT): admission pipe `\\.\pipe\GPConnect.Service` hands out a
//! `SessionCredential` frame, then `ws://127.0.0.1:<port>/ws` (port from
//! `%ProgramData%\GP Connect\gpservice.lock`, `pid:port`) carries a
//! `Noise_NNpsk0_25519_ChaChaPoly_SHA256` handshake followed by encrypted
//! JSON `ClientMessage`/`ServerMessage` envelopes.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio_tungstenite::tungstenite::Message;

const ADMISSION_PIPE: &str = r"\\.\pipe\GPConnect.Service";
const ADMISSION_REQUEST: &[u8; 4] = b"GPC1";
const NOISE_PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
const HIP_PROTOCOL_VERSION: u16 = 1;
const IO_TIMEOUT: Duration = Duration::from_secs(15);

/// Ask the running GPConnect service to disconnect the VPN. Returns Err
/// with a human-readable reason; callers fall back to restarting the
/// service. The whole exchange is bounded by [`IO_TIMEOUT`].
pub async fn request_disconnect() -> Result<(), String> {
    with_session(|mut session| async move { session.request_disconnect().await }).await
}

/// Tunnel IPv4 as reported by the service's attach snapshot
/// (`tunnelState.configuration.ipv4.address`), or None when the service
/// has no tunnel configuration yet.
pub async fn tunnel_ipv4() -> Result<Option<String>, String> {
    with_session(|mut session| async move { session.tunnel_ipv4().await }).await
}

async fn with_session<T, F, Fut>(f: F) -> Result<T, String>
where
    F: FnOnce(ServiceSession) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    tokio::time::timeout(IO_TIMEOUT, async {
        let port = service_port()?;
        // The admission pipe lease must stay open for the whole session —
        // dropping the handle revokes the credential server-side.
        let (lease, credential) = admission_credential()?;
        let session = ServiceSession::connect(port, credential, lease).await?;
        f(session).await
    })
    .await
    .map_err(|_| "GPConnect IPC timed out".to_string())?
}

fn lock_file_path() -> PathBuf {
    let program_data = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    program_data.join("GP Connect").join("gpservice.lock")
}

fn service_port() -> Result<u16, String> {
    let content = std::fs::read_to_string(lock_file_path())
        .map_err(|e| format!("cannot read gpservice.lock: {e}"))?;
    let port: u32 = content
        .trim()
        .split(':')
        .nth(1)
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| format!("bad gpservice.lock content: {:?}", content.trim()))?;
    u16::try_from(port).map_err(|_| format!("bad gpservice port: {port}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialDto {
    service_instance_id: uuid::Uuid,
    session_id: uuid::Uuid,
    /// base64-encoded 32-byte Noise PSK.
    secret: String,
    product_version: String,
    #[allow(dead_code)]
    device_anchor: Option<serde_json::Value>,
}

struct Credential {
    service_instance_id: uuid::Uuid,
    session_id: uuid::Uuid,
    secret: [u8; 32],
    product_version: String,
}

/// Open the service admission pipe, send `GPC1` and read the credential
/// frame (`u16 BE len` + JSON). Returns the open pipe handle — keep it
/// alive or the service revokes the session.
fn admission_credential() -> Result<(std::fs::File, Credential), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IMPERSONATION;

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .write(true)
        .security_qos_flags(SECURITY_IMPERSONATION);
    let mut pipe = opts
        .open(ADMISSION_PIPE)
        .map_err(|e| format!("cannot open {ADMISSION_PIPE}: {e}"))?;
    pipe.write_all(ADMISSION_REQUEST)
        .map_err(|e| format!("admission write failed: {e}"))?;

    let mut header = [0u8; 2];
    pipe.read_exact(&mut header)
        .map_err(|e| format!("admission read failed: {e}"))?;
    let len = u16::from_be_bytes(header) as usize;
    if len == 0 || len > 512 {
        return Err(format!("bad credential frame length: {len}"));
    }
    let mut payload = vec![0u8; len];
    pipe.read_exact(&mut payload)
        .map_err(|e| format!("credential read failed: {e}"))?;
    let dto: CredentialDto =
        serde_json::from_slice(&payload).map_err(|e| format!("bad credential JSON: {e}"))?;

    use base64::Engine;
    let secret_bytes = base64::engine::general_purpose::STANDARD
        .decode(&dto.secret)
        .map_err(|e| format!("bad credential secret: {e}"))?;
    let secret: [u8; 32] = secret_bytes
        .try_into()
        .map_err(|_| "credential secret is not 32 bytes".to_string())?;

    Ok((
        pipe,
        Credential {
            service_instance_id: dto.service_instance_id,
            session_id: dto.session_id,
            secret,
            product_version: dto.product_version,
        },
    ))
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct ServiceSession {
    ws: Ws,
    transport: snow::TransportState,
    /// VpnEnv snapshot delivered with `Attached` (snake_case fields —
    /// `VpnEnv` has no serde rename).
    snapshot: serde_json::Value,
    /// Admission pipe handle; the session credential is revoked when it
    /// closes, so it must live as long as `ws`/`transport` are in use.
    _lease: std::fs::File,
}

impl ServiceSession {
    async fn connect(
        port: u16,
        credential: Credential,
        lease: std::fs::File,
    ) -> Result<Self, String> {
        let url = format!("ws://127.0.0.1:{port}/ws");
        let (mut ws, _) = tokio_tungstenite::connect_async(&url)
            .await
            .map_err(|e| format!("ws connect to {url} failed: {e}"))?;

        // 1. Client prelude (plaintext JSON, snake_case fields).
        let prelude = serde_json::json!({
            "product_version": credential.product_version,
            "hip_protocol_version": HIP_PROTOCOL_VERSION,
            "service_instance_id": credential.service_instance_id,
            "session_id": credential.session_id,
        });
        ws.send(Message::Binary(prelude.to_string().into()))
            .await
            .map_err(|e| format!("prelude send failed: {e}"))?;
        let reply = Self::recv_binary(&mut ws).await?;
        let server_prelude: serde_json::Value =
            serde_json::from_slice(&reply).map_err(|e| format!("bad server prelude: {e}"))?;
        if server_prelude.get("type").and_then(|t| t.as_str()) != Some("ready") {
            return Err(format!("service rejected session: {server_prelude}"));
        }

        // 2. Noise_NNpsk0 handshake; PSK is the credential secret, prologue
        // binds product version + session ids.
        let params: snow::params::NoiseParams = NOISE_PATTERN
            .parse()
            .map_err(|_| "bad noise pattern".to_string())?;
        let mut prologue = b"GPWS\0".to_vec();
        prologue.extend_from_slice(&(credential.product_version.len() as u16).to_be_bytes());
        prologue.extend_from_slice(credential.product_version.as_bytes());
        prologue.extend_from_slice(credential.service_instance_id.as_bytes());
        prologue.extend_from_slice(credential.session_id.as_bytes());

        let mut hs = snow::Builder::new(params)
            .prologue(&prologue)
            .map_err(|e| format!("noise prologue: {e}"))?
            .psk(0, &credential.secret)
            .map_err(|e| format!("noise psk: {e}"))?
            .build_initiator()
            .map_err(|e| format!("noise initiator: {e}"))?;

        let mut buf = vec![0u8; 1024];
        let n = hs
            .write_message(&[], &mut buf)
            .map_err(|e| format!("noise write: {e}"))?;
        ws.send(Message::Binary(buf[..n].to_vec().into()))
            .await
            .map_err(|e| format!("noise first send failed: {e}"))?;
        let response = Self::recv_binary(&mut ws).await?;
        hs.read_message(&response, &mut buf)
            .map_err(|e| format!("noise read: {e}"))?;
        let transport = hs
            .into_transport_mode()
            .map_err(|e| format!("noise transport: {e}"))?;

        let mut session = Self {
            ws,
            transport,
            snapshot: serde_json::Value::Null,
            _lease: lease,
        };
        // 3. Attach; the service answers with an Attached snapshot.
        // NB: `rename_all = "camelCase"` on ClientMessage renames the
        // variant tags only — struct-variant FIELDS keep snake_case.
        session
            .send(&serde_json::json!({
                "type": "attach",
                "data": { "last_event_revision": null }
            }))
            .await?;
        session.snapshot = session.wait_attached().await?;
        Ok(session)
    }

    /// Read server messages until `Attached` arrives; returns the snapshot.
    async fn wait_attached(&mut self) -> Result<serde_json::Value, String> {
        loop {
            let msg = self.recv_message().await?;
            if msg.get("type").and_then(|t| t.as_str()) == Some("attached") {
                return Ok(msg);
            }
        }
    }

    async fn request_disconnect(&mut self) -> Result<(), String> {
        let id = uuid::Uuid::new_v4();
        self.send(&serde_json::json!({
            "type": "request",
            "data": {
                "id": id,
                "request": { "Disconnect": null }
            }
        }))
        .await?;
        loop {
            let msg = self.recv_message().await?;
            if msg.get("type").and_then(|t| t.as_str()) != Some("reply") {
                continue;
            }
            if msg.pointer("/data/id").and_then(|v| v.as_str()) != Some(id.to_string().as_str()) {
                continue;
            }
            return match msg.pointer("/data/result/type").and_then(|t| t.as_str()) {
                Some("accepted") => Ok(()),
                _ => Err(format!("disconnect rejected: {msg}")),
            };
        }
    }

    /// `snapshot.tunnel_state.configuration.ipv4.address` — VpnEnv fields
    /// are snake_case, TunnelConfiguration's are camelCase.
    async fn tunnel_ipv4(&mut self) -> Result<Option<String>, String> {
        Ok(self
            .snapshot
            .pointer("/data/snapshot/tunnel_state/configuration/ipv4/address")
            .and_then(|v| v.as_str())
            .map(str::to_string))
    }

    async fn send(&mut self, message: &serde_json::Value) -> Result<(), String> {
        let plaintext = serde_json::to_vec(message).map_err(|e| e.to_string())?;
        let sealed = seal(&mut self.transport, &plaintext)?;
        self.ws
            .send(Message::Binary(sealed.into()))
            .await
            .map_err(|e| format!("ws send failed: {e}"))
    }

    async fn recv_message(&mut self) -> Result<serde_json::Value, String> {
        let frame = Self::recv_binary(&mut self.ws).await?;
        let plaintext = open(&mut self.transport, &frame)?;
        serde_json::from_slice(&plaintext).map_err(|e| format!("bad service message: {e}"))
    }

    async fn recv_binary(ws: &mut Ws) -> Result<Vec<u8>, String> {
        loop {
            match ws.next().await {
                Some(Ok(Message::Binary(data))) => return Ok(data.to_vec()),
                Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(other)) => return Err(format!("unexpected non-binary frame: {other:?}")),
                Some(Err(e)) => return Err(format!("ws read failed: {e}")),
                None => return Err("ws closed by service".into()),
            }
        }
    }
}

fn seal(transport: &mut snow::TransportState, message: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = vec![0u8; message.len() + 16];
    let n = transport
        .write_message(message, &mut out)
        .map_err(|e| format!("noise encrypt: {e}"))?;
    out.truncate(n);
    Ok(out)
}

fn open(transport: &mut snow::TransportState, message: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = vec![0u8; message.len()];
    let n = transport
        .read_message(message, &mut out)
        .map_err(|e| format!("noise decrypt: {e}"))?;
    out.truncate(n);
    Ok(out)
}
