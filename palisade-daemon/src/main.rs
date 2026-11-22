//! Long-lived unprivileged daemon that owns the VPN session and tray icon
//! when the GUI window is closed on Wayland.
//!
//! This task owns the long-lived Session, config, and prompt state; the IPC
//! listener accepts requests from disposable GUI windows.

mod ipc;
mod state;
mod tray;

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex, RwLock};

use ipc::{decode_request, encode_response, socket_path, DaemonResponse};
use state::DaemonState;

/// Enough history for a GUI that reconnects after all windows were closed to
/// still see the OTP challenge that arrived while nobody was listening.
const EVENT_BACKLOG: usize = 256;

/// daemon-owned event history; every client reads from its own cursor, so a
/// slow or closed GUI never consumes events for the others.
#[derive(Default)]
struct EventLog {
    events: RwLock<VecDeque<DaemonResponse>>,
    next_id: u64,
}
impl EventLog {
    fn new() -> Self {
        Self {
            events: RwLock::new(VecDeque::new()),
            next_id: 0,
        }
    }

    /// Non-destructive view for tests checking that the pump has published.
    #[cfg(test)]
    fn peek(&self) -> Vec<DaemonResponse> {
        self.events
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn publish(&mut self, responses: Vec<DaemonResponse>) {
        let mut events = self.events.write().unwrap_or_else(|e| e.into_inner());
        for response in responses {
            self.next_id += 1;
            if events.len() == EVENT_BACKLOG {
                events.pop_front();
            }
            events.push_back(response);
        }
    }

    fn since(&self, cursor: &mut u64) -> Vec<DaemonResponse> {
        let events = self.events.read().unwrap_or_else(|e| e.into_inner());
        let oldest = self.next_id.saturating_sub(events.len() as u64);
        if *cursor < oldest {
            *cursor = oldest;
        }
        let mut out = Vec::new();
        for (offset, event) in events.iter().enumerate() {
            let id = oldest + offset as u64;
            if id >= *cursor {
                out.push(event.clone());
                *cursor = id + 1;
            }
        }
        out
    }
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn main() {
    if let Err(e) = run() {
        eprintln!("palisade-daemon: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let path = socket_path().ok_or("XDG_RUNTIME_DIR is not set")?;
    // Another daemon may already own the socket; never unlink a live one.
    if std::os::unix::net::UnixStream::connect(&path).is_ok() {
        return Ok(());
    }
    let config = palisade_core::AppConfig::load();
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let want_tray = wayland && config.settings.close_to_tray;
    let daemon_tray = if want_tray {
        let tray = tray::TrayHandle::start()
            .ok_or("no StatusNotifier host: close-to-tray is unavailable")?;
        Some(Arc::new(tray))
    } else {
        None
    };

    #[cfg(unix)]
    {
        let shared = Arc::new(match DaemonState::new(config.clone()) {
            Ok(state) => Mutex::new(state),
            Err(e) => return Err(format!("initialise daemon state: {e}")),
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("create tokio runtime: {e}"))?;
        runtime.block_on(async {
            if path.exists() {
                std::fs::remove_file(&path).map_err(|e| format!("remove stale socket: {e}"))?;
            }
            let listener =
                tokio::net::UnixListener::bind(&path).map_err(|e| format!("bind socket: {e}"))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("protect socket: {e}"))?;
            let events = Arc::new(Mutex::new(EventLog::new()));
            let pump_state = Arc::clone(&shared);
            let pump_events = Arc::clone(&events);
            std::thread::spawn(move || pump_events_loop(pump_state, pump_events));
            if let Some(tray) = daemon_tray {
                let tray_state = Arc::clone(&shared);
                let theme = config.settings.theme;
                std::thread::spawn(move || tray_loop(tray_state, tray, theme));
            }
            serve(listener, &shared, events).await
        })
    }

    #[cfg(not(unix))]
    {
        let _ = path;
        Err("palisade-daemon requires a Unix socket".to_string())
    }
}

#[cfg(unix)]
fn pump_events_loop(shared: Arc<Mutex<DaemonState>>, events: Arc<Mutex<EventLog>>) {
    loop {
        let drained = {
            let mut state = match shared.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            state.drain_events(EVENT_BACKLOG)
        };
        if !drained.is_empty() {
            let mut log = match events.lock() {
                Ok(log) => log,
                Err(poisoned) => poisoned.into_inner(),
            };
            log.publish(drained);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
#[cfg(unix)]
fn tray_loop(
    shared: Arc<Mutex<DaemonState>>,
    tray: Arc<tray::TrayHandle>,
    theme: palisade_core::Theme,
) {
    let cached_dark = std::cell::Cell::new(tray::prefers_dark(theme));
    let mut last_theme_check = std::time::Instant::now();
    loop {
        if last_theme_check.elapsed() >= std::time::Duration::from_secs(1) {
            cached_dark.set(tray::prefers_dark(theme));
            last_theme_check = std::time::Instant::now();
        }
        {
            let state = shared.lock().unwrap_or_else(|e| e.into_inner());
            let conn = state.session.state();
            tray.set_state(tray::TrayState::from_conn(&conn), cached_dark.get());
        }
        for action in tray.take_actions() {
            use tray::ActionKind;
            match action.kind {
                ActionKind::ShowWindow => spawn_gui(action.token.as_deref(), None),
                ActionKind::Connect => {
                    let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(idx) = state
                        .config
                        .last_portal
                        .filter(|&i| i < state.config.portals.len())
                    {
                        let response =
                            state.handle(ipc::DaemonRequest::Connect { portal_index: idx });
                        if let DaemonResponse::PromptPassword {
                            portal_index,
                            remember,
                        } = response
                        {
                            // No GUI is present to answer the prompt: spawn
                            // one that asks for the password locally and
                            // stores it in the OS keyring before retrying.
                            drop(state);
                            spawn_gui(None, Some((portal_index, remember)));
                        }
                    }
                }
                ActionKind::Disconnect => {
                    let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = state.handle(ipc::DaemonRequest::Disconnect);
                }
                ActionKind::Quit => {
                    {
                        let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = state.handle(ipc::DaemonRequest::Disconnect);
                    }
                    std::process::exit(0);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Spawn a fresh GUI window from the tray. The XDG activation token must be
/// handed to the new process before it creates its Wayland surface.
#[cfg(unix)]
fn spawn_gui(token: Option<&str>, password_prompt: Option<(usize, bool)>) {
    use std::process::Command;

    let gui = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("palisade")));
    let Some(gui) = gui else {
        tracing::info!("cannot locate the palisade GUI binary");
        return;
    };
    let mut command = Command::new(gui);
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        command.env("XDG_ACTIVATION_TOKEN", token);
    }
    if let Some((index, remember)) = password_prompt {
        command
            .env("PALISADE_PASSWORD_PORTAL", index.to_string())
            .env(
                "PALISADE_PASSWORD_REMEMBER",
                if remember { "1" } else { "0" },
            );
    }
    if let Err(e) = command.spawn() {
        tracing::info!("cannot reopen GUI from tray: {e}");
    }
}

#[cfg(unix)]
async fn serve(
    listener: tokio::net::UnixListener,
    shared: &Arc<Mutex<DaemonState>>,
    events: Arc<Mutex<EventLog>>,
) -> Result<(), String> {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                if let Err(e) = ipc::check_peer_tokio_uid(&stream) {
                    eprintln!("palisade-daemon: rejecting client: {e}");
                    continue;
                }
                let shared = Arc::clone(shared);
                let events = Arc::clone(&events);
                std::thread::spawn(move || {
                    if let Err(e) = handle_client(stream, &shared, events) {
                        eprintln!("palisade-daemon: connection error: {e}");
                    }
                });
            }
            Err(e) => eprintln!("palisade-daemon: accept failed: {e}"),
        }
    }
}

#[cfg(unix)]
fn handle_client(
    stream: tokio::net::UnixStream,
    shared: &Arc<Mutex<DaemonState>>,
    events: Arc<Mutex<EventLog>>,
) -> Result<(), String> {
    let stream = stream
        .into_std()
        .map_err(|e| format!("accept stream: {e}"))?;
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("accept stream: {e}"))?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut writer = stream;
    let mut line = String::new();
    let mut cursor = 0u64;
    // Each request is answered directly before its per-client event backlog is
    // flushed. The first response therefore always matches the first request;
    // the GUI handshake can ConfigGet without an event aborting it.

    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;

        if n == 0 {
            return Ok(());
        }
        let (id, response) = {
            let mut state = match shared.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            match decode_request(line.trim_end()) {
                Ok(envelope) => (envelope.id, state.handle(envelope.request)),
                Err(e) => (0, DaemonResponse::Error(format!("invalid request: {e}"))),
            }
        };
        // Nothing above holds the daemon-wide mutex while writing to the
        // socket: a slow client must never block the other clients.
        write_response(&mut writer, id, response)?;
        relay_events(&events, &mut cursor, &mut writer)?;
    }
}

#[cfg(unix)]
fn relay_events(
    events: &Arc<Mutex<EventLog>>,
    cursor: &mut u64,
    writer: &mut std::os::unix::net::UnixStream,
) -> Result<(), String> {
    let pending = {
        let log = match events.lock() {
            Ok(log) => log,
            Err(poisoned) => poisoned.into_inner(),
        };
        log.since(cursor)
    };
    for event in pending {
        write_response(writer, 0, event)?;
    }
    Ok(())
}

#[cfg(unix)]
fn write_response(
    writer: &mut std::os::unix::net::UnixStream,
    id: u64,
    response: DaemonResponse,
) -> Result<(), String> {
    writeln!(
        writer,
        "{}",
        encode_response(id, &response).map_err(|e| e.to_string())?
    )
    .map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::time::Duration;

    use tokio::runtime;

    #[test]
    fn silent_client_does_not_block_later_clients() {
        let dir = std::env::temp_dir().join(format!(
            "palisade-daemon-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("sock");

        let (ready_tx, ready_rx) = mpsc::channel();
        let path_for_server = path.clone();
        let server = std::thread::spawn(move || {
            let state = Arc::new(Mutex::new(
                DaemonState::new_for_tests(palisade_core::AppConfig::default()).unwrap(),
            ));
            let runtime = runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let listener = {
                let _guard = runtime.enter();
                tokio::net::UnixListener::bind(&path_for_server).unwrap()
            };
            let events = Arc::new(Mutex::new(EventLog::new()));
            let pump_state = Arc::clone(&state);
            let pump_events = Arc::clone(&events);
            std::thread::spawn(move || pump_events_loop(pump_state, pump_events));
            ready_tx.send(()).unwrap();
            runtime.block_on(serve(listener, &state, events)).ok();
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // First client connects and deliberately stays silent.
        let _silent = UnixStream::connect(&path).unwrap();
        let mut active = UnixStream::connect(&path).unwrap();
        active
            .set_read_timeout(Some(Duration::from_millis(1500)))
            .unwrap();
        active
            .write_all(b"{\"id\":1,\"request\":{\"GetState\":null}}\n")
            .unwrap();
        active.flush().unwrap();
        active.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        let result = active.read_to_string(&mut reply);
        assert!(
            result.map(|n| n > 0).unwrap_or(false),
            "a second client must receive a reply while the first client is silent"
        );
        assert_eq!(
            reply.trim_end(),
            encode_response(
                1,
                &DaemonResponse::State(palisade_core::ConnState::Disconnected)
            )
            .unwrap()
        );

        drop(active);
        std::fs::remove_file(&path).ok();
        std::fs::remove_dir_all(&dir).ok();
        // The daemon accept loop runs until shutdown; leave it detached.
        drop(server);
    }

    #[test]
    fn first_response_to_first_request_is_not_a_relayed_event() {
        let dir = std::env::temp_dir().join(format!(
            "palisade-daemon-handshake-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();

        let state = Arc::new(Mutex::new(
            DaemonState::new_for_tests(palisade_core::AppConfig::default()).unwrap(),
        ));
        let events = Arc::new(Mutex::new(EventLog::new()));
        events.lock().unwrap().publish(vec![DaemonResponse::Event(
            palisade_core::ConnEvent::Challenge("Enter OTP".into()),
        )]);

        let (mut client_std, server_std) = UnixStream::pair().unwrap();
        server_std.set_nonblocking(true).unwrap();
        client_std.set_nonblocking(false).unwrap();
        server_std
            .set_read_timeout(Some(Duration::from_millis(1500)))
            .unwrap();
        let runtime = runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let server = tokio::net::UnixStream::from_std(server_std).unwrap();
        let server_state = Arc::clone(&state);
        let server_events = Arc::clone(&events);
        let handler = std::thread::spawn(move || {
            handle_client(server, &server_state, server_events).ok();
        });

        client_std
            .write_all(br#"{"id":1,"request":{"ConfigGet":null}}"#)
            .unwrap();
        client_std.shutdown(std::net::Shutdown::Write).unwrap();
        client_std
            .set_read_timeout(Some(Duration::from_millis(1500)))
            .unwrap();
        let mut reply = String::new();
        let mut reader = BufReader::new(client_std.try_clone().unwrap());
        reader.read_line(&mut reply).unwrap();

        assert_eq!(
            reply.trim_end(),
            encode_response(
                1,
                &DaemonResponse::Config(palisade_core::AppConfig::default())
            )
            .unwrap(),
            "the first response must answer the first request, not replay a backlog event"
        );
        assert!(
            matches!(
                events.lock().unwrap().peek().first(),
                Some(DaemonResponse::Event(palisade_core::ConnEvent::Challenge(
                    _
                )))
            ),
            "the unread event must stay in the backlog for a later request"
        );

        drop(client_std);
        handler.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn challenge_reaches_gui_that_reconnects_after_all_windows_closed() {
        let dir = std::env::temp_dir().join(format!(
            "palisade-daemon-otp-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("sock");

        let state = Arc::new(Mutex::new(
            DaemonState::new_for_tests(palisade_core::AppConfig::default()).unwrap(),
        ));
        let runtime = runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = {
            let _guard = runtime.enter();
            tokio::net::UnixListener::bind(&path).unwrap()
        };
        let events = Arc::new(Mutex::new(EventLog::new()));
        let pump_state = Arc::clone(&state);
        let pump_events = Arc::clone(&events);
        std::thread::spawn(move || pump_events_loop(pump_state, pump_events));

        // A challenge arrives while every GUI window is closed and no client
        // is connected to read it.
        state.lock().unwrap().challenge_event("Enter OTP".into());
        let mut published = false;
        for _ in 0..50 {
            let log = events.lock().unwrap();
            if log.peek().iter().any(|response| {
                matches!(
                    response,
                    DaemonResponse::Event(palisade_core::ConnEvent::Challenge(_))
                )
            }) {
                published = true;
                break;
            }
            drop(log);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            published,
            "pump must publish challenges while no GUI is open"
        );
        assert_eq!(
            state.lock().unwrap().pending_prompt,
            Some(state::PendingPrompt::Otp {
                message: "Enter OTP".into()
            })
        );

        let server = std::thread::spawn(move || {
            runtime.block_on(serve(listener, &state, events)).ok();
        });

        let mut client = UnixStream::connect(&path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(1500)))
            .unwrap();
        client
            .write_all(b"{\"id\":1,\"request\":{\"GetState\":null}}\n")
            .unwrap();
        client.flush().unwrap();
        // The GetState reply replays the daemon-owned OTP prompt first; the
        // backlogged challenge follows as a separate event frame.
        let challenge = encode_response(
            0,
            &DaemonResponse::Event(palisade_core::ConnEvent::Challenge("Enter OTP".into())),
        )
        .unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut reply = String::new();
        let n = reader.read_line(&mut reply).unwrap();
        assert!(n > 0, "reconnecting GUI must receive a reply");
        assert_eq!(
            reply.trim_end(),
            encode_response(
                1,
                &DaemonResponse::Prompt(state::PendingPrompt::Otp {
                    message: "Enter OTP".into()
                })
            )
            .unwrap()
        );
        reply.clear();
        reader.read_line(&mut reply).unwrap();
        assert_eq!(reply.trim_end(), challenge);

        drop(client);
        std::fs::remove_file(&path).ok();
        std::fs::remove_dir_all(&dir).ok();
        drop(server);
    }
}
