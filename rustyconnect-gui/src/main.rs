mod autostart;
mod bridge;
#[cfg(unix)]
mod privilege;
mod single_instance;
mod tray;

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

use cpui::{App, Color, Options, Ui, Window};
use rustyconnect_core::{
    delete_password, get_password, store_password, AppConfig, AuthMode, Backend, ConnEvent,
    ConnState, HipReport, PasswordStorage, PortalConfig, Session, Theme,
};
use tokio::sync::mpsc::UnboundedReceiver;
use tray::{TrayAction, TrayState, WakeSlot};

const MAX_LOG_LINES: usize = 500;

const TABS: &[(Tab, &str)] = &[
    (Tab::Portals, "Portals"),
    (Tab::Log, "Log"),
    (Tab::Settings, "Settings"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Portals,
    Log,
    Settings,
}

/// Shared queue the session pump thread fills; the UI drains it each frame.
type PendingEvents = Arc<Mutex<VecDeque<ConnEvent>>>;
/// Queue the tray thread fills with menu/click actions.
type TrayActions = Arc<Mutex<Vec<TrayAction>>>;

struct RustyConnect {
    config: AppConfig,
    session: Session,
    pending: PendingEvents,
    tray_actions: TrayActions,
    wake: WakeSlot,
    tray: Option<tray::TrayHandle>,
    /// Whether the main window is currently shown (for tray toggling).
    window_visible: bool,
    quitting: bool,

    state: ConnState,
    stage: Option<String>,
    logs: VecDeque<String>,
    log_text: String,
    selected: Option<usize>,
    notice: Option<String>,

    // Password dialog
    password_portal: Option<usize>,
    password: String,
    remember: bool,
    // Verification (OTP) dialog
    challenge: Option<String>,
    verification_code: String,
    // Portal editor dialog
    editor_open: bool,
    editing: Option<usize>,
    ed_name: String,
    ed_host: String,
    ed_username: String,
    ed_saml: bool,
    ed_gpclient: bool,
    ed_reuse: bool,
    ed_storage: PasswordStorage,
    ed_hip: HipReport,
    /// Script path while `ed_hip` is `CustomScript`.
    ed_hip_script: String,
    /// Optional gateway address: non-empty means direct-gateway connect.
    ed_gateway: String,
    /// "Store password in config file?" confirmation popup.
    storage_confirm_open: bool,
    editor_error: String,
    /// Text form of `config.settings.log_keep`; parsed back on change.
    log_keep_text: String,

    tab: Tab,
    picker_sel: usize,

    session_log: Option<std::io::LineWriter<std::fs::File>>,
    /// Set by `TrayAction::SystemResume`; the actual reconnect runs when the
    /// Disconnect's terminal state event arrives.
    pending_resume_connect: bool,
}

impl RustyConnect {
    fn new(
        config: AppConfig,
        session: Session,
        pending: PendingEvents,
        tray_actions: TrayActions,
        wake: WakeSlot,
    ) -> Self {
        let selected = config.last_portal.filter(|&i| i < config.portals.len());
        let mut c = Self {
            log_keep_text: config.settings.log_keep.to_string(),
            config,
            session,
            pending,
            tray_actions,
            wake,
            tray: None,
            window_visible: true,
            quitting: false,
            state: ConnState::Disconnected,
            stage: None,
            logs: VecDeque::new(),
            log_text: String::new(),
            selected,
            notice: None,
            password_portal: None,
            password: String::new(),
            remember: true,
            challenge: None,
            verification_code: String::new(),
            editor_open: false,
            editing: None,
            ed_name: String::new(),
            ed_host: String::new(),
            ed_username: String::new(),
            ed_saml: false,
            ed_gpclient: false,
            ed_reuse: true,
            ed_storage: PasswordStorage::Keyring,
            ed_hip: HipReport::Auto,
            ed_hip_script: String::new(),
            ed_gateway: String::new(),
            storage_confirm_open: false,
            editor_error: String::new(),
            tab: Tab::Portals,
            picker_sel: selected.unwrap_or(0),
            session_log: None,
            pending_resume_connect: false,
        };
        if c.config.settings.connect_at_startup {
            c.start_connect();
        }
        c
    }

    fn selected_portal(&self) -> Option<&PortalConfig> {
        self.selected.and_then(|i| self.config.portals.get(i))
    }

    fn busy(&self) -> bool {
        matches!(
            self.state,
            ConnState::Authenticating | ConnState::Connecting | ConnState::Disconnecting
        )
    }

    fn connected(&self) -> bool {
        matches!(self.state, ConnState::Connected(_))
    }

    fn saml_waiting(&self) -> bool {
        self.busy()
            && self
                .selected_portal()
                .is_some_and(|p| p.auth == AuthMode::Saml)
    }

    fn prompting(&self) -> bool {
        self.password_portal.is_some() || self.challenge.is_some()
    }

    /// Drain queued session events and tray actions; runs at the top of
    /// every frame. Also pushes the current state into the tray (deduped
    /// inside `TrayHandle::set_state`).
    fn pump(&mut self) {
        let evs: Vec<ConnEvent> = {
            let mut q = self.pending.lock().unwrap();
            q.drain(..).collect()
        };
        for ev in evs {
            self.handle_event(ev);
        }
        let actions: Vec<TrayAction> = {
            let mut q = self.tray_actions.lock().unwrap();
            std::mem::take(&mut *q)
        };
        for a in actions {
            self.tray_action(a);
        }
        if let Some(t) = &self.tray {
            let mut ts = TrayState::from_conn(&self.state);
            ts.has_portals = !self.config.portals.is_empty();
            t.set_state(ts);
        }
    }

    fn handle_event(&mut self, ev: ConnEvent) {
        match ev {
            ConnEvent::State(s) => {
                if let Some(w) = &mut self.session_log {
                    let _ = writeln!(w, "[state] {s:?}");
                }
                let terminal = matches!(s, ConnState::Disconnected | ConnState::Error(_));
                self.stage = None;
                self.state = s;
                if terminal {
                    self.close_session_log();
                    if self.pending_resume_connect {
                        self.pending_resume_connect = false;
                        self.start_connect();
                    }
                }
            }
            ConnEvent::Stage(s) => self.stage = Some(s),
            ConnEvent::Challenge(msg) => {
                if self.challenge.is_none() {
                    self.challenge = Some(msg);
                    self.verification_code.clear();
                }
            }
            ConnEvent::Log(line) => {
                let line = bridge::strip_ansi(&line);
                if !line.trim().is_empty() {
                    if let Some(w) = &mut self.session_log {
                        let _ = writeln!(w, "{line}");
                    }
                    self.logs.push_back(line);
                    while self.logs.len() > MAX_LOG_LINES {
                        self.logs.pop_front();
                    }
                    self.log_text = self.logs.iter().cloned().collect::<Vec<_>>().join("\n");
                }
            }
        }
    }

    fn tray_action(&mut self, action: TrayAction) {
        match action {
            TrayAction::ShowWindow => self.show_window(),
            TrayAction::ToggleWindow => {
                if self.window_visible {
                    self.hide_window();
                } else {
                    self.show_window();
                }
            }
            TrayAction::Connect => {
                if self.busy() || self.connected() {
                    self.session.disconnect();
                } else {
                    self.start_connect();
                    self.show_window();
                }
            }
            TrayAction::Disconnect => self.session.disconnect(),
            TrayAction::SystemResume => {
                // The tunnel almost certainly died while the machine slept,
                // but the child may not have noticed yet — the state can
                // still claim Connected. Stop first so the stale session is
                // cleaned up properly (GPConnect restart on Windows), then
                // reconnect once the terminal Disconnected event lands —
                // connecting immediately would race the cleanup and the
                // intermediate Disconnected would close the fresh log file.
                if self.config.settings.reconnect_on_drop
                    && (self.connected() || self.busy())
                    && self.selected.is_some()
                {
                    tracing::info!("system resume: reconnecting VPN session");
                    self.session.disconnect();
                    self.pending_resume_connect = true;
                }
            }
            TrayAction::Quit => {
                tracing::info!("tray action: Quit received");
                // A window hidden via Win32 may not get WM_PAINT, so winit
                // might never deliver RedrawRequested and the `ui.quit()`
                // in the next frame would never run. Show it first — the
                // window close then goes through `close_requested`, which
                // lets it through because `quitting` is already set.
                self.show_window();
                self.quitting = true;
            }
        }
    }

    #[cfg(windows)]
    fn show_window(&mut self) {
        bridge::set_main_window_visible(true);
        self.window_visible = true;
        self.wake_window();
    }

    #[cfg(windows)]
    fn hide_window(&mut self) {
        bridge::set_main_window_visible(false);
        self.window_visible = false;
    }

    #[cfg(not(windows))]
    fn show_window(&mut self) {
        self.wake_window();
    }

    #[cfg(not(windows))]
    fn hide_window(&mut self) {}

    fn wake_window(&self) {
        if let Some(w) = self.wake.lock().unwrap().as_ref() {
            w.wake();
        }
    }

    fn save_config(&mut self) {
        if let Err(e) = self.config.save() {
            self.notice = Some(format!("Failed to save config: {e}"));
        }
    }

    fn start_connect(&mut self) {
        let Some(idx) = self.selected else {
            self.notice = Some("Add a portal first.".into());
            return;
        };
        let Some(portal) = self.config.portals.get(idx).cloned() else {
            return;
        };
        self.config.last_portal = Some(idx);
        self.save_config();
        if portal.auth == AuthMode::Password {
            if let Some(pw) = self.stored_password(&portal) {
                self.connect_with_password(idx, pw, false);
                return;
            }
            self.password_portal = Some(idx);
            self.password.clear();
            self.remember = true;
            return;
        }
        self.connect_with_password(idx, String::new(), false);
    }

    fn connect_with_password(&mut self, idx: usize, password: String, remember: bool) {
        let Some(portal) = self.config.portals.get(idx).cloned() else {
            return;
        };
        if remember {
            self.store_portal_password(idx, &password);
        }
        self.password_portal = None;
        self.password.clear();
        self.selected = Some(idx);
        self.open_session_log(&portal);
        let bin = self.config.settings.bin_for(&portal.backend);
        let _ = self.session.connect(portal, Some(password), bin);
    }

    /// Read the remembered password for `portal` from whichever storage
    /// the portal's `password_storage` selects.
    fn stored_password(&self, portal: &PortalConfig) -> Option<String> {
        match portal.password_storage {
            PasswordStorage::ConfigFile => portal.password.clone(),
            PasswordStorage::Keyring => get_password(&portal.portal, &portal.username),
        }
    }

    /// Persist `password` for portal `idx` into the portal's configured
    /// storage and drop it from the other one, so there is a single source
    /// of truth.
    fn store_portal_password(&mut self, idx: usize, password: &str) {
        let in_config = self
            .config
            .portals
            .get(idx)
            .is_some_and(|p| p.password_storage == PasswordStorage::ConfigFile);
        if in_config {
            if let Some(p) = self.config.portals.get_mut(idx) {
                p.password = Some(password.to_string());
            }
            let portal = &self.config.portals[idx];
            let _ = delete_password(&portal.portal, &portal.username);
        } else {
            if let Some(p) = self.config.portals.get_mut(idx) {
                p.password = None;
            }
            let portal = &self.config.portals[idx];
            let _ = store_password(&portal.portal, &portal.username, password);
        }
        self.save_config();
    }

    /// Forget the stored password for portal `idx` in BOTH storages — used
    /// when the portal is removed or its credentials change.
    fn delete_portal_password(&mut self, idx: usize) {
        let Some(p) = self.config.portals.get(idx) else {
            return;
        };
        let _ = delete_password(&p.portal, &p.username);
        if p.password.is_some() {
            if let Some(p) = self.config.portals.get_mut(idx) {
                p.password = None;
            }
            self.save_config();
        }
    }

    /// Open a fresh per-session log file when `log_to_file` is on. One file
    /// per Connect press; it is closed (and old files pruned) when the
    /// session reaches a terminal state or the app exits.
    fn open_session_log(&mut self, portal: &PortalConfig) {
        self.close_session_log();
        if !self.config.settings.log_to_file {
            return;
        }
        let Some(dir) = bridge::log_dir(&self.config.settings.log_dir) else {
            return;
        };
        let path = bridge::session_log_path(&dir, &portal.portal);
        match std::fs::File::create(&path) {
            Ok(file) => {
                let mut w = std::io::LineWriter::new(file);
                let _ = writeln!(w, "# RustyConnect session log");
                let _ = writeln!(w, "# started: {}", bridge::log_timestamp());
                let _ = writeln!(w, "# portal: {} ({})", portal.name, portal.portal);
                let _ = writeln!(w, "# user: {}", portal.username);
                let _ = writeln!(
                    w,
                    "# backend: {:?} auth: {:?} pid: {}",
                    portal.backend,
                    portal.auth,
                    std::process::id()
                );
                self.session_log = Some(w);
            }
            Err(e) => tracing::warn!("cannot create session log {}: {e}", path.display()),
        }
    }

    fn close_session_log(&mut self) {
        if let Some(mut w) = self.session_log.take() {
            let _ = w.flush();
        }
        if let Some(dir) = bridge::log_dir(&self.config.settings.log_dir) {
            let keep = self.config.settings.log_keep;
            let removed = bridge::prune_session_logs(&dir, keep);
            if removed > 0 {
                tracing::info!("pruned {removed} old session log(s), keeping {keep}");
            }
        }
    }

    fn submit_password(&mut self) {
        let Some(idx) = self.password_portal else {
            return;
        };
        let password = std::mem::take(&mut self.password);
        if !bridge::credential_valid(&password) {
            self.password = password;
            self.notice = Some("Enter a password to connect.".into());
            return;
        }
        let remember = self.remember;
        self.connect_with_password(idx, password, remember);
    }

    fn cancel_password(&mut self) {
        self.password_portal = None;
        self.password.clear();
        self.notice = None;
    }

    fn submit_challenge(&mut self) {
        let mut code = std::mem::take(&mut self.verification_code);
        code.retain(|c| !c.is_whitespace());
        if !bridge::credential_valid(&code) {
            self.verification_code = code;
            self.notice = Some("Enter the verification code.".into());
            return;
        }
        self.challenge = None;
        self.notice = None;
        let _ = self.session.respond(&code);
    }

    fn cancel_challenge(&mut self) {
        self.challenge = None;
        self.verification_code.clear();
    }

    fn open_editor(&mut self, idx: Option<usize>) {
        let (name, host, username, saml, gpclient, reuse, storage, hip, hip_script, gateway) =
            match idx.and_then(|i| self.config.portals.get(i)) {
                Some(p) => {
                    let script = match &p.hip_report {
                        HipReport::CustomScript(path) => path.display().to_string(),
                        _ => String::new(),
                    };
                    (
                        p.name.clone(),
                        p.portal.clone(),
                        p.username.clone(),
                        p.auth == AuthMode::Saml,
                        p.backend == Backend::Gpclient,
                        p.reuse_credentials,
                        p.password_storage,
                        // Canonicalise: the editor keeps the script path in
                        // `ed_hip_script`, so `ed_hip` always holds an empty
                        // CustomScript for the radio comparison to work.
                        match &p.hip_report {
                            HipReport::CustomScript(_) => {
                                HipReport::CustomScript(std::path::PathBuf::new())
                            }
                            other => other.clone(),
                        },
                        script,
                        p.gateway.clone().unwrap_or_default(),
                    )
                }
                None => (
                    String::new(),
                    String::new(),
                    String::new(),
                    false,
                    false,
                    true,
                    PasswordStorage::Keyring,
                    HipReport::Auto,
                    String::new(),
                    String::new(),
                ),
            };
        self.editing = idx;
        self.ed_name = name;
        self.ed_host = host;
        self.ed_username = username;
        self.ed_saml = saml;
        self.ed_gpclient = gpclient;
        self.ed_reuse = reuse;
        self.ed_storage = storage;
        self.ed_hip = hip;
        self.ed_hip_script = hip_script;
        self.ed_gateway = gateway;
        self.editor_error.clear();
        self.editor_open = true;
    }

    fn save_editor(&mut self) {
        let name = self.ed_name.trim().to_string();
        let host = self.ed_host.trim().to_string();
        let username = self.ed_username.trim().to_string();
        if !bridge::portal_valid(&name, &host, &username) {
            self.editor_error = "Portal hostname and username are required.".into();
            return;
        }
        let mut portal = PortalConfig {
            name: if name.is_empty() { host.clone() } else { name },
            portal: host,
            username,
            auth: if self.ed_saml {
                AuthMode::Saml
            } else {
                AuthMode::Password
            },
            backend: if self.ed_gpclient {
                Backend::Gpclient
            } else {
                Backend::Openconnect
            },
            reuse_credentials: self.ed_reuse,
            password: None,
            password_storage: self.ed_storage,
            hip_report: match &self.ed_hip {
                HipReport::CustomScript(_) => {
                    let path = self.ed_hip_script.trim();
                    if path.is_empty() {
                        self.editor_error =
                            "HIP script path is required for a custom script.".into();
                        return;
                    }
                    HipReport::CustomScript(std::path::PathBuf::from(path))
                }
                other => other.clone(),
            },
            gateway: {
                let g = self.ed_gateway.trim();
                (!g.is_empty()).then(|| g.to_string())
            },
        };
        match self.editing.take() {
            Some(idx) if idx < self.config.portals.len() => {
                let old = &self.config.portals[idx];
                if old.portal == portal.portal && old.username == portal.username {
                    // Same credentials — keep the stored password.
                    portal.password = old.password.clone();
                } else {
                    self.delete_portal_password(idx);
                }
                self.config.portals[idx] = portal;
                self.selected = Some(idx);
            }
            _ => {
                self.config.portals.push(portal);
                self.selected = Some(self.config.portals.len() - 1);
            }
        }
        self.editor_open = false;
        self.picker_sel = self.selected.unwrap_or(0);
        self.save_config();
        self.notice = None;
    }

    fn cancel_editor(&mut self) {
        self.editor_open = false;
        self.editing = None;
        self.editor_error.clear();
    }

    fn remove_portal(&mut self, idx: usize) {
        if idx >= self.config.portals.len() {
            return;
        }
        self.delete_portal_password(idx);
        self.config.portals.remove(idx);
        self.selected = match self.selected {
            Some(s) if s == idx => None,
            Some(s) if s > idx => Some(s - 1),
            other => other,
        };
        self.picker_sel = self.selected.unwrap_or(0);
        self.save_config();
        self.notice = None;
    }

    fn log_status(&self) -> String {
        let (title, _, _) = bridge::status_for(&self.state);
        match self.selected_portal() {
            Some(p) if self.connected() => format!("{} — {}", title, p.name),
            _ => format!("{} — RustyConnect", title),
        }
    }
}

impl App for RustyConnect {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // First frame: install the waker so the session pump and tray can
        // schedule repaints, then drain whatever already queued up.
        {
            let mut slot = self.wake.lock().unwrap();
            if slot.is_none() {
                *slot = Some(ui.waker());
            }
        }
        self.pump();
        if self.quitting {
            tracing::info!("ui: quitting flag seen, calling ui.quit()");
            ui.quit();
            return;
        }

        match self.config.settings.theme {
            Theme::System => ui.set_appearance(cpui::Appearance::System),
            Theme::Light => ui.set_appearance(cpui::Appearance::Light),
            Theme::Dark => ui.set_appearance(cpui::Appearance::Dark),
        }

        let theme = ui.theme();
        let colors = Colors::from(&theme);

        ui.column()
            .fill()
            .bg(colors.background)
            .text_color(colors.foreground)
            .drag_window()
            .children(|ui| {
                self.status_section(ui, &colors);
                self.tab_bar(ui, &colors);
                self.tab_content(ui, &colors);
            });

        // Open dialogs whose state flags are set. This must run AFTER the
        // main UI: clicks earlier in this same pass (e.g. "Add portal…")
        // set the flags, and `open_dialog` has to see them before
        // `ui.dialog(...)` registers the dialog for the frame.
        if self.password_portal.is_some() {
            ui.open_dialog("password");
        }
        if self.challenge.is_some() {
            ui.open_dialog("verification");
        }
        if self.editor_open {
            ui.open_dialog("editor");
        }

        self.password_dialog(ui);
        self.verification_dialog(ui);
        self.editor_dialog(ui);
        // `storage_confirm_open` is set by a click inside the editor
        // dialog above, so its open_dialog must come after it — same-pass
        // flags are only visible to open_dialog calls that run later.
        if self.storage_confirm_open {
            ui.open_dialog("pw-storage");
        }
        self.storage_confirm_dialog(ui);
    }

    fn close_requested(&mut self, window: Window) -> bool {
        // A real quit is already in progress (`ui.quit()` closes the window
        // through this callback): never hide-to-tray again or the app
        // would veto its own exit and hang with a hidden window.
        if self.quitting {
            return true;
        }
        // Only Windows can actually hide the window (via Win32 in
        // `set_main_window_visible`); elsewhere vetoing the close would
        // strand a visible window, so let it quit.
        let can_hide = cfg!(windows) && self.tray.is_some();
        if window == Window::MAIN && can_hide && self.config.settings.close_to_tray {
            bridge::set_main_window_visible(false);
            self.window_visible = false;
            tracing::info!("window hidden to tray; the session keeps running");
            return false;
        }
        self.quitting = true;
        true
    }
}

/// Semantic colors pulled from the active CPUI theme once per frame.
struct Colors {
    background: Color,
    foreground: Color,
    surface: Color,
    muted: Color,
    border: Color,
    border_strong: Color,
    accent: Color,
    selection: Color,
}

impl Colors {
    fn from(t: &cpui::Theme) -> Self {
        Self {
            background: t.background,
            foreground: t.foreground,
            surface: t.surface,
            muted: t.muted,
            border: t.border,
            border_strong: t.border_strong,
            accent: t.accent,
            selection: t.selection,
        }
    }
}

fn rgb(hex: u32) -> Color {
    Color::hex(hex)
}

impl RustyConnect {
    /// Status card + portal picker + Connect button + notice line.
    fn status_section(&mut self, ui: &mut Ui<'_>, c: &Colors) {
        let (title, subtitle, dot) = bridge::status_for(&self.state);
        let subtitle = if self.busy() {
            self.stage.clone().unwrap_or(subtitle)
        } else {
            subtitle
        };
        let is_error = matches!(self.state, ConnState::Error(_));
        let empty = self.config.portals.is_empty();
        let connected = self.connected();
        let busy = self.busy();
        let prompt_hint = if self.prompting() {
            "Waiting for your credentials…"
        } else if self.saml_waiting() {
            "Waiting for browser authentication…"
        } else {
            ""
        };

        ui.column().w_fill().p(16.).gap(12.).children(|ui| {
            // Status card
            ui.column()
                .w_fill()
                .p(16.)
                .gap(8.)
                .bg(c.surface)
                .border(1., c.border)
                .rounded(8.)
                .items_center()
                .children(|ui| {
                    if !empty {
                        ui.row().gap(9.).items_center().children(|ui| {
                            ui.row().size(12., 12.).rounded_full().bg(rgb(dot));
                            ui.text(title.clone()).font_bold().text_size(16.);
                        });
                    }
                    if is_error {
                        let err = match &self.state {
                            ConnState::Error(e) => e.clone(),
                            _ => String::new(),
                        };
                        ui.row()
                            .w_fill()
                            .px(12.)
                            .py(8.)
                            .gap(8.)
                            .bg(rgb(0xf9e9e7))
                            .border(1., rgb(0xe0b4b0))
                            .rounded(6.)
                            .children(|ui| {
                                ui.text("!").font_bold().text_color(rgb(0x8c2f24));
                                ui.text(err).text_size(13.).text_color(rgb(0x8c2f24));
                            });
                    } else if !empty {
                        ui.text(subtitle.clone()).muted().text_size(12.);
                    }
                    if connected {
                        self.details_box(ui, c);
                    }
                    if empty && ui.button("Add portal…").primary().clicked() {
                        self.open_editor(None);
                    }
                });

            // Portal picker + Connect / Disconnect button
            if !empty {
                if !self.prompting() && !self.saml_waiting() {
                    // Snapshot options: `self` is borrowed mutably by the
                    // surrounding closures, so build the list up front.
                    // `None` is the "Select a portal" placeholder entry.
                    let mut opts: Vec<(Option<usize>, String)> =
                        vec![(None, "Select a portal".to_string())];
                    opts.extend(
                        self.config
                            .portals
                            .iter()
                            .enumerate()
                            .map(|(i, p)| (Some(i), format!("{} — {}", p.name, p.portal))),
                    );
                    let mut sel = self.selected;
                    if ui.select(&mut sel, &opts).w_fill().changed() {
                        self.selected = sel;
                        self.picker_sel = sel.unwrap_or(0);
                    }
                }
                let label = if connected || busy {
                    "Disconnect"
                } else {
                    "Connect"
                };
                let btn = ui.button(label).w(cpui::Sizing::FILL);
                let btn = if connected || busy {
                    btn
                } else {
                    btn.primary()
                };
                if btn.clicked() {
                    if connected || busy {
                        self.session.disconnect();
                    } else {
                        self.start_connect();
                    }
                }
            }
            if !prompt_hint.is_empty() {
                ui.text(prompt_hint).muted().text_size(11.);
            }
            if !empty {
                if let Some(n) = &self.notice {
                    ui.text(n.clone()).muted().text_size(11.);
                }
            }
        });
    }

    /// Portal/username/tunnel-IP details shown while connected.
    fn details_box(&mut self, ui: &mut Ui<'_>, c: &Colors) {
        let (portal, username, ip) = match &self.state {
            ConnState::Connected(info) => (
                self.selected_portal()
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| info.gateway.clone()),
                self.selected_portal()
                    .map(|p| p.username.clone())
                    .unwrap_or_default(),
                info.ip.clone(),
            ),
            _ => (String::new(), String::new(), String::new()),
        };
        ui.column()
            .w_fill()
            .px(12.)
            .py(8.)
            .gap(4.)
            .bg(c.muted.alpha(0.4))
            .border(1., c.border)
            .rounded(6.)
            .children(|ui| {
                for (k, v) in [
                    ("Portal", portal),
                    ("Username", username),
                    ("Tunnel IP", ip),
                ] {
                    ui.row().w_fill().gap(8.).children(|ui| {
                        ui.text(k).muted().text_size(13.);
                        ui.spacer();
                        ui.text(v).text_size(13.);
                    });
                }
            });
    }

    /// Bottom tab bar.
    fn tab_bar(&mut self, ui: &mut Ui<'_>, c: &Colors) {
        ui.row()
            .h(48.)
            .px(10.)
            .bg(c.surface)
            .border(1., c.border)
            .items_center()
            .children(|ui| {
                ui.tabs(&mut self.tab, TABS);
            });
    }

    /// Content area for the active tab.
    fn tab_content(&mut self, ui: &mut Ui<'_>, c: &Colors) {
        match self.tab {
            Tab::Portals => self.portals_tab(ui, c),
            Tab::Log => self.log_tab(ui, c),
            Tab::Settings => self.settings_tab(ui, c),
        }
    }

    fn portals_tab(&mut self, ui: &mut Ui<'_>, c: &Colors) {
        // Snapshot rows so `self` stays free for click handlers.
        let rows: Vec<(usize, String, String)> = self
            .config
            .portals
            .iter()
            .enumerate()
            .map(|(i, p)| (i, p.name.clone(), format!("{} — {}", p.name, p.portal)))
            .collect();
        let selected = self.selected;
        let has_rows = !rows.is_empty();
        ui.scroll().fill().p(16.).children(|ui| {
            ui.column().gap(10.).w_fill().children(|ui| {
                for (i, name, meta) in rows {
                    let is_sel = selected == Some(i);
                    let (_, row_resp) = ui
                        .row()
                        .w_fill()
                        .h(46.)
                        .px(10.)
                        .gap(10.)
                        .bg(if is_sel { c.selection } else { c.surface })
                        .border(1., if is_sel { c.accent } else { c.border })
                        .rounded(6.)
                        .items_center()
                        .children_with_response(|ui| {
                            ui.column().w_fill().gap(2.).children(|ui| {
                                ui.text(name).font_bold().text_size(13.);
                                ui.text(meta).muted().text_size(11.);
                            });
                            if ui.button("Edit").small().clicked() {
                                self.open_editor(Some(i));
                            }
                            if ui.button("Remove").small().danger().clicked() {
                                self.remove_portal(i);
                            }
                        });
                    if row_resp.clicked() {
                        self.selected = Some(i);
                        self.picker_sel = i;
                    }
                }
                ui.text("The selected portal is used when you press Connect.")
                    .muted()
                    .text_size(11.);
                // The status card already shows an "Add portal…" CTA when
                // the list is empty — don't duplicate it here.
                if has_rows && ui.button("Add portal…").clicked() {
                    self.open_editor(None);
                }
            });
        });
    }

    fn log_tab(&mut self, ui: &mut Ui<'_>, c: &Colors) {
        let log_text = self.log_text.clone();
        let status = self.log_status();
        let (_, _, dot) = bridge::status_for(&self.state);
        ui.column().fill().p(16.).gap(10.).children(|ui| {
            ui.row().gap(9.).items_center().children(|ui| {
                ui.row().size(10., 10.).rounded_full().bg(rgb(dot));
                ui.text(status).font_bold().text_size(13.);
                ui.spacer();
                if ui.button("Copy").small().clicked() && !log_text.is_empty() {
                    ui.copy_text(log_text.clone());
                }
            });
            ui.scroll()
                .fill()
                .bg(c.muted.alpha(0.3))
                .border(1., c.border_strong)
                .rounded(6.)
                .p(10.)
                .stick_to_end()
                .children(|ui| {
                    ui.text(if log_text.is_empty() {
                        "No output yet.".to_string()
                    } else {
                        log_text.clone()
                    })
                    .text_size(11.)
                    .selectable();
                });
            ui.text(
                "Log output can be selected and copied. Passwords are never written to the log.",
            )
            .muted()
            .text_size(11.);
        });
    }

    /// Settings tab: every control writes straight into `config.settings`
    /// and saves immediately — there is no draft or Save step.
    fn settings_tab(&mut self, ui: &mut Ui<'_>, _c: &Colors) {
        ui.scroll()
            .fill()
            .p(16.)
            .children(|ui| {
                ui.column().gap(8.).w_fill().max_w(560.).children(|ui| {
                    ui.text("Theme").muted().text_size(12.);
                    ui.row().gap(18.).children(|ui| {
                        if ui
                            .radio(&mut self.config.settings.theme, Theme::System, "System")
                            .changed()
                        {
                            self.save_config();
                        }
                        if ui
                            .radio(&mut self.config.settings.theme, Theme::Light, "Light")
                            .changed()
                        {
                            self.save_config();
                        }
                        if ui
                            .radio(&mut self.config.settings.theme, Theme::Dark, "Dark")
                            .changed()
                        {
                            self.save_config();
                        }
                    });
                    ui.separator();
                    if ui
                        .checkbox(
                            &mut self.config.settings.reconnect_on_drop,
                            "Reconnect on unexpected drop",
                        )
                        .changed()
                    {
                        self.save_config();
                    }
                    if ui
                        .checkbox(&mut self.config.settings.autostart, "Launch at login")
                        .changed()
                    {
                        self.save_config();
                        let autostart = self.config.settings.autostart;
                        if let Err(e) = autostart::apply(autostart) {
                            self.notice = Some(e);
                        }
                    }
                    if ui
                        .checkbox(
                            &mut self.config.settings.connect_at_startup,
                            "Connect on launch",
                        )
                        .changed()
                    {
                        self.save_config();
                    }
                    if ui
                        .checkbox(&mut self.config.settings.close_to_tray, "Close to tray")
                        .changed()
                    {
                        self.save_config();
                    }
                    if ui
                        .checkbox(
                            &mut self.config.settings.log_to_file,
                            "Write session logs to files",
                        )
                        .changed()
                    {
                        self.save_config();
                    }
                    if self.config.settings.log_to_file {
                        ui.row().gap(10.).items_center().children(|ui| {
                            ui.text("Keep last N session logs").text_size(13.);
                            ui.spacer();
                            ui.text_input(&mut self.log_keep_text).w(90.);
                        });
                        ui.text("Log directory").muted().text_size(12.);
                        if ui
                            .text_input(&mut self.config.settings.log_dir)
                            .placeholder("(empty — logs/ next to the app)")
                            .changed()
                        {
                            self.save_config();
                        }
                        // Parse the field back into the settings; invalid or
                        // out-of-range text leaves the setting untouched.
                        if let Ok(n) = self.log_keep_text.trim().parse::<u32>() {
                            let n = n.min(10000);
                            if n != self.config.settings.log_keep {
                                self.config.settings.log_keep = n;
                                self.save_config();
                            }
                        }
                        ui.text("One log file per connection session; oldest files are deleted beyond the limit.")
                            .muted()
                            .text_size(11.);
                    }
                    ui.separator();
                    ui.text("openconnect binary").muted().text_size(12.);
                    if ui
                        .text_input(&mut self.config.settings.openconnect_bin)
                        .placeholder("(empty — use PATH)")
                        .changed()
                    {
                        self.save_config();
                    }
                    ui.text("gpclient binary").muted().text_size(12.);
                    if ui
                        .text_input(&mut self.config.settings.gpclient_bin)
                        .placeholder("(empty — use PATH)")
                        .changed()
                    {
                        self.save_config();
                    }
                });
            });
    }

    fn password_dialog(&mut self, ui: &mut Ui<'_>) {
        let was_open = self.password_portal.is_some();
        let portal = self
            .password_portal
            .and_then(|i| self.config.portals.get(i));
        let (pname, phost, puser) = portal
            .map(|p| (p.name.clone(), p.portal.clone(), p.username.clone()))
            .unwrap_or_default();
        let storage = self
            .password_portal
            .and_then(|i| self.config.portals.get(i))
            .map(|p| p.password_storage)
            .unwrap_or(PasswordStorage::Keyring);
        let remember_label = match storage {
            PasswordStorage::Keyring => "Remember in system keyring",
            PasswordStorage::ConfigFile => "Remember in config file",
        };
        ui.dialog("password").title("VPN Password").children(|ui| {
            ui.column().gap(10.).p(16.).children(|ui| {
                ui.text(format!("Portal: {pname} ({phost})"))
                    .muted()
                    .text_size(12.);
                ui.text(format!("Password for {puser}"))
                    .muted()
                    .text_size(12.);
                let submitted = ui
                    .text_input(&mut self.password)
                    .password()
                    .placeholder("Password")
                    .submitted();
                ui.checkbox(&mut self.remember, remember_label);
                ui.row().gap(8.).justify_end().children(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.cancel_password();
                    }
                    if submitted || ui.button("Connect").primary().clicked() {
                        self.submit_password();
                    }
                });
            });
        });
        // `children` returns None on the first fade-in frame too, so it
        // cannot detect dismissal — ask the dialog registry instead.
        if self.password_portal.is_some() && !ui.is_dialog_open("password") {
            // Dismissed via scrim/Escape.
            self.cancel_password();
        }
        if self.password_portal.is_none() && was_open {
            ui.close_dialog("password");
        }
    }

    fn verification_dialog(&mut self, ui: &mut Ui<'_>) {
        let was_open = self.challenge.is_some();
        let msg = self.challenge.clone().unwrap_or_default();
        ui.dialog("verification")
            .title("Verification Code")
            .children(|ui| {
                ui.column().gap(10.).p(16.).children(|ui| {
                    ui.text(msg).text_size(13.);
                    let submitted = ui
                        .text_input(&mut self.verification_code)
                        .placeholder("Code")
                        .submitted();
                    ui.row().gap(8.).justify_end().children(|ui| {
                        if ui.button("Cancel").clicked() {
                            self.cancel_challenge();
                        }
                        if submitted || ui.button("OK").primary().clicked() {
                            self.submit_challenge();
                        }
                    });
                });
            });
        if self.challenge.is_some() && !ui.is_dialog_open("verification") {
            self.cancel_challenge();
        }
        if self.challenge.is_none() && was_open {
            ui.close_dialog("verification");
        }
    }

    fn editor_dialog(&mut self, ui: &mut Ui<'_>) {
        let was_open = self.editor_open;
        let is_new = self.editing.is_none();
        let title = if is_new { "Add Portal" } else { "Edit Portal" };
        ui.dialog("editor").title(title).children(|ui| {
            // The dialog panel already scrolls overflow — a nested
            // ui.scroll().fill() would collapse to zero height here.
            ui.column().gap(8.).p(16.).w_fill().children(|ui| {
                ui.text("Name").muted().text_size(12.);
                ui.text_input(&mut self.ed_name).placeholder("Display name");
                ui.text("Portal hostname").muted().text_size(12.);
                ui.text_input(&mut self.ed_host)
                    .placeholder("vpn.example.com");
                ui.text("Username").muted().text_size(12.);
                ui.text_input(&mut self.ed_username).placeholder("username");
                ui.text("Auth").muted().text_size(12.);
                ui.row().gap(18.).children(|ui| {
                    ui.radio(&mut self.ed_saml, false, "Password");
                    ui.radio(&mut self.ed_saml, true, "SAML (browser)");
                });
                ui.text("Backend").muted().text_size(12.);
                ui.row().gap(18.).children(|ui| {
                    ui.radio(&mut self.ed_gpclient, false, "openconnect");
                    ui.radio(&mut self.ed_gpclient, true, "gpclient");
                });
                ui.text("HIP report").muted().text_size(12.);
                ui.text("Some portals require a host posture report before connecting.")
                    .muted()
                    .text_size(11.);
                ui.row().gap(18.).children(|ui| {
                    ui.radio(&mut self.ed_hip, HipReport::Auto, "Auto");
                    ui.radio(&mut self.ed_hip, HipReport::Off, "Off");
                    ui.radio(&mut self.ed_hip, HipReport::BuiltIn, "Built-in");
                });
                ui.row().gap(18.).children(|ui| {
                    ui.radio(
                        &mut self.ed_hip,
                        HipReport::CustomScript(std::path::PathBuf::new()),
                        "Custom script…",
                    );
                });
                if matches!(self.ed_hip, HipReport::CustomScript(_)) {
                    ui.text_input(&mut self.ed_hip_script)
                        .placeholder("Path to HIP script (prints XML on stdout)");
                }
                ui.text("Gateway (optional)").muted().text_size(12.);
                ui.text_input(&mut self.ed_gateway)
                    .placeholder("Direct gateway address — skips portal discovery");
                ui.checkbox(
                    &mut self.ed_reuse,
                    "Reuse saved login and password for repeated prompts",
                );
                ui.text("Saved credentials will be reused when the portal asks again.")
                    .muted()
                    .text_size(11.);
                ui.text("Password storage").muted().text_size(12.);
                ui.row().gap(18.).children(|ui| {
                    ui.radio(
                        &mut self.ed_storage,
                        PasswordStorage::Keyring,
                        "System keyring",
                    );
                    if ui
                        .radio(
                            &mut self.ed_storage,
                            PasswordStorage::ConfigFile,
                            "Config file",
                        )
                        .changed()
                    {
                        self.storage_confirm_open = true;
                    }
                });
                if !self.editor_error.is_empty() {
                    ui.text(self.editor_error.clone())
                        .text_color(rgb(0xc0392b))
                        .text_size(12.);
                }
                ui.row().gap(10.).justify_end().children(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.cancel_editor();
                    }
                    if ui.button("Save").primary().clicked() {
                        self.save_editor();
                    }
                });
            });
        });
        if self.editor_open && !ui.is_dialog_open("editor") {
            self.cancel_editor();
        }
        if !self.editor_open && was_open {
            ui.close_dialog("editor");
        }
    }

    /// "Store the password in config.json?" confirmation shown when the
    /// portal editor's storage radio switches to Config file. "No" (or
    /// dismissing the dialog) falls back to the system keyring.
    fn storage_confirm_dialog(&mut self, ui: &mut Ui<'_>) {
        let was_open = self.storage_confirm_open;
        ui.dialog("pw-storage")
            .title("Store password in config file?")
            .children(|ui| {
                ui.column().gap(10.).p(16.).w_fill().children(|ui| {
                    ui.text("The password will be saved in plaintext in config.json. Anyone who can read that file can sign in to your VPN.")
                        .text_size(13.);
                    ui.row().gap(8.).justify_end().children(|ui| {
                        if ui.button("No").clicked() {
                            self.ed_storage = PasswordStorage::Keyring;
                            self.storage_confirm_open = false;
                        }
                        if ui.button("Yes").primary().clicked() {
                            self.storage_confirm_open = false;
                        }
                    });
                });
            });
        if self.storage_confirm_open && !ui.is_dialog_open("pw-storage") {
            // Dismissed via scrim/Escape — same as "No".
            self.ed_storage = PasswordStorage::Keyring;
            self.storage_confirm_open = false;
        }
        if !self.storage_confirm_open && was_open {
            ui.close_dialog("pw-storage");
        }
    }
}

impl Drop for RustyConnect {
    fn drop(&mut self) {
        tracing::info!("app: dropping");
        self.close_session_log();
        tracing::info!("app: dropped");
    }
}

/// Spawn the thread that forwards session events into the UI's queue and
/// wakes it. Runs for the app's lifetime; ends when the session channel
/// closes.
fn spawn_event_pump(mut rx: UnboundedReceiver<ConnEvent>, pending: PendingEvents, wake: WakeSlot) {
    std::thread::spawn(move || {
        while let Some(ev) = rx.blocking_recv() {
            pending.lock().unwrap().push_back(ev);
            if let Some(w) = wake.lock().unwrap().as_ref() {
                w.wake();
            }
        }
    });
}

fn main() -> Result<(), cpui::Error> {
    #[cfg(windows)]
    ensure_elevated();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let _instance = single_instance::claim();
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

    let pending: PendingEvents = Arc::new(Mutex::new(VecDeque::new()));
    let wake: WakeSlot = Arc::new(Mutex::new(None));
    let tray_actions: TrayActions = Arc::new(Mutex::new(Vec::new()));

    spawn_event_pump(event_rx, Arc::clone(&pending), Arc::clone(&wake));

    let mut app = RustyConnect::new(
        AppConfig::load(),
        session,
        pending,
        Arc::clone(&tray_actions),
        Arc::clone(&wake),
    );
    app.tray = tray::start(Arc::clone(&tray_actions), Arc::clone(&wake));
    if app.tray.is_none() {
        tracing::info!("system tray unavailable; close-to-tray disabled");
    }

    cpui::run(Options::new("RustyConnect").size(500., 660.), app)
}

/// gpclient's `connect` command requires a high-integrity token on Windows
/// (it creates a system-wide TUN device). Relaunch ourselves elevated via
/// ShellExecute with `SW_HIDE` so neither the GUI nor the VPN backend shows a
/// console window.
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
        if IsUserAnAdmin() != 0 || std::env::var_os("RUSTYCONNECT_NO_ELEVATE").is_some() {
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
            0, // SW_HIDE
        );
        if result as isize > 32 {
            std::process::exit(0);
        }
        // Elevation declined: continue unelevated so the GUI can still open;
        // the connect attempt will surface gpclient's own error.
    }
}
