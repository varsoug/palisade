//! Local JSON IPC protocol between the GUI and the tray daemon.
//!
//! No passwords are carried here: the GUI stores credentials in the OS
//! keyring and the daemon reads them from there when connecting.

use crate::state::PendingPrompt;
use palisade_core::{AppConfig, ConnEvent, ConnState, TunnelInfo};
use serde::{de::Error as _, Deserialize, Deserializer, Serialize};

/// Strict mirrors of payload types owned by `palisade-core`. Core's config
/// types accept unknown fields for forward compatibility; IPC is a trust
/// boundary, so unknown members (including `password`) are rejected here.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct StrictAppConfig {
    portals: Vec<palisade_core::PortalConfig>,
    last_portal: Option<usize>,
    settings: palisade_core::Settings,
}

impl From<StrictAppConfig> for AppConfig {
    fn from(value: StrictAppConfig) -> Self {
        Self {
            portals: value.portals,
            last_portal: value.last_portal,
            settings: value.settings,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictTunnelInfo {
    gateway: String,
    ip: String,
}

fn deserialize_strict_app_config<'de, D>(deserializer: D) -> Result<AppConfig, D::Error>
where
    D: Deserializer<'de>,
{
    StrictAppConfig::deserialize(deserializer).map(AppConfig::from)
}

fn deserialize_strict_conn_state<'de, D>(deserializer: D) -> Result<ConnState, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if let serde_json::Value::String(tag) = &value {
        // Serde encodes externally tagged unit variants as a bare variant name.
        return match tag.as_str() {
            "Disconnected" => Ok(ConnState::Disconnected),
            "Authenticating" => Ok(ConnState::Authenticating),
            "Connecting" => Ok(ConnState::Connecting),
            other => Err(D::Error::custom(format!(
                "unknown ConnState variant `{other}`"
            ))),
        };
    }
    let map = value
        .as_object()
        .ok_or_else(|| D::Error::custom("expected ConnState object"))?;
    if map.len() != 1 {
        return Err(D::Error::custom("expected one ConnState variant"));
    }
    let (tag, payload) = map.iter().next().unwrap();
    fn decode<T: serde::de::DeserializeOwned>(
        payload: &serde_json::Value,
    ) -> Result<T, serde_json::Error> {
        serde_json::from_value(payload.clone())
    }
    let unit_variant = |variant| match payload {
        // Accept the equivalent one-key object form with an empty/null payload.
        serde_json::Value::Null => Ok(variant),
        serde_json::Value::Object(fields) if fields.is_empty() => Ok(variant),
        _ => Err(D::Error::custom("unexpected unit variant payload")),
    };
    let state = match tag.as_str() {
        "Disconnected" => unit_variant(ConnState::Disconnected)?,
        "Authenticating" => unit_variant(ConnState::Authenticating)?,
        "Connecting" => unit_variant(ConnState::Connecting)?,
        "Connected" => {
            let info = decode::<StrictTunnelInfo>(payload).map_err(D::Error::custom)?;
            ConnState::Connected(TunnelInfo {
                gateway: info.gateway,
                ip: info.ip,
            })
        }
        "Error" => ConnState::Error(decode::<String>(payload).map_err(D::Error::custom)?),
        other => {
            return Err(D::Error::custom(format!(
                "unknown ConnState variant `{other}`"
            )))
        }
    };
    Ok(state)
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub enum DaemonRequest {
    Connect {
        portal_index: usize,
    },
    Disconnect,
    Respond(String),
    ConfigGet,
    #[serde(deserialize_with = "deserialize_strict_app_config")]
    ConfigSave(AppConfig),
    GetState,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub enum DaemonResponse {
    #[serde(deserialize_with = "deserialize_strict_conn_state")]
    State(ConnState),
    Event(ConnEvent),
    Config(AppConfig),
    /// Ask the GUI to collect a password for this portal and store it in the
    /// OS keyring before retrying Connect. Never carries a secret.
    PromptPassword {
        portal_index: usize,
        remember: bool,
    },
    Error(String),
    Ok,
    /// A prompt owned by the daemon, replayed to every newly opened GUI.
    Prompt(PendingPrompt),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RequestEnvelope {
    pub id: u64,
    pub request: DaemonRequest,
}

pub fn decode_request(line: &str) -> Result<RequestEnvelope, serde_json::Error> {
    serde_json::from_str(line)
}

pub fn encode_response(id: u64, resp: &DaemonResponse) -> Result<String, serde_json::Error> {
    let encode = |value: String| -> Result<String, serde_json::Error> {
        serde_json::to_string(
            &serde_json::json!({ "id": id, "response": serde_json::from_str::<serde_json::Value>(&value)? }),
        )
    };
    match resp {
        DaemonResponse::Ok => encode("{\"Ok\":null}".to_string()),
        DaemonResponse::Prompt(PendingPrompt::Password { portal_index, remember }) => encode(format!("{{\"Prompt\":{{\"Password\":{{\"portal_index\":{portal_index},\"remember\":{remember}}}}}}}")),
        DaemonResponse::Prompt(PendingPrompt::Otp { message }) => encode(format!("{{\"Prompt\":{{\"Otp\":{{\"message\":{}}}}}}}", serde_json::to_string(message)?)),
        other => encode(serde_json::to_string(other)?),
    }
}

pub fn socket_path() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|dir| std::path::PathBuf::from(dir).join("palisade-daemon.sock"))
}

/// Reject connections from another user. The socket is also mode 0600, but
/// `SO_PEERCRED` is the authoritative check (it also covers inherited fds).
#[cfg(all(unix, test))]
pub fn check_peer_uid(stream: &std::os::unix::net::UnixStream) -> Result<(), String> {
    check_peer_credentials(|| {
        use nix::sys::socket::getsockopt;
        use nix::sys::socket::sockopt::PeerCredentials;
        getsockopt(stream, PeerCredentials)
            .map(|c| c.uid())
            .map_err(|e| e.to_string())
    })
}

/// Reject a tokio client from another user before it can issue a request.
#[cfg(unix)]
pub fn check_peer_tokio_uid(stream: &tokio::net::UnixStream) -> Result<(), String> {
    check_peer_credentials(|| {
        stream
            .peer_cred()
            .map(|c| c.uid())
            .map_err(|e| e.to_string())
    })
}

#[cfg(unix)]
fn check_peer_credentials(f: impl FnOnce() -> Result<u32, String>) -> Result<(), String> {
    let expected = nix::unistd::getuid();
    let peer = f().map_err(|e| format!("peer credentials: {e}"))?;
    if peer != expected.as_raw() {
        return Err(format!(
            "peer uid {peer} is not the current user {expected}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use palisade_core::{AuthMode, Backend, PortalConfig, TunnelInfo};

    fn sample_config() -> AppConfig {
        AppConfig {
            portals: vec![PortalConfig {
                name: "Work".into(),
                portal: "vpn.example.com".into(),
                username: "alice".into(),
                auth: AuthMode::Password,
                backend: Backend::Gpclient,
                reuse_credentials: true,
            }],
            last_portal: Some(0),
            ..AppConfig::default()
        }
    }

    #[test]
    fn request_variants_round_trip() {
        let cases = [
            RequestEnvelope {
                id: 7,
                request: DaemonRequest::Connect { portal_index: 3 },
            },
            RequestEnvelope {
                id: 8,
                request: DaemonRequest::Disconnect,
            },
            RequestEnvelope {
                id: 9,
                request: DaemonRequest::Respond("123456".into()),
            },
            RequestEnvelope {
                id: 10,
                request: DaemonRequest::ConfigGet,
            },
            RequestEnvelope {
                id: 11,
                request: DaemonRequest::ConfigSave(sample_config()),
            },
            RequestEnvelope {
                id: 12,
                request: DaemonRequest::GetState,
            },
        ];
        for envelope in cases {
            let line = serde_json::to_string(&envelope).unwrap();
            assert_eq!(
                decode_request(&line).unwrap(),
                envelope,
                "failed round-trip of {line}"
            );
        }
    }

    #[test]
    fn response_variants_round_trip() {
        let cases = [
            DaemonResponse::State(ConnState::Connected(TunnelInfo {
                gateway: "gw.example.com".into(),
                ip: "10.0.0.2".into(),
            })),
            DaemonResponse::State(ConnState::Error("auth failed".into())),
            DaemonResponse::Event(ConnEvent::Log("line".into())),
            DaemonResponse::Event(ConnEvent::Stage("Authenticating…".into())),
            DaemonResponse::Event(ConnEvent::Challenge("Enter OTP".into())),
            DaemonResponse::Config(sample_config()),
            DaemonResponse::PromptPassword {
                portal_index: 2,
                remember: false,
            },
            DaemonResponse::Error("bad request".into()),
            DaemonResponse::Ok,
        ];
        for response in cases {
            let line = encode_response(1, &response).unwrap();
            let decoded: DaemonResponse = serde_json::from_value(
                serde_json::from_str::<serde_json::Value>(&line).unwrap()["response"].clone(),
            )
            .unwrap();
            assert_eq!(decoded, response, "failed round-trip of {line}");
        }
    }

    #[test]
    fn conn_state_variants_round_trip() {
        let states = [
            ConnState::Disconnected,
            ConnState::Authenticating,
            ConnState::Connecting,
            ConnState::Connected(TunnelInfo {
                gateway: "gw.example.com".into(),
                ip: "10.0.0.2".into(),
            }),
            ConnState::Error("auth failed".into()),
        ];
        for state in states {
            let response = DaemonResponse::State(state.clone());
            let line = encode_response(1, &response).unwrap();
            let decoded: DaemonResponse = serde_json::from_value(
                serde_json::from_str::<serde_json::Value>(&line).unwrap()["response"].clone(),
            )
            .unwrap();
            assert_eq!(decoded, response, "failed round-trip of {line}");
        }
    }

    #[test]
    fn unit_conn_state_has_exact_externally_tagged_wire_format() {
        assert_eq!(
            encode_response(1, &DaemonResponse::State(ConnState::Disconnected)).unwrap(),
            "{\"id\":1,\"response\":{\"State\":\"Disconnected\"}}"
        );
    }

    #[test]
    fn config_save_allows_omitted_default_fields() {
        let line = r#"{"id":1,"request":{"ConfigSave":{"portals":[]}}}"#;
        assert_eq!(
            decode_request(line).unwrap(),
            RequestEnvelope {
                id: 1,
                request: DaemonRequest::ConfigSave(AppConfig {
                    portals: vec![],
                    ..AppConfig::default()
                })
            }
        );
    }

    #[test]
    fn ok_response_has_exact_wire_format() {
        assert_eq!(
            encode_response(1, &DaemonResponse::Ok).unwrap(),
            "{\"id\":1,\"response\":{\"Ok\":null}}"
        );
    }

    #[test]
    fn password_field_is_rejected() {
        let line = r#"{"id":1,"request":{"Connect":{"portal_index":0,"password":"hunter2"}}}"#;
        let err = decode_request(line).unwrap_err();
        assert!(
            err.to_string().contains("unknown field `password`"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn password_field_in_config_save_payload_is_rejected() {
        let line = r#"{"id":1,"request":{"ConfigSave":{"portals":[],"password":"hunter2"}}}"#;
        let err = decode_request(line).unwrap_err();
        assert!(
            err.to_string().contains("unknown field `password`"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn password_field_in_state_payload_is_rejected() {
        let line = r#"{"State":{"Connected":{"gateway":"gw.example.com","ip":"10.0.0.2","password":"hunter2"}}}"#;
        let err = serde_json::from_str::<DaemonResponse>(line).unwrap_err();
        assert!(
            err.to_string().contains("unknown field `password`"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn unknown_top_level_field_is_rejected() {
        let line = r#"{"id":1,"request":{"Disconnect":null},"password":"hunter2"}"#;
        assert!(decode_request(line).is_err());
    }

    #[test]
    fn respond_is_not_a_password_field() {
        // The OTP/code answer is allowed; a password named as such is not.
        assert_eq!(
            decode_request(r#"{"id":1,"request":{"Respond":"654321"}}"#).unwrap(),
            RequestEnvelope {
                id: 1,
                request: DaemonRequest::Respond("654321".into())
            }
        );
        assert!(
            decode_request(r#"{"id":1,"request":{"Respond":{"password":"hunter2"}}}"#).is_err()
        );
    }

    #[test]
    fn socket_path_uses_xdg_runtime_dir() {
        // The path is derived at call time; just assert the shape without
        // mutating process-wide environment in tests.
        if let Some(path) = socket_path() {
            let name = path.file_name().unwrap().to_str().unwrap();
            assert_eq!(name, "palisade-daemon.sock");
        }
    }

    #[cfg(unix)]
    #[test]
    fn same_user_socketpair_passes_peer_check() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        // Keep b alive so a's peer remains valid.
        assert!(super::check_peer_uid(&a).is_ok());
        let (client_std, server_std) = std::os::unix::net::UnixStream::pair().unwrap();
        client_std.set_nonblocking(true).unwrap();
        server_std.set_nonblocking(true).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let client = tokio::net::UnixStream::from_std(client_std).unwrap();
        let server = tokio::net::UnixStream::from_std(server_std).unwrap();
        assert!(super::check_peer_tokio_uid(&client).is_ok());
        drop(server);
        drop(b);
    }
}
