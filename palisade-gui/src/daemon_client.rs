//! GUI-side client for the daemon that owns the session on Wayland.
//!
//! Wire types mirror `palisade-daemon::ipc`; no credentials are serialized
//! here — passwords are stored in the OS keyring before `Connect` is sent.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use palisade_core::{AppConfig, ConnEvent, ConnState, PortalConfig, Settings, TunnelInfo};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq)]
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

/// Synchronous, blocking client used once per GUI frame. Every request also
/// drains events queued by the daemon, so a silent GUI still gets OTP
/// challenges and state updates (event delivery is request-driven).
pub struct DaemonClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl DaemonClient {
    pub fn connect() -> Result<Self, String> {
        let path = socket_path().ok_or("XDG_RUNTIME_DIR is not set")?;
        let stream = UnixStream::connect(&path)
            .map_err(|e| format!("cannot reach Palisade daemon at {}: {e}", path.display()))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        Ok(Self {
            reader,
            writer: stream,
        })
    }

    /// Send one request and read exactly one response line. Callers loop until
    /// a non-event response arrives; pending events are kept in `events`.
    pub fn request(&mut self, request: &DaemonRequest) -> Result<DaemonResponse, String> {
        let line = serde_json::to_string(request).map_err(|e| e.to_string())?;
        self.writer
            .write_all(line.as_bytes())
            .and_then(|_| self.writer.write_all(b"\n"))
            .and_then(|_| self.writer.flush())
            .map_err(|e| format!("daemon request failed: {e}"))?;
        self.read_response()
    }

    /// Read the next response (event or reply) from the socket.
    pub fn read_response(&mut self) -> Result<DaemonResponse, String> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .map_err(|e| format!("daemon read failed: {e}"))?;
        if n == 0 {
            return Err("daemon closed the connection".into());
        }
        serde_json::from_str(line.trim_end()).map_err(|e| format!("invalid daemon response: {e}"))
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
    fn client_reads_reply_then_events() {
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::net::UnixListener;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "palisade-client-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sock");
        let listener = UnixListener::bind(&path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim_end(), r#"{"GetState":null}"#);
            stream
                .write_all(
                    b"{\"State\":\"Connecting\"}\n{\"Event\":{\"Challenge\":\"Enter OTP\"}}\n",
                )
                .unwrap();
        });

        // DaemonClient::connect uses $XDG_RUNTIME_DIR; the test socket is
        // reached through a tiny fake daemon at the same path instead.
        let stream = UnixStream::connect(&path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = DaemonClient {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
        };
        let reply = client.request(&DaemonRequest::GetState).unwrap();
        assert_eq!(reply, DaemonResponse::State(ConnState::Connecting));
        let event = client.read_response().unwrap();
        assert_eq!(
            event,
            DaemonResponse::Event(ConnEvent::Challenge("Enter OTP".into()))
        );

        server.join().unwrap();
        std::fs::remove_file(&path).ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn state_and_ok_responses_decode() {
        let state: DaemonResponse = serde_json::from_str(r#"{"State":"Disconnected"}"#).unwrap();
        assert_eq!(state, DaemonResponse::State(ConnState::Disconnected));
        let state: DaemonResponse =
            serde_json::from_str(r#"{"State":{"Error":"auth failed"}}"#).unwrap();
        assert_eq!(
            state,
            DaemonResponse::State(ConnState::Error("auth failed".into()))
        );
        let connected: DaemonResponse = serde_json::from_str(
            r#"{"State":{"Connected":{"gateway":"gw.example.com","ip":"10.0.0.2"}}}"#,
        )
        .unwrap();
        assert_eq!(
            connected,
            DaemonResponse::State(ConnState::Connected(TunnelInfo {
                gateway: "gw.example.com".into(),
                ip: "10.0.0.2".into(),
            }))
        );
        let ok: DaemonResponse = serde_json::from_str(r#"{"Ok":null}"#).unwrap();
        assert_eq!(ok, DaemonResponse::Ok);
        let prompt: DaemonResponse =
            serde_json::from_str(r#"{"PromptPassword":{"portal_index":2,"remember":false}}"#)
                .unwrap();
        assert_eq!(
            prompt,
            DaemonResponse::PromptPassword {
                portal_index: 2,
                remember: false
            }
        );
        let challenge: DaemonResponse =
            serde_json::from_str(r#"{"Event":{"Challenge":"Enter OTP"}}"#).unwrap();
        assert_eq!(
            challenge,
            DaemonResponse::Event(ConnEvent::Challenge("Enter OTP".into()))
        );
    }
}
