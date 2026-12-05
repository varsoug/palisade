//! System tray abstraction shared by the platform backends.
//!
//! Windows uses `tray_win.rs` (`Shell_NotifyIconW`). Other platforms
//! currently have no tray: `start` returns `None` and the app degrades to
//! close-quits (CPUI has no public window-hide API yet, so close-to-tray
//! cannot keep a hidden session alive off Windows).

use std::sync::{Arc, Mutex};

use cpui::Waker;
use rustyconnect_core::ConnState;

/// Shared slot the UI fills with its [`Waker`] on the first frame; the tray
/// thread calls it so clicks schedule a repaint while the window sleeps.
pub type WakeSlot = Arc<Mutex<Option<Waker>>>;

/// What the tray should tell the user right now.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TrayState {
    pub label: String,
    pub connected: bool,
    pub busy: bool,
    /// Whether any portal is configured; the tray hides its Connect item
    /// when this is false.
    pub has_portals: bool,
}

impl TrayState {
    pub fn from_conn(state: &ConnState) -> Self {
        match state {
            ConnState::Disconnected => Self {
                label: "Not connected".into(),
                ..Default::default()
            },
            ConnState::Authenticating => Self {
                label: "Authenticating…".into(),
                busy: true,
                ..Default::default()
            },
            ConnState::Connecting => Self {
                label: "Connecting…".into(),
                busy: true,
                ..Default::default()
            },
            ConnState::Disconnecting => Self {
                label: "Disconnecting…".into(),
                busy: true,
                ..Default::default()
            },
            ConnState::Connected(info) => Self {
                label: if info.ip.is_empty() {
                    format!("Connected to {}", info.gateway)
                } else {
                    format!("Connected to {} ({})", info.gateway, info.ip)
                },
                connected: true,
                busy: false,
                ..Default::default()
            },
            ConnState::Error(e) => Self {
                label: format!("Error: {e}"),
                ..Default::default()
            },
        }
    }
}

/// An action requested from the tray, consumed by the UI each frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    /// Show the window when hidden, hide it when visible (single click).
    ToggleWindow,
    Connect,
    Disconnect,
    Quit,
    /// Windows resumed from sleep/hibernate (`WM_POWERBROADCAST`).
    SystemResume,
}

#[cfg(windows)]
#[path = "tray_win.rs"]
mod tray_win;
#[cfg(windows)]
pub use tray_win::{activate_running, TrayHandle};

/// No tray backend on this platform yet.
#[cfg(not(windows))]
pub struct TrayHandle;

#[cfg(not(windows))]
pub fn activate_running() -> bool {
    false
}

#[cfg(not(windows))]
impl TrayHandle {
    pub fn start(_actions: Arc<Mutex<Vec<TrayAction>>>, _wake: WakeSlot) -> Option<Self> {
        None
    }
    pub fn set_state(&self, _state: TrayState) {}
}

/// Start the platform tray. `actions` receives menu/click requests and `wake`
/// is the UI's waker slot so those requests trigger a frame.
pub fn start(actions: Arc<Mutex<Vec<TrayAction>>>, wake: WakeSlot) -> Option<TrayHandle> {
    TrayHandle::start(actions, wake)
}
