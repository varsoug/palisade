//! Long-lived unprivileged daemon that owns the VPN session and tray icon
//! when the GUI window is closed on Wayland.
//!
//! This task owns the long-lived Session, config, and prompt state; the IPC
//! listener accepts requests from disposable GUI windows.

mod ipc;
mod state;

use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex};

use ipc::{decode_request, encode_response, socket_path, DaemonRequest, DaemonResponse};
use state::DaemonState;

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

    #[cfg(unix)]
    {
        let shared = Arc::new(match DaemonState::new(palisade_core::AppConfig::load()) {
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
            serve(listener, &shared).await
        })
    }

    #[cfg(not(unix))]
    {
        let _ = path;
        Err("palisade-daemon requires a Unix socket".to_string())
    }
}

#[cfg(unix)]
async fn serve(
    listener: tokio::net::UnixListener,
    shared: &Arc<Mutex<DaemonState>>,
) -> Result<(), String> {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let shared = Arc::clone(shared);
                std::thread::spawn(move || {
                    if let Err(e) = handle_client(stream, &shared) {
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
) -> Result<(), String> {
    let stream = stream
        .into_std()
        .map_err(|e| format!("accept stream: {e}"))?;
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("accept stream: {e}"))?;
    ipc::check_peer_uid(&stream)?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut writer = stream;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        let response = {
            let mut state = shared.lock().unwrap();
            for event in state.drain_events() {
                writeln!(
                    writer,
                    "{}",
                    encode_response(&event).map_err(|e| e.to_string())?
                )
                .map_err(|e| e.to_string())?;
                writer.flush().map_err(|e| e.to_string())?;
            }
            match decode_request(line.trim_end()) {
                Ok(request) => dispatch(request, &mut state),
                Err(e) => DaemonResponse::Error(format!("invalid request: {e}")),
            }
        };
        writeln!(
            writer,
            "{}",
            encode_response(&response).map_err(|e| e.to_string())?
        )
        .map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
    }
}

#[cfg(unix)]
fn dispatch(request: DaemonRequest, state: &mut DaemonState) -> DaemonResponse {
    state.handle(request)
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
                DaemonState::new(palisade_core::AppConfig::default()).unwrap(),
            ));
            let runtime = runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let listener = {
                let _guard = runtime.enter();
                tokio::net::UnixListener::bind(&path_for_server).unwrap()
            };
            ready_tx.send(()).unwrap();
            runtime.block_on(serve(listener, &state)).ok();
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // First client connects and deliberately stays silent.
        let _silent = UnixStream::connect(&path).unwrap();
        let mut active = UnixStream::connect(&path).unwrap();
        active
            .set_read_timeout(Some(Duration::from_millis(1500)))
            .unwrap();
        active.write_all(b"{\"GetState\":null}\n").unwrap();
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
            encode_response(&DaemonResponse::State(
                palisade_core::ConnState::Disconnected
            ))
            .unwrap()
        );

        drop(active);
        std::fs::remove_file(&path).ok();
        std::fs::remove_dir_all(&dir).ok();
        // The daemon accept loop runs until shutdown; leave it detached.
        drop(server);
    }
}
