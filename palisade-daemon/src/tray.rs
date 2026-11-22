//! StatusNotifierItem owned by the daemon.
//!
//! The tray survives GUI window closes, so tray actions are delivered to the
//! daemon's event loop instead of waking an egui context. KDE may hand us the
//! XDG activation token slightly after the click, so it is captured inside the
//! ksni callback with a short retry.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ksni::blocking::TrayMethods as _;
use ksni::{menu::StandardItem, Tray};
use palisade_core::ConnState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    ShowWindow,
    Connect,
    Disconnect,
    Quit,
}

#[derive(Clone, Debug)]
pub struct TrayAction {
    pub kind: ActionKind,
    pub token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TrayState {
    pub label: String,
    pub connected: bool,
    pub busy: bool,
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
            ConnState::Connected(info) => Self {
                label: if info.ip.is_empty() {
                    format!("Connected to {}", info.gateway)
                } else {
                    format!("Connected to {} ({})", info.gateway, info.ip)
                },
                connected: true,
                busy: false,
            },
            ConnState::Error(e) => Self {
                label: format!("Error: {e}"),
                ..Default::default()
            },
        }
    }
}

#[derive(Clone, Default)]
struct Shared {
    state: TrayState,
    dark: bool,
    actions: Vec<TrayAction>,
}

struct DaemonTray {
    shared: Arc<Mutex<Shared>>,
}

/// ksni exposes the token only while the D-Bus callback is running. Retry a
/// few milliseconds because KDE can deliver it just after the click event.
fn token_with_retry() -> Option<String> {
    for _ in 0..20 {
        if let Some(token) = ksni::current_xdg_activation_token() {
            return Some(token);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

impl DaemonTray {
    fn push(&mut self, kind: ActionKind) {
        let token = token_with_retry();
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.actions.push(TrayAction { kind, token });
    }
}

fn load_icon(png: &[u8]) -> Option<ksni::Icon> {
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let w = info.width as usize;
    let h = info.height as usize;
    let rgba = &buf[..info.buffer_size()];
    let max = 48usize;
    let scale = (w as f32 / max as f32).max(h as f32 / max as f32);
    let nw = (w as f32 / scale).round().max(1.0) as usize;
    let nh = (h as f32 / scale).round().max(1.0) as usize;
    let mut data = Vec::with_capacity(nw * nh * 4);
    for y in 0..nh {
        for x in 0..nw {
            let sx = (x as f32 * scale) as usize;
            let sy = (y as f32 * scale) as usize;
            let si = (sy.min(h - 1) * w + sx.min(w - 1)) * 4;
            if si + 3 >= rgba.len() {
                continue;
            }
            data.extend_from_slice(&[rgba[si + 3], rgba[si], rgba[si + 1], rgba[si + 2]]);
        }
    }
    Some(ksni::Icon {
        width: nw as i32,
        height: nh as i32,
        data,
    })
}

fn icon_asset(state: &TrayState, dark: bool) -> &'static [u8] {
    let name = if state.busy {
        "running"
    } else if state.connected {
        "connected"
    } else if state.label.starts_with("Error") {
        "error"
    } else {
        "running"
    };
    match (name, dark) {
        ("running", false) => include_bytes!("../../assets/tray-running.png").as_slice(),
        ("running", true) => include_bytes!("../../assets/tray-running-dark.png").as_slice(),
        ("connected", false) => include_bytes!("../../assets/tray-connected.png").as_slice(),
        ("connected", true) => include_bytes!("../../assets/tray-connected-dark.png").as_slice(),
        ("error", false) => include_bytes!("../../assets/tray-error.png").as_slice(),
        ("error", true) => include_bytes!("../../assets/tray-error-dark.png").as_slice(),
        _ => unreachable!(),
    }
}

fn icon(state: &TrayState, dark: bool) -> Option<ksni::Icon> {
    load_icon(icon_asset(state, dark))
}

/// Resolve the tray palette from the same settings the GUI uses. `System`
/// follows the freedesktop desktop preference exposed through the Settings
/// portal. When it is unavailable, dark matches eframe's default on this
/// platform.
fn system_prefers_dark() -> bool {
    let color_scheme = || -> zbus::Result<u32> {
        use zbus::zvariant::{OwnedValue, Value};

        let connection = zbus::blocking::Connection::session()?;
        let proxy = zbus::blocking::Proxy::new(
            &connection,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings",
        )?;
        let read_one =
            proxy.call::<_, _, (u32,)>("ReadOne", &("org.freedesktop.appearance", "color-scheme"));
        match read_one {
            Ok((value,)) => Ok(value),
            Err(_) => {
                let value: OwnedValue =
                    proxy.call("Read", &("org.freedesktop.appearance", "color-scheme"))?;
                let value = match value.downcast_ref::<Value<'_>>() {
                    Ok(value) => value.downcast_ref::<u32>().map_err(|e| {
                        zbus::Error::Failure(format!("unexpected color-scheme reply: {e}"))
                    })?,
                    Err(_) => {
                        let (value,) = value.downcast_ref::<(u32,)>().map_err(|e| {
                            zbus::Error::Failure(format!("unexpected color-scheme reply: {e}"))
                        })?;
                        value
                    }
                };
                Ok(value)
            }
        }
    };
    color_scheme()
        .map(portal_color_scheme_prefers_dark)
        .unwrap_or(true)
}

fn portal_color_scheme_prefers_dark(value: u32) -> bool {
    // 1 = prefers dark, 2 = prefers light, 0 = no preference.
    value == 1
}

pub fn prefers_dark(theme: palisade_core::Theme) -> bool {
    use palisade_core::Theme;

    match theme {
        Theme::Dark => true,
        Theme::Light => false,
        Theme::System => system_prefers_dark(),
    }
}

impl Tray for DaemonTray {
    fn id(&self) -> String {
        "palisade".into()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.push(ActionKind::ShowWindow);
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        let (connected, busy) = {
            let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (s.state.connected, s.state.busy)
        };
        self.push(if connected || busy {
            ActionKind::Disconnect
        } else {
            ActionKind::Connect
        });
    }

    fn title(&self) -> String {
        "Palisade".into()
    }

    fn icon_name(&self) -> String {
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        icon(&s.state, s.dark).into_iter().collect()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        ksni::ToolTip {
            title: "Palisade".into(),
            description: s.state.label.clone(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let s = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .clone();
        Vec::new()
            .into_iter()
            .chain(std::iter::once(ksni::MenuItem::Standard(StandardItem {
                label: s.label.clone(),
                enabled: false,
                ..Default::default()
            })))
            .chain(std::iter::once(ksni::MenuItem::Separator))
            .chain(std::iter::once(ksni::MenuItem::Standard(StandardItem {
                label: "Show window".into(),
                activate: Box::new(|this: &mut Self| this.push(ActionKind::ShowWindow)),
                ..Default::default()
            })))
            .chain(std::iter::once(ksni::MenuItem::Standard(StandardItem {
                label: if s.busy || s.connected {
                    "Disconnect".into()
                } else {
                    "Connect".into()
                },
                activate: Box::new(|this: &mut Self| {
                    let busy = {
                        let s = this.shared.lock().unwrap_or_else(|e| e.into_inner());
                        s.state.connected || s.state.busy
                    };
                    this.push(if busy {
                        ActionKind::Disconnect
                    } else {
                        ActionKind::Connect
                    });
                }),
                ..Default::default()
            })))
            .chain(std::iter::once(ksni::MenuItem::Separator))
            .chain(std::iter::once(ksni::MenuItem::Standard(StandardItem {
                label: "Quit".into(),
                activate: Box::new(|this: &mut Self| this.push(ActionKind::Quit)),
                ..Default::default()
            })))
            .collect()
    }
}

/// Handle to the daemon-owned tray. `None` means there is no SNI host.
pub struct TrayHandle {
    shared: Arc<Mutex<Shared>>,
    handle: ksni::blocking::Handle<DaemonTray>,
}

impl TrayHandle {
    pub fn start() -> Option<Self> {
        let shared: Arc<Mutex<Shared>> = Arc::new(Mutex::new(Shared::default()));
        let tray = DaemonTray {
            shared: Arc::clone(&shared),
        };
        let handle = match tray.spawn() {
            Ok(h) => h,
            Err(e) => {
                tracing::info!("system tray unavailable: {e}");
                return None;
            }
        };
        Some(Self { shared, handle })
    }

    pub fn set_state(&self, state: TrayState, dark: bool) {
        {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if s.state == state && s.dark == dark {
                return;
            }
            s.state = state.clone();
            s.dark = dark;
        }
        let _ = self.handle.update(|tray| {
            let mut s = tray.shared.lock().unwrap_or_else(|e| e.into_inner());
            s.state = state;
            s.dark = dark;
        });
    }

    pub fn take_actions(&self) -> Vec<TrayAction> {
        std::mem::take(
            &mut self
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .actions,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use palisade_core::Theme;

    #[test]
    fn system_theme_maps_portal_color_scheme() {
        assert!(portal_color_scheme_prefers_dark(1));
        assert!(!portal_color_scheme_prefers_dark(0));
        assert!(!portal_color_scheme_prefers_dark(2));
    }

    #[test]
    fn explicit_theme_selects_matching_icon_asset() {
        let state = TrayState::from_conn(&ConnState::Disconnected);
        assert!(prefers_dark(Theme::Dark));
        assert!(!prefers_dark(Theme::Light));
        assert_ne!(icon_asset(&state, false), icon_asset(&state, true));
    }
}
