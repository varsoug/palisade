//! Daemon-owned session, config, and prompt state.
//!
//! The daemon is the sole authority for the config and the VPN session. The
//! GUI sends a portal *index*; credentials are read from the OS keyring here
//! so no secret ever crosses the IPC socket.

use std::io;

use serde::{Deserialize, Serialize};

use palisade_core::{AppConfig, AuthMode, ConnEvent, Session};
#[cfg(test)]
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use crate::ipc::{DaemonRequest, DaemonResponse};

/// A prompt owned by the daemon, replayed to any GUI that connects.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub enum PendingPrompt {
    /// Password auth has no keyring entry. The GUI must store it and retry;
    /// the password itself is never sent over IPC.
    Password { portal_index: usize, remember: bool },
    /// OTP challenge text from the portal; the answer goes through `Respond`.
    Otp { message: String },
}

/// Everything that must outlive a GUI window.
pub struct DaemonState {
    pub config: AppConfig,
    pub session: Session,
    pub events: UnboundedReceiver<ConnEvent>,
    pub pending_prompt: Option<PendingPrompt>,
    #[cfg(test)]
    test_event_tx: UnboundedSender<ConnEvent>,
    /// Injectable in tests; production uses `palisade_core::get_password`.
    keyring_password: fn(&str, &str) -> Option<String>,
    /// Injectable in tests; production uses `AppConfig::save`.
    save_config: fn(&AppConfig) -> io::Result<()>,
    /// Kept alive for the daemon lifetime so the helper watches this process.
    _helper: Option<HelperGuard>,
}

#[cfg(test)]
pub(crate) fn no_helper() -> Option<HelperGuard> {
    Some(HelperGuard)
}

fn default_keyring_password(portal: &str, username: &str) -> Option<String> {
    palisade_core::get_password(portal, username)
}

fn default_save_config(config: &AppConfig) -> io::Result<()> {
    config.save()
}

impl DaemonState {
    #[cfg(unix)]
    pub fn new(config: AppConfig) -> io::Result<Self> {
        Self::new_with(
            config,
            start_helper_with_daemon_pid,
            default_keyring_password,
            default_save_config,
        )
    }

    #[cfg(not(unix))]
    pub fn new(config: AppConfig) -> io::Result<Self> {
        Self::new_with(
            config,
            no_op_start_helper,
            default_keyring_password,
            default_save_config,
        )
    }

    fn new_with(
        config: AppConfig,
        start_helper: fn() -> Option<HelperGuard>,
        keyring_password: fn(&str, &str) -> Option<String>,
        save_config: fn(&AppConfig) -> io::Result<()>,
    ) -> io::Result<Self> {
        let helper = start_helper().ok_or_else(|| {
            io::Error::other("privileged helper is unavailable; refusing daemon mode")
        })?;
        let (event_tx, events) = mpsc::unbounded_channel();
        let session = Session::spawn(event_tx.clone())?;
        Ok(Self {
            config,
            session,
            events,
            pending_prompt: None,
            #[cfg(test)]
            test_event_tx: event_tx,
            keyring_password,
            save_config,
            _helper: Some(helper),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_tests(config: AppConfig) -> io::Result<DaemonState> {
        Self::new_with(
            config,
            no_helper,
            default_keyring_password,
            default_save_config,
        )
    }

    /// Handle one IPC request. Errors become responses, never panics.
    pub fn handle(&mut self, req: DaemonRequest) -> DaemonResponse {
        match req {
            DaemonRequest::Connect { portal_index } => self.connect(portal_index),
            DaemonRequest::Disconnect => {
                self.pending_prompt = None;
                self.session.disconnect();
                DaemonResponse::Ok
            }
            DaemonRequest::Respond(answer) => {
                if !matches!(self.pending_prompt, Some(PendingPrompt::Otp { .. })) {
                    return DaemonResponse::Error("no OTP prompt is pending".into());
                }
                self.pending_prompt = None;
                match self.session.respond(&answer) {
                    Ok(()) => DaemonResponse::Ok,
                    Err(e) => DaemonResponse::Error(e),
                }
            }
            DaemonRequest::ConfigGet => DaemonResponse::Config(self.config.clone()),
            DaemonRequest::ConfigSave(config) => {
                if let Err(e) = (self.save_config)(&config) {
                    return DaemonResponse::Error(format!("save config: {e}"));
                }
                self.config = config;
                self.pending_prompt = None;
                DaemonResponse::Ok
            }
            DaemonRequest::GetState => {
                if let Some(prompt) = &self.pending_prompt {
                    DaemonResponse::Prompt(prompt.clone())
                } else {
                    DaemonResponse::State(self.session.state())
                }
            }
        }
    }

    fn connect(&mut self, portal_index: usize) -> DaemonResponse {
        let Some(portal) = self.config.portals.get(portal_index).cloned() else {
            return DaemonResponse::Error(format!("unknown portal index {portal_index}"));
        };
        let password = if portal.auth == AuthMode::Password {
            match (self.keyring_password)(&portal.portal, &portal.username) {
                Some(password) => Some(password),
                None => {
                    self.pending_prompt = Some(PendingPrompt::Password {
                        portal_index,
                        remember: portal.reuse_credentials,
                    });
                    return DaemonResponse::PromptPassword {
                        portal_index,
                        remember: portal.reuse_credentials,
                    };
                }
            }
        } else {
            None
        };
        self.config.last_portal = Some(portal_index);
        let _ = (self.save_config)(&self.config);
        self.pending_prompt = None;
        let bin = self.config.settings.bin_for(&portal.backend);
        match self.session.connect(portal, password, bin) {
            Ok(()) => DaemonResponse::Ok,
            Err(e) => DaemonResponse::Error(e),
        }
    }

    /// Drain parsed session events into IPC responses, keeping prompt state.
    pub fn drain_events(&mut self, limit: usize) -> Vec<DaemonResponse> {
        let mut responses = Vec::new();
        while responses.len() < limit {
            let Ok(event) = self.events.try_recv() else {
                break;
            };
            if let ConnEvent::Challenge(message) = &event {
                if self.pending_prompt.is_none() {
                    self.pending_prompt = Some(PendingPrompt::Otp {
                        message: message.clone(),
                    });
                }
            }
            responses.push(DaemonResponse::Event(event));
        }
        responses
    }

    /// Addressed to the session worker without exposing the sender publicly.
    #[cfg(test)]
    pub fn challenge_event(&self, message: String) {
        let _ = self.test_event_tx.send(ConnEvent::Challenge(message));
    }
}

/// Pass the daemon's own PID to the privileged helper so it stays up while
/// GUI windows come and go. Mirrors `palisade-gui::privilege::start_helper`.
#[cfg(unix)]
fn start_helper_with_pid(owner_pid: u32) -> Option<HelperGuard> {
    use std::process::{Command, Stdio};

    const HELPER_BIN: &str = "/usr/local/libexec/palisade-helper";

    if !std::path::Path::new(HELPER_BIN).exists() {
        return None;
    }
    let base = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", nix::unistd::getuid()));
    let socket_path = format!("{base}/palisade-helper.sock");
    let _child = Command::new("pkexec")
        .arg(HELPER_BIN)
        .arg(&socket_path)
        .arg(owner_pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| tracing::info!("could not start privileged helper: {e}"))
        .ok()?;
    for _ in 0..40 {
        if std::path::Path::new(&socket_path).exists() {
            return Some(HelperGuard);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    tracing::info!("privileged helper did not create its socket");
    Some(HelperGuard)
}

#[cfg(unix)]
pub fn start_helper_with_daemon_pid() -> Option<HelperGuard> {
    start_helper_with_pid(std::process::id())
}

/// Kept alive for the daemon's lifetime; the helper watches the daemon PID.
#[cfg(unix)]
pub struct HelperGuard;

#[cfg(not(unix))]
pub fn start_helper_with_daemon_pid() -> Option<()> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use palisade_core::{Backend, PortalConfig};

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

    fn no_helper() -> Option<HelperGuard> {
        Some(HelperGuard)
    }
    fn failed_helper() -> Option<HelperGuard> {
        None
    }
    fn no_password(_: &str, _: &str) -> Option<String> {
        None
    }
    fn stored_password(_: &str, _: &str) -> Option<String> {
        Some("secret-from-keyring".into())
    }
    fn no_save(_: &AppConfig) -> io::Result<()> {
        Ok(())
    }

    fn state_with_config(
        config: AppConfig,
        keyring: fn(&str, &str) -> Option<String>,
    ) -> DaemonState {
        DaemonState::new_with(config, no_helper, keyring, no_save).unwrap()
    }

    fn state(keyring: fn(&str, &str) -> Option<String>) -> DaemonState {
        state_with_config(sample_config(), keyring)
    }

    /// Two portals: index 0 is the original, index 1 is a distinct portal
    /// that a `ConfigSave` test can retain.
    fn two_portal_config() -> AppConfig {
        let mut config = sample_config();
        config.portals.push(PortalConfig {
            name: "Other".into(),
            portal: "vpn2.example.com".into(),
            username: "bob".into(),
            auth: AuthMode::Password,
            backend: Backend::Gpclient,
            reuse_credentials: false,
        });
        config
    }

    #[test]
    fn helper_startup_failure_prevents_daemon_state_creation() {
        let result = DaemonState::new_with(sample_config(), failed_helper, no_password, no_save);
        assert!(
            result.is_err(),
            "daemon mode must not advertise without helper"
        );
    }

    #[test]
    fn helper_is_started_before_daemon_state_is_published() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static STARTED: AtomicBool = AtomicBool::new(false);
        fn recording_helper() -> Option<HelperGuard> {
            STARTED.store(true, Ordering::SeqCst);
            Some(HelperGuard)
        }
        STARTED.store(false, Ordering::SeqCst);
        let state =
            DaemonState::new_with(sample_config(), recording_helper, no_password, no_save).unwrap();
        assert!(STARTED.load(Ordering::SeqCst));
        assert!(state._helper.is_some());
    }

    #[test]
    fn get_state_replays_pending_password_prompt() {
        let mut state = state(no_password);
        assert!(matches!(
            state.handle(DaemonRequest::Connect { portal_index: 0 }),
            DaemonResponse::PromptPassword { .. }
        ));
        assert_eq!(
            state.handle(DaemonRequest::GetState),
            DaemonResponse::Prompt(PendingPrompt::Password {
                portal_index: 0,
                remember: true
            })
        );
    }

    #[test]
    fn get_state_replays_pending_otp_prompt() {
        let mut state = state(no_password);
        state.challenge_event("Enter OTP".into());
        let _ = state.drain_events(8);
        assert_eq!(
            state.handle(DaemonRequest::GetState),
            DaemonResponse::Prompt(PendingPrompt::Otp {
                message: "Enter OTP".into()
            })
        );
    }

    #[test]
    fn connect_rejects_unknown_portal_index() {
        let mut state = state(no_password);
        let response = state.handle(DaemonRequest::Connect { portal_index: 99 });
        assert!(matches!(response, DaemonResponse::Error(_)), "{response:?}");
        assert!(state.pending_prompt.is_none());
    }

    #[test]
    fn connect_requires_keyring_password() {
        // The wire format has no password field; the daemon must refuse to
        // connect until the GUI stores the credential in the OS keyring.
        assert!(crate::ipc::decode_request(
            r#"{"Connect":{"portal_index":0,"password":"hunter2"}}"#
        )
        .is_err());
        let mut state = state(no_password);
        let response = state.handle(DaemonRequest::Connect { portal_index: 0 });
        assert_eq!(
            response,
            DaemonResponse::PromptPassword {
                portal_index: 0,
                remember: true
            }
        );
        assert!(!crate::ipc::encode_response(1, &response)
            .unwrap()
            .contains("hunter2"));
        assert_eq!(
            state.pending_prompt,
            Some(PendingPrompt::Password {
                portal_index: 0,
                remember: true
            })
        );
    }

    #[test]
    fn respond_is_rejected_for_password_prompt() {
        let mut state = state(no_password);
        assert!(matches!(
            state.handle(DaemonRequest::Connect { portal_index: 0 }),
            DaemonResponse::PromptPassword { .. }
        ));
        // A client must never be able to supply a password through Respond,
        // even when a password prompt is pending.
        assert_eq!(
            state.handle(DaemonRequest::Respond("hunter2".into())),
            DaemonResponse::Error("no OTP prompt is pending".into())
        );
        assert_eq!(
            state.pending_prompt,
            Some(PendingPrompt::Password {
                portal_index: 0,
                remember: true
            })
        );
    }

    #[test]
    fn respond_is_accepted_only_for_otp_prompt() {
        let mut state = state(no_password);
        assert_eq!(
            state.handle(DaemonRequest::Respond("123456".into())),
            DaemonResponse::Error("no OTP prompt is pending".into())
        );
        state.challenge_event("Enter the one-time code".into());
        let _ = state.drain_events(256);
        assert_eq!(
            state.handle(DaemonRequest::Respond("123456".into())),
            DaemonResponse::Ok
        );
        assert!(state.pending_prompt.is_none());
        assert_eq!(
            state.handle(DaemonRequest::Respond("654321".into())),
            DaemonResponse::Error("no OTP prompt is pending".into())
        );
    }

    #[test]
    fn missing_password_honors_reuse_credentials() {
        let mut config = sample_config();
        config.portals[0].reuse_credentials = false;
        let mut state = state_with_config(config, no_password);
        let _ = state.handle(DaemonRequest::Connect { portal_index: 0 });
        assert_eq!(
            state.pending_prompt,
            Some(PendingPrompt::Password {
                portal_index: 0,
                remember: false
            })
        );
    }

    #[test]
    fn connect_reads_password_from_keyring() {
        let mut state = state(stored_password);
        let response = state.handle(DaemonRequest::Connect { portal_index: 0 });
        assert_eq!(response, DaemonResponse::Ok);
        assert!(state.pending_prompt.is_none());
    }

    #[test]
    fn pending_prompt_survives_gui_disconnect() {
        let mut state = state(no_password);
        let _ = state.handle(DaemonRequest::Connect { portal_index: 0 });
        // Drop a GUI-like event receiver and spawn a fresh one; prompt state
        // belongs to the daemon, not to the connection.
        drop(std::mem::replace(
            &mut state.events,
            mpsc::unbounded_channel().1,
        ));
        let (tx, rx) = mpsc::unbounded_channel();
        state.test_event_tx = tx;
        state.events = rx;
        assert_eq!(
            state.pending_prompt,
            Some(PendingPrompt::Password {
                portal_index: 0,
                remember: true
            })
        );
        assert!(matches!(
            state.handle(DaemonRequest::Disconnect),
            DaemonResponse::Ok
        ));
    }

    #[test]
    fn challenge_event_sets_otp_prompt_and_survives_reconnect() {
        let mut state = state(no_password);
        state.challenge_event("Enter the one-time code".into());
        let responses = state.drain_events(256);
        assert!(
            responses.contains(&DaemonResponse::Event(ConnEvent::Challenge(
                "Enter the one-time code".into()
            )))
        );
        assert_eq!(
            state.pending_prompt,
            Some(PendingPrompt::Otp {
                message: "Enter the one-time code".into()
            })
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        state.events = rx;
        assert_eq!(
            state.pending_prompt,
            Some(PendingPrompt::Otp {
                message: "Enter the one-time code".into()
            })
        );
    }

    #[test]
    fn config_save_updates_portal_index() {
        let config = two_portal_config();
        let mut expected = config.clone();
        expected.portals.remove(0);
        let mut state = state_with_config(config, stored_password);
        assert_eq!(
            state.handle(DaemonRequest::ConfigSave(expected)),
            DaemonResponse::Ok
        );
        assert_eq!(state.config.portals.len(), 1);
        assert_ne!(state.config.portals[0].portal, "vpn.example.com");
        assert_eq!(state.config.portals[0].portal, "vpn2.example.com");
        // The old index 1 must be unknown, and index 0 must now resolve to
        // the stored portal via the keyring stub rather than any stale index.
        assert!(matches!(
            state.handle(DaemonRequest::Connect { portal_index: 1 }),
            DaemonResponse::Error(_)
        ));
        assert!(matches!(
            state.handle(DaemonRequest::Connect { portal_index: 0 }),
            DaemonResponse::Ok
        ));
    }
}
