// No console window behind the GUI on Windows; spawned backends get
// CREATE_NO_WINDOW in palisade-core for the same reason.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod autostart;
#[cfg(unix)]
mod privilege;
mod single_instance;
mod tray;

use palisade_core::{AppConfig, ConnEvent, Session};
use tracing_subscriber::EnvFilter;

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    ensure_elevated();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // One GUI at a time: a new start replaces a stale one.
    let _instance = single_instance::claim();

    // Non-NixOS installs use one privileged helper process for all VPN
    // commands. pkexec asks for authentication here, once; connect,
    // disconnect and reconnect then reuse that already-root helper.
    #[cfg(unix)]
    let _helper = privilege::start_helper();

    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<ConnEvent>();
    let session = match Session::spawn(event_tx) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("failed to start VPN session worker: {e}");
            std::process::exit(1);
        }
    };

    let config = AppConfig::load();
    let app = app::GpConnect::new(config, session, event_rx);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Palisade")
            .with_app_id("palisade")
            .with_inner_size([460.0, 560.0])
            .with_min_inner_size([400.0, 480.0])
            .with_icon(load_app_icon()),
        ..Default::default()
    };

    eframe::run_native("Palisade", options, Box::new(|_cc| Ok(Box::new(app))))
}

/// gpclient's `connect` command requires a high-integrity token on Windows
/// (it creates a system-wide TUN device). Relaunch ourselves elevated via
/// ShellExecute. The exe is a windows-subsystem app, so there is no console
/// window to hide.
#[cfg(windows)]
fn ensure_elevated() {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> *mut std::ffi::c_void;
        fn IsUserAnAdmin() -> i32;
    }

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe {
        if IsUserAnAdmin() != 0 {
            return;
        }
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(_) => return,
        };
        let file = wide(exe.as_os_str());
        let verb = wide(OsStr::new("runas"));
        let empty = [0u16];
        let result = ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            empty.as_ptr(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        );
        // > 32: the elevated copy started. 5 (SE_ERR_ACCESSDENIED): the user
        // declined UAC; an unelevated copy cannot bring a tunnel up and would
        // keep the single-instance lock from a later elevated launch.
        let code = result as isize;
        if code > 32 || code == 5 {
            std::process::exit(0);
        }
        // Elevation declined: continue unelevated so the GUI can still open;
        // the connect attempt will surface gpclient's own error.
    }
}

/// Decode the app icon (PNG) into egui's RGBA IconData.
fn load_app_icon() -> egui::IconData {
    const PNG: &[u8] = include_bytes!("../../assets/palisade-icon.png");
    let decoder = png::Decoder::new(std::io::Cursor::new(PNG));
    let Ok(mut reader) = decoder.read_info() else {
        return egui::IconData::default();
    };
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let Ok(info) = reader.next_frame(&mut buf) else {
        return egui::IconData::default();
    };
    let rgba = buf[..info.buffer_size()].to_vec();
    let w = info.width as usize;
    let h = info.height as usize;
    // egui wants a square icon; letterbox to 256x256 preserving aspect ratio.
    let size = 256usize;
    let scale = (size as f32 / w as f32).min(size as f32 / h as f32);
    let nw = (w as f32 * scale).round() as usize;
    let nh = (h as f32 * scale).round() as usize;
    let ox = (size - nw) / 2;
    let oy = (size - nh) / 2;
    let mut out = vec![0u8; size * size * 4];
    for y in 0..nh {
        for x in 0..nw {
            let sx = (x as f32 / scale).round().clamp(0.0, (w - 1) as f32) as usize;
            let sy = (y as f32 / scale).round().clamp(0.0, (h - 1) as f32) as usize;
            let si = (sy * w + sx) * 4;
            let di = ((y + oy) * size + (x + ox)) * 4;
            out[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
        }
    }
    egui::IconData {
        rgba: out,
        width: size as u32,
        height: size as u32,
    }
}
