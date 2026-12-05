//! Manual probe: exercise the GPConnect service IPC handshake and send a
//! Disconnect request. Run with `cargo run -p rustyconnect-core --example
//! gp_ipc_probe` on Windows while the GPConnect service is running.
//! Safe when no tunnel is up — the service just replies Accepted/Rejected.

#[tokio::main(flavor = "current_thread")]
async fn main() {
    match rustyconnect_core::gpconnect::request_disconnect().await {
        Ok(()) => println!("disconnect accepted"),
        Err(e) => println!("disconnect failed: {e}"),
    }
}
