use std::path::PathBuf;

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

/// Which program drives the tunnel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    /// Plain `openconnect --protocol=gp` CLI (default).
    #[default]
    Openconnect,
    /// `gpclient` (yuezk's GlobalProtect-openconnect). It does the portal
    /// login itself and speaks the MFA challenge forms that make some
    /// portals (e.g. `vpn.etsp.ru`) stall plain openconnect after the code
    /// is sent.
    Gpclient,
}

/// How a portal authenticates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthMode {
    /// Username + password (password comes from the configured storage or a
    /// prompt).
    Password,
    /// SAML SSO via an external browser (OpenConnect `--external-browser`).
    Saml,
}

/// One saved portal entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortalConfig {
    /// Display name shown in the UI (defaults to the portal host).
    pub name: String,
    /// Portal hostname, e.g. `vpn.example.com`.
    pub portal: String,
    pub username: String,
    pub auth: AuthMode,
    /// Tunnel backend. Configs written before this field existed load as
    /// `Openconnect`.
    #[serde(default)]
    pub backend: Backend,
    /// Answer repeated "Enter login credentials" prompts with the saved
    /// username and the stored password instead of making the user retype
    /// them. Where the password lives is controlled by
    /// `PortalConfig::password_storage`.
    #[serde(default = "default_true")]
    pub reuse_credentials: bool,
    /// Portal password kept inside this config entry. Only populated when
    /// `password_storage` is `ConfigFile` and the user checked "remember"
    /// on the password prompt. Plaintext — see the warning shown when the
    /// option is picked in the portal editor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Where this portal's remembered password is stored.
    #[serde(default)]
    pub password_storage: PasswordStorage,
    /// Host Information Profile (HIP) posture report. Portals that require
    /// one refuse the tunnel without it; `Auto` keeps the backend default.
    #[serde(default)]
    pub hip_report: HipReport,
    /// Gateway address for direct connect: when set, the client talks to the
    /// gateway itself instead of doing portal discovery first (gpclient gets
    /// `--as-gateway`; openconnect is pointed at the host directly). Empty /
    /// absent means the normal portal flow via `portal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Colour scheme for the app window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    /// Follow the desktop's dark/light preference.
    #[default]
    System,
    Dark,
    Light,
}

/// Host Information Profile (HIP) report submitted to portals that demand a
/// posture check before letting the tunnel up.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HipReport {
    /// Backend default: openconnect submits the `hipreport.sh` shipped next
    /// to its binary when one exists; gpclient follows the global
    /// `Settings::gpclient_hip` toggle.
    #[default]
    Auto,
    /// Never submit a HIP report.
    Off,
    /// The backend's built-in report generator (gpclient `--hip`;
    /// openconnect's bundled `hipreport.sh`).
    BuiltIn,
    /// Run this script instead; it must print the HIP XML on stdout
    /// (openconnect `--csd-wrapper`). gpclient has no custom-script flag —
    /// it falls back to `--hip` with a warning.
    CustomScript(PathBuf),
}

/// Where "remembered" portal passwords are stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PasswordStorage {
    /// OS keyring (Windows Credential Manager, Secret Service, Keychain).
    #[default]
    Keyring,
    /// Plaintext inside `config.json`, next to the portal profile. Anyone
    /// who can read the config file can read the password.
    ConfigFile,
}

/// Misc app settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Reconnect automatically when the tunnel drops unexpectedly.
    pub reconnect_on_drop: bool,
    /// Start the GUI at login (installs/removes an XDG autostart entry).
    pub autostart: bool,
    /// Connect to the last used portal as soon as the app starts, e.g. right
    /// after logging in when combined with `autostart`.
    pub connect_at_startup: bool,
    /// OpenConnect binary to spawn. Empty string means "the bundled copy
    /// (Windows release zip), else find `openconnect` on PATH". The NixOS
    /// module sets this to a sudo wrapper.
    pub openconnect_bin: String,
    /// gpclient binary to spawn (`Backend::Gpclient` portals). Empty string
    /// means "the bundled copy (Windows), else find `gpclient` on PATH".
    pub gpclient_bin: String,
    /// Closing or minimising hides the window to the tray instead of quitting,
    /// so the VPN can keep running without a taskbar entry.
    pub close_to_tray: bool,
    /// gpclient portals: pass `--ignore-tls-errors`. Skips certificate
    /// verification, so only enable it for portals with broken certificates.
    pub gpclient_ignore_tls_errors: bool,
    /// gpclient portals: pass `--hip` so a host posture report is submitted.
    /// Off by default: gpclient's HIP script fails when run by the root helper.
    pub gpclient_hip: bool,
    /// Colour scheme. Defaults to Following the desktop.
    #[serde(default)]
    pub theme: Theme,
    /// Write each connection session's output to `logs/` next to the
    /// executable (one file per connect, pruned to `log_keep` files).
    #[serde(default = "default_true")]
    pub log_to_file: bool,
    /// How many of the newest session log files to keep; older ones are
    /// deleted when a session ends.
    #[serde(default = "default_log_keep")]
    pub log_keep: u32,
    /// Directory for session log files. Empty means `logs/` next to the
    /// executable (falling back to the platform cache dir).
    #[serde(default)]
    pub log_dir: String,
}

fn default_log_keep() -> u32 {
    50
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            reconnect_on_drop: true,
            autostart: false,
            connect_at_startup: false,
            close_to_tray: false,
            gpclient_ignore_tls_errors: false,
            gpclient_hip: false,
            openconnect_bin: String::new(),
            gpclient_bin: String::new(),
            theme: Theme::System,
            log_to_file: true,
            log_keep: default_log_keep(),
            log_dir: String::new(),
        }
    }
}

impl Settings {
    /// Configured binary for `backend`, else the bundled one, or None to
    /// find it on PATH.
    pub fn bin_for(&self, backend: &Backend) -> Option<PathBuf> {
        let (s, name) = match backend {
            Backend::Openconnect => (self.openconnect_bin.trim(), "openconnect"),
            Backend::Gpclient => (self.gpclient_bin.trim(), "gpclient"),
        };
        if s.is_empty() {
            bundled_bin(name)
        } else {
            Some(PathBuf::from(s))
        }
    }
}

/// `<exe dir>\<name>\<name>.exe`, the layout of the Windows release zip.
#[cfg(windows)]
fn bundled_bin(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bin = exe.parent()?.join(name).join(format!("{name}.exe"));
    bin.is_file().then_some(bin)
}

#[cfg(not(windows))]
fn bundled_bin(_name: &str) -> Option<PathBuf> {
    None
}

/// The whole on-disk config (no secrets — those live in the keyring).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub portals: Vec<PortalConfig>,
    /// Index into `portals` of the last successfully used portal.
    pub last_portal: Option<usize>,
    pub settings: Settings,
}

impl AppConfig {
    fn config_path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("RUSTYCONNECT_CONFIG") {
            return Some(PathBuf::from(p));
        }
        ProjectDirs::from("com", "RustyConnect", "rustyconnect")
            .map(|d| d.config_dir().join("config.json"))
    }

    /// Config locations used before the Palisade → RustyConnect rename, in
    /// priority order. `PALISADE_CONFIG` is the old env override.
    fn legacy_config_paths() -> Vec<PathBuf> {
        // An explicit override replaces the whole search, like
        // `RUSTYCONNECT_CONFIG` does for the current path.
        if let Some(p) = std::env::var_os("PALISADE_CONFIG") {
            return vec![PathBuf::from(p)];
        }
        let mut paths = Vec::new();
        if let Some(d) = ProjectDirs::from("com", "Palisade", "palisade") {
            let dir = d.config_dir();
            paths.push(dir.join("config.json"));
            // Older builds kept a flat config.json next to the config dir.
            if let Some(parent) = dir.parent() {
                paths.push(parent.join("config.json"));
            }
        }
        paths
    }

    pub fn load() -> Self {
        let user: Option<AppConfig> = Self::config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok());
        if let Some(mut cfg) = user {
            // A fresh post-rename config can exist (created on first launch)
            // while the user's portals still live only in the pre-rename
            // files. Adopt them once, keeping the new file's settings.
            if cfg.portals.is_empty() && cfg.last_portal.is_none() {
                for path in Self::legacy_config_paths() {
                    let Some(legacy) = std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|s| serde_json::from_str::<AppConfig>(&s).ok())
                    else {
                        continue;
                    };
                    if legacy.portals.is_empty() {
                        continue;
                    }
                    tracing::info!(
                        "adopting {} portal(s) from {}",
                        legacy.portals.len(),
                        path.display()
                    );
                    cfg.portals = legacy.portals;
                    cfg.last_portal = legacy.last_portal;
                    if let Err(e) = cfg.save() {
                        tracing::warn!("portal migration save failed: {e}");
                    }
                    break;
                }
            }
            return cfg;
        }
        // Pre-rename config: adopt it and write it to the new location so the
        // migration happens exactly once. The old files are left in place.
        for path in Self::legacy_config_paths() {
            let Some(cfg) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str::<AppConfig>(&s).ok())
            else {
                continue;
            };
            tracing::info!("migrating config from {}", path.display());
            if let Err(e) = cfg.save() {
                tracing::warn!("config migration save failed: {e}");
            }
            return cfg;
        }
        // System-wide fallback (written by the NixOS module): only used when
        // the user has no config of their own. Overridable for tests.
        let system_path = std::env::var("RUSTYCONNECT_SYSTEM_CONFIG")
            .or_else(|_| std::env::var("GPCONNECT_SYSTEM_CONFIG"))
            .unwrap_or_else(|_| "/etc/rustyconnect/config.json".into());
        std::fs::read_to_string(system_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = Self::config_path() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no config directory on this platform",
            ));
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap())?;
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// `AppConfig::load` reads process env vars; tests that set them must not
    /// run concurrently.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn roundtrip() {
        let mut cfg = AppConfig::default();
        cfg.portals.push(PortalConfig {
            name: "Work".into(),
            portal: "vpn.example.com".into(),
            username: "alice".into(),
            auth: AuthMode::Saml,
            backend: Backend::Gpclient,
            reuse_credentials: true,
            password: None,
            password_storage: PasswordStorage::Keyring,
            hip_report: HipReport::Auto,
            gateway: None,
        });
        cfg.last_portal = Some(0);
        let json = serde_json::to_string(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
        assert!(back.settings.reconnect_on_drop);
    }

    #[test]
    fn legacy_config_gains_defaults() {
        // A config written before `backend`/`gpclient_bin` existed must still
        // load: portals default to the openconnect backend.
        let json = r#"{
            "portals": [
                { "name": "ETSP", "portal": "vpn.etsp.ru", "username": "u", "auth": "Password" }
            ],
            "last_portal": 0,
            "settings": { "reconnect_on_drop": false, "autostart": false,
                          "openconnect_bin": "/opt/wrapper" }
        }"#;
        let cfg: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.portals[0].backend, Backend::Openconnect);
        // Reuse defaults to on: an existing portal should not start asking for
        // credentials again just because the field did not exist yet.
        assert!(cfg.portals[0].reuse_credentials);
        assert_eq!(cfg.settings.gpclient_bin, "");
        assert_eq!(cfg.settings.openconnect_bin, "/opt/wrapper");
        // Colour scheme defaults to following the desktop.
        assert_eq!(cfg.settings.theme, Theme::System);
    }

    #[test]
    fn bin_for_backend() {
        let mut s = Settings::default();
        assert_eq!(s.bin_for(&Backend::Openconnect), None);
        assert_eq!(s.bin_for(&Backend::Gpclient), None);
        s.openconnect_bin = "  ".into();
        s.gpclient_bin = "/usr/bin/gpclient".into();
        assert_eq!(s.bin_for(&Backend::Openconnect), None);
        assert_eq!(
            s.bin_for(&Backend::Gpclient),
            Some(PathBuf::from("/usr/bin/gpclient"))
        );
    }

    #[test]
    fn defaults_when_missing() {
        // Point XDG_CONFIG_HOME at an empty dir so the test is independent of
        // the machine's real config (and of /etc/rustyconnect provisioned by the
        // NixOS module, which load() may legitimately pick up).
        let _env = ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join("rustyconnect-test-empty-config");
        std::fs::create_dir_all(&tmp).unwrap();
        // SAFETY: tests run single-threaded per process; we only read the var
        // inside AppConfig::load.
        unsafe { std::env::set_var("RUSTYCONNECT_CONFIG", tmp.join("nope.json")) };
        unsafe { std::env::set_var("RUSTYCONNECT_SYSTEM_CONFIG", tmp.join("nope.json")) };
        unsafe { std::env::set_var("GPCONNECT_SYSTEM_CONFIG", tmp.join("nope.json")) };
        // Point the legacy lookup at nothing too, or a real pre-rename config
        // on the dev machine would be adopted by this test.
        unsafe { std::env::set_var("PALISADE_CONFIG", tmp.join("nope.json")) };
        assert_eq!(AppConfig::load(), AppConfig::default());
    }

    #[test]
    fn legacy_config_is_adopted_and_saved_to_new_path() {
        let _env = ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join("rustyconnect-test-legacy-config");
        std::fs::create_dir_all(&tmp).unwrap();
        let new_path = tmp.join("new").join("config.json");
        let old_path = tmp.join("old.json");
        std::fs::write(
            &old_path,
            r#"{"portals":[{"name":"ETSP","portal":"vpn.etsp.ru","username":"u","auth":"Password"}],"last_portal":0}"#,
        )
        .unwrap();
        // SAFETY: same single-threaded-per-process caveat as above.
        unsafe { std::env::set_var("RUSTYCONNECT_CONFIG", &new_path) };
        unsafe { std::env::set_var("PALISADE_CONFIG", &old_path) };
        unsafe { std::env::set_var("RUSTYCONNECT_SYSTEM_CONFIG", tmp.join("nope.json")) };
        let cfg = AppConfig::load();
        assert_eq!(cfg.portals.len(), 1);
        assert_eq!(cfg.portals[0].portal, "vpn.etsp.ru");
        // Migration writes the config to the new location; the old file stays.
        assert!(new_path.exists());
        assert!(old_path.exists());
    }

    #[test]
    fn legacy_portals_adopted_into_empty_new_config() {
        let _env = ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join("rustyconnect-test-merge-config");
        std::fs::create_dir_all(&tmp).unwrap();
        let new_path = tmp.join("config.json");
        let old_path = tmp.join("old.json");
        // New config: customized settings, but no portals yet.
        std::fs::write(&new_path, r#"{"portals":[],"settings":{"theme":"Dark"}}"#).unwrap();
        std::fs::write(
            &old_path,
            r#"{"portals":[{"name":"ETSP","portal":"vpn.etsp.ru","username":"u","auth":"Password"}],"last_portal":0}"#,
        )
        .unwrap();
        unsafe { std::env::set_var("RUSTYCONNECT_CONFIG", &new_path) };
        unsafe { std::env::set_var("PALISADE_CONFIG", &old_path) };
        unsafe { std::env::set_var("RUSTYCONNECT_SYSTEM_CONFIG", tmp.join("nope.json")) };
        let cfg = AppConfig::load();
        assert_eq!(cfg.portals.len(), 1);
        assert_eq!(cfg.portals[0].portal, "vpn.etsp.ru");
        // New file's settings win; portals were merged in and persisted.
        assert_eq!(cfg.settings.theme, Theme::Dark);
        let saved: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&new_path).unwrap()).unwrap();
        assert_eq!(saved.portals.len(), 1);
    }
}
