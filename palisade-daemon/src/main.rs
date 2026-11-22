//! Long-lived unprivileged daemon that owns the VPN session and tray icon
//! when the GUI window is closed on Wayland.
//!
//! This task implements the IPC skeleton only: socket lifecycle, peer UID
//! check, and request/response framing. Session ownership and tray behaviour
//! are wired up by later tasks.

mod ipc;

use std::io::{BufRead, BufReader, Write};

use ipc::{decode_request, encode_response, socket_path, DaemonResponse};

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
        use std::os::unix::net::UnixListener;

        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| format!("remove stale socket: {e}"))?;
        }
        let listener = UnixListener::bind(&path).map_err(|e| format!("bind socket: {e}"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("protect socket: {e}"))?;

        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    if let Err(e) = handle_client(stream) {
                        eprintln!("palisade-daemon: connection error: {e}");
                    }
                }
                Err(e) => eprintln!("palisade-daemon: accept failed: {e}"),
            }
        }
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let _ = path;
        Err("palisade-daemon requires a Unix socket".to_string())
    }
}

#[cfg(unix)]
fn handle_client(stream: std::os::unix::net::UnixStream) -> Result<(), String> {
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
        let response = match decode_request(line.trim_end()) {
            Ok(request) => dispatch(request),
            Err(e) => DaemonResponse::Error(format!("invalid request: {e}")),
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
fn dispatch(_request: ipc::DaemonRequest) -> DaemonResponse {
    // Session/config ownership arrives with the tray task. Until then the
    // protocol is honest about unimplemented operations instead of pretending
    // that state changed.
    DaemonResponse::Error("daemon operations are not implemented yet".to_string())
}
