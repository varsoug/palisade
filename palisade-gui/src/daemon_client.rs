//! GUI-side client for the daemon that owns the session on Wayland.
//!
//! Wire types mirror `palisade-daemon::ipc`; no credentials are serialized
//! here — passwords are stored in the OS keyring before `Connect` is sent.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use palisade_core::{AppConfig, ConnEvent, ConnState, PortalConfig, Settings, TunnelInfo};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonRequest {
    Connect { portal_index: usize },
    Disconnect,
    Respond(String),
    ConfigGet,
    ConfigSave(AppConfig),
    GetState,
}

impl Serialize for DaemonRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // The daemon protocol uses explicit `{"Variant":null}` objects for
        // unit variants; serde's default is a bare `"Variant"` string.
        match self {
            Self::Connect { portal_index } => {
                serde_json::json!({ "Connect": { "portal_index": portal_index } })
                    .serialize(serializer)
            }
            Self::Disconnect | Self::ConfigGet | Self::GetState => {
                let name = match self {
                    Self::Disconnect => "Disconnect",
                    Self::ConfigGet => "ConfigGet",
                    _ => "GetState",
                };
                let mut map = serializer.serialize_map(Some(1))?;
                serde::ser::SerializeMap::serialize_entry(&mut map, name, &())?;
                serde::ser::SerializeMap::end(map)
            }
            Self::Respond(answer) => {
                let mut map = serializer.serialize_map(Some(1))?;
                serde::ser::SerializeMap::serialize_entry(&mut map, "Respond", answer)?;
                serde::ser::SerializeMap::end(map)
            }
            Self::ConfigSave(config) => {
                let mut map = serializer.serialize_map(Some(1))?;
                serde::ser::SerializeMap::serialize_entry(&mut map, "ConfigSave", config)?;
                serde::ser::SerializeMap::end(map)
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub enum DaemonPrompt {
    Password { portal_index: usize, remember: bool },
    Otp { message: String },
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub enum DaemonResponse {
    #[serde(deserialize_with = "deserialize_conn_state")]
    State(ConnState),
    Event(ConnEvent),
    #[serde(deserialize_with = "deserialize_config")]
    Config(AppConfig),
    PromptPassword {
        portal_index: usize,
        remember: bool,
    },
    /// Daemon-owned prompt replayed to a newly opened GUI.
    Prompt(DaemonPrompt),
    Error(String),
    #[serde(deserialize_with = "deserialize_ok")]
    Ok,
}

fn deserialize_conn_state<'de, D: serde::Deserializer<'de>>(d: D) -> Result<ConnState, D::Error> {
    use serde::de::Error as _;
    let value = serde_json::Value::deserialize(d)?;
    let (tag, payload) = match &value {
        serde_json::Value::String(tag) => (tag.as_str(), &serde_json::Value::Null),
        serde_json::Value::Object(map) if map.len() == 1 => {
            let (tag, payload) = map.iter().next().unwrap();
            (tag.as_str(), payload)
        }
        _ => return Err(D::Error::custom("expected ConnState tag")),
    };
    let state = match tag {
        "Disconnected" => ConnState::Disconnected,
        "Authenticating" => ConnState::Authenticating,
        "Connecting" => ConnState::Connecting,
        "Connected" => {
            let gateway = payload["gateway"]
                .as_str()
                .ok_or_else(|| D::Error::custom("missing gateway"))?;
            let ip = payload["ip"]
                .as_str()
                .ok_or_else(|| D::Error::custom("missing ip"))?;
            ConnState::Connected(TunnelInfo {
                gateway: gateway.into(),
                ip: ip.into(),
            })
        }
        "Error" => ConnState::Error(
            payload
                .as_str()
                .ok_or_else(|| D::Error::custom("missing error"))?
                .into(),
        ),
        other => return Err(D::Error::custom(format!("unknown state {other}"))),
    };
    Ok(state)
}

// Deserialize the config strictly enough to reject unknown fields is the
// daemon's job; the GUI trusts its own daemon's responses.
#[derive(Deserialize)]
struct WireConfig {
    portals: Vec<PortalConfig>,
    last_portal: Option<usize>,
    settings: Settings,
}

fn deserialize_config<'de, D: serde::Deserializer<'de>>(d: D) -> Result<AppConfig, D::Error> {
    let WireConfig {
        portals,
        last_portal,
        settings,
    } = WireConfig::deserialize(d)?;
    Ok(AppConfig {
        portals,
        last_portal,
        settings,
    })
}

// Serde emits a bare `"Ok"` for a unit variant; the daemon sends `{"Ok":null}`.
// Both are accepted so a future server using defaults still works.
fn deserialize_ok<'de, D: serde::Deserializer<'de>>(d: D) -> Result<(), D::Error> {
    use serde::de::Error as _;
    let value = serde_json::Value::deserialize(d)?;
    match value {
        serde_json::Value::String(s) if s == "Ok" => Ok(()),
        serde_json::Value::Null => Ok(()),
        _ => Err(D::Error::custom("expected Ok")),
    }
}

fn socket_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|dir| PathBuf::from(dir).join("palisade-daemon.sock"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RequestEnvelope {
    id: u64,
    request: DaemonRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ResponseEnvelope {
    id: u64,
    response: DaemonResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollResult {
    Reply(DaemonResponse),
}

pub struct DaemonPoller {
    request_tx: Sender<DaemonRequest>,
    response_rx: Receiver<PollResult>,
}

impl DaemonPoller {
    pub fn request(&self, request: DaemonRequest) -> Result<(), String> {
        self.request_tx
            .send(request)
            .map_err(|_| "daemon poller is no longer running".into())
    }

    /// Non-blocking drain of finished polls for use from an egui frame.
    pub fn try_recv(&self) -> Option<PollResult> {
        self.response_rx.try_recv().ok()
    }
}

/// The GUI half of the IPC connection. Before polling, `request` performs a
/// synchronous request/response handshake (used only by ConfigGet). Once
/// polling starts, all further requests go through `DaemonPoller` and socket
/// reads stay on the poller thread.
pub struct DaemonClient {
    writer: UnixStream,
    reader: Option<BufReader<UnixStream>>,
    next_id: Arc<AtomicU64>,
    request_tx: Option<Sender<DaemonRequest>>,
    poller: Option<JoinHandle<()>>,
}

impl DaemonClient {
    pub fn connect() -> Result<Self, String> {
        let path = socket_path().ok_or("XDG_RUNTIME_DIR is not set")?;
        let stream = UnixStream::connect(&path)
            .map_err(|e| format!("cannot reach Palisade daemon at {}: {e}", path.display()))?;
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            reader: Some(BufReader::new(
                stream.try_clone().map_err(|e| e.to_string())?,
            )),
            writer: stream,
            next_id: Arc::new(AtomicU64::new(1)),
            request_tx: None,
            poller: None,
        })
    }

    pub fn start_polling(&mut self) -> DaemonPoller {
        let (request_tx, request_rx) = mpsc::channel();
        let (response_tx, response_rx) = mpsc::channel();
        let mut reader = self.reader.take().expect("poller already started");
        let next_id = Arc::clone(&self.next_id);
        let poller = std::thread::spawn(move || {
            while let Ok(request) = request_rx.recv() {
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                let Ok(line) = serde_json::to_string(&RequestEnvelope { id, request }) else {
                    break;
                };
                let stream = reader.get_mut();
                if stream.write_all(line.as_bytes()).is_err()
                    || stream.write_all(b"\n").is_err()
                    || stream.flush().is_err()
                {
                    break;
                }
                for _ in 0..1 {
                    let envelope = match read_envelope(&mut reader) {
                        Ok(envelope) => envelope,
                        Err(_) => break,
                    };
                    if envelope.id == id {
                        let _ = response_tx.send(PollResult::Reply(envelope.response));
                        break;
                    }
                    // Stale replies are discarded; a newer request owns later IDs.
                }
            }
        });
        self.request_tx = Some(request_tx.clone());
        self.poller = Some(poller);
        DaemonPoller {
            request_tx,
            response_rx,
        }
    }

    pub fn request(&mut self, request: &DaemonRequest) -> Result<DaemonResponse, String> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let line = serde_json::to_string(&RequestEnvelope {
            id,
            request: request.clone(),
        })
        .map_err(|e| e.to_string())?;
        self.writer
            .write_all(line.as_bytes())
            .and_then(|_| self.writer.write_all(b"\n"))
            .and_then(|_| self.writer.flush())
            .map_err(|e| format!("daemon request failed: {e}"))?;
        let mut reader = self.reader.take().ok_or("daemon poller owns the socket")?;
        let result = read_envelope(&mut reader).and_then(|envelope| {
            if envelope.id == id {
                Ok(envelope.response)
            } else {
                Err(format!(
                    "daemon reply id {} does not match request id {id}",
                    envelope.id
                ))
            }
        });
        self.reader = Some(reader);
        result
    }
}

fn read_envelope(reader: &mut BufReader<UnixStream>) -> Result<ResponseEnvelope, String> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("daemon read failed: {e}"))?;
    if n == 0 {
        return Err("daemon closed the connection".into());
    }

    serde_json::from_str(line.trim_end()).map_err(|e| format!("invalid daemon response: {e}"))
}

impl Drop for DaemonClient {
    fn drop(&mut self) {
        drop(self.request_tx.take());
        if let Some(poller) = self.poller.take() {
            let _ = poller.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_shapes_match_daemon_protocol() {
        let request = DaemonRequest::Connect { portal_index: 2 };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"Connect":{"portal_index":2}}"#
        );
        assert_eq!(
            serde_json::to_string(&DaemonRequest::Respond("123456".into())).unwrap(),
            r#"{"Respond":"123456"}"#
        );
        for (request, wire) in [
            (DaemonRequest::Disconnect, r#"{"Disconnect":null}"#),
            (DaemonRequest::ConfigGet, r#"{"ConfigGet":null}"#),
            (DaemonRequest::GetState, r#"{"GetState":null}"#),
        ] {
            assert_eq!(serde_json::to_string(&request).unwrap(), wire);
        }
    }

    #[test]
    fn requests_are_serialized_with_correlation_ids() {
        let envelope = RequestEnvelope {
            id: 42,
            request: DaemonRequest::GetState,
        };
        assert_eq!(
            serde_json::to_string(&envelope).unwrap(),
            r#"{"id":42,"request":{"GetState":null}}"#
        );
        assert_eq!(
            serde_json::from_str::<ResponseEnvelope>(r#"{"id":7,"response":{"Ok":null}}"#)
                .unwrap()
                .id,
            7
        );
        assert!(serde_json::from_str::<ResponseEnvelope>(r#"{"response":{"Ok":null}}"#).is_err());
    }

    #[test]
    fn poll_results_are_consumed_from_channel_without_socket_access() {
        let (tx, rx) = mpsc::channel();
        tx.send(PollResult::Reply(DaemonResponse::State(
            ConnState::Connecting,
        )))
        .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            PollResult::Reply(DaemonResponse::State(ConnState::Connecting))
        );
    }

    #[test]
    fn state_and_prompt_responses_decode() {
        let state: DaemonResponse = serde_json::from_str(r#"{"State":"Disconnected"}"#).unwrap();
        assert_eq!(state, DaemonResponse::State(ConnState::Disconnected));
        let ok: DaemonResponse = serde_json::from_str(r#"{"Ok":null}"#).unwrap();
        assert_eq!(ok, DaemonResponse::Ok);
        let prompt: DaemonResponse =
            serde_json::from_str(r#"{"Prompt":{"Otp":{"message":"Enter OTP"}}}"#).unwrap();
        assert_eq!(
            prompt,
            DaemonResponse::Prompt(DaemonPrompt::Otp {
                message: "Enter OTP".into()
            })
        );
    }
}
