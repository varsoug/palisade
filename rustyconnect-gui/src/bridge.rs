use rustyconnect_core::ConnState;

/// Map a connection state to the status title, subline and dot RGB used by the UI.
pub fn status_for(state: &ConnState) -> (String, String, u32) {
    match state {
        ConnState::Disconnected => (
            "Not Connected".into(),
            "Select a portal and press Connect.".into(),
            0x8a8a8a,
        ),
        ConnState::Authenticating => (
            "Authenticating…".into(),
            "Checking credentials".into(),
            0xc8871a,
        ),
        ConnState::Connecting => (
            "Connecting…".into(),
            "Retrieving configuration…".into(),
            0xc8871a,
        ),
        ConnState::Disconnecting => (
            "Disconnecting…".into(),
            "Restoring network…".into(),
            0xc8871a,
        ),
        ConnState::Connected(info) => (
            "Connected".into(),
            if info.ip.is_empty() {
                info.gateway.clone()
            } else {
                format!("{} — {}", info.gateway, info.ip)
            },
            0x2e8b3d,
        ),
        ConnState::Error(e) => ("Error".into(), e.clone(), 0xc0392b),
    }
}

/// Strip CSI and OSC escape sequences and trailing whitespace from a log line.
pub fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            _ => {
                chars.next();
            }
        }
    }
    out.trim_end().to_string()
}

/// Reject blank credentials and verification codes before they reach the session.
pub fn credential_valid(value: &str) -> bool {
    !value.trim().is_empty()
}

/// Portal editor needs a host and a username; display name is derived when blank.
pub fn portal_valid(name: &str, portal: &str, username: &str) -> bool {
    let _ = name;
    !portal.trim().is_empty() && !username.trim().is_empty()
}

/// Directory holding per-session log files. A non-empty `configured` path
/// wins; otherwise `logs/` next to the executable, falling back to the
/// platform cache dir when that is not writable.
pub fn log_dir(configured: &str) -> Option<std::path::PathBuf> {
    let configured = configured.trim();
    if !configured.is_empty() {
        let dir = std::path::PathBuf::from(configured);
        if std::fs::create_dir_all(&dir).is_ok() {
            return Some(dir);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let dir = dir.join("logs");
            if std::fs::create_dir_all(&dir).is_ok() {
                return Some(dir);
            }
        }
    }
    let dir = directories::ProjectDirs::from("com", "RustyConnect", "rustyconnect")?
        .cache_dir()
        .join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// `YYYYMMDD-HHMMSS` local-ish timestamp (UTC) for log file names. Sorting
/// these names chronologically is what `prune_session_logs` relies on.
pub fn log_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Pick a fresh `rustyconnect-<timestamp>-<portal>.log` path inside `dir`.
pub fn session_log_path(dir: &std::path::Path, portal: &str) -> std::path::PathBuf {
    let slug: String = portal
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    for n in 0..1000u32 {
        let name = if n == 0 {
            format!("rustyconnect-{}-{}.log", log_timestamp(), slug)
        } else {
            format!("rustyconnect-{}-{}-{}.log", log_timestamp(), slug, n)
        };
        let path = dir.join(name);
        if !path.exists() {
            return path;
        }
    }
    dir.join(format!(
        "rustyconnect-{}-{}-{}.log",
        log_timestamp(),
        slug,
        std::process::id()
    ))
}

/// Delete the oldest `rustyconnect-*.log` files so at most `keep` remain.
/// Returns how many files were removed.
pub fn prune_session_logs(dir: &std::path::Path, keep: u32) -> usize {
    let mut files: Vec<std::path::PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("rustyconnect-"))
                    && p.extension().is_some_and(|x| x == "log")
            })
            .collect(),
        Err(_) => return 0,
    };
    files.sort();
    let excess = files.len().saturating_sub(keep as usize);
    let mut removed = 0;
    for path in files.into_iter().take(excess) {
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Find our main window's HWND by PID + exact title. CPUI does not expose
/// the platform window handle, so close-to-tray and tray clicks locate it
/// through `EnumWindows` instead.
#[cfg(windows)]
pub fn main_hwnd() -> Option<isize> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    struct Find {
        pid: u32,
        title: Vec<u16>,
        found: isize,
    }

    unsafe extern "system" {
        fn EnumWindows(
            lp_enum_func: Option<unsafe extern "system" fn(isize, isize) -> i32>,
            l_param: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
        fn GetWindowTextW(hwnd: isize, text: *mut u16, count: i32) -> i32;
        fn GetWindowTextLengthW(hwnd: isize) -> i32;
    }

    unsafe extern "system" fn each(hwnd: isize, lparam: isize) -> i32 {
        let f = &mut *(lparam as *mut Find);
        if f.found != 0 {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != f.pid {
            return 1;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return 1;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), len + 1);
        buf.truncate(n.max(0) as usize);
        if buf == f.title {
            f.found = hwnd;
            return 0;
        }
        1
    }

    let mut title: Vec<u16> = OsStr::new("RustyConnect")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    title.pop(); // compare without the NUL
    let mut f = Find {
        pid: std::process::id(),
        title,
        found: 0,
    };
    unsafe {
        EnumWindows(Some(each), &mut f as *mut Find as isize);
    }
    (f.found != 0).then_some(f.found)
}

/// Show or hide the main window via Win32. Used for close-to-tray and tray
/// clicks; CPUI itself has no hide API.
#[cfg(windows)]
pub fn set_main_window_visible(visible: bool) {
    unsafe extern "system" {
        fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn IsIconic(hwnd: isize) -> i32;
    }
    const SW_HIDE: i32 = 0;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;
    let Some(hwnd) = main_hwnd() else { return };
    unsafe {
        if visible {
            let cmd = if IsIconic(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            ShowWindow(hwnd, cmd);
            SetForegroundWindow(hwnd);
        } else {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
pub fn set_main_window_visible(_visible: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_connection_states_to_mockup_status() {
        assert_eq!(
            status_for(&ConnState::Disconnected),
            (
                "Not Connected".into(),
                "Select a portal and press Connect.".into(),
                0x8a8a8a
            )
        );
        assert_eq!(
            status_for(&ConnState::Authenticating),
            (
                "Authenticating…".into(),
                "Checking credentials".into(),
                0xc8871a
            )
        );
        assert_eq!(
            status_for(&ConnState::Connecting),
            (
                "Connecting…".into(),
                "Retrieving configuration…".into(),
                0xc8871a
            )
        );
        assert_eq!(
            status_for(&ConnState::Connected(rustyconnect_core::TunnelInfo {
                gateway: "vpn.example.com".into(),
                ip: "10.0.0.1".into(),
                ..Default::default()
            })),
            (
                "Connected".into(),
                "vpn.example.com — 10.0.0.1".into(),
                0x2e8b3d
            )
        );
        assert_eq!(
            status_for(&ConnState::Error("authentication failed".into())),
            ("Error".into(), "authentication failed".into(), 0xc0392b)
        );
    }

    #[test]
    fn config_save_roundtrip_preserves_portal_and_settings() {
        let mut cfg = rustyconnect_core::AppConfig::default();
        cfg.portals.push(rustyconnect_core::PortalConfig {
            name: "Work".into(),
            portal: "vpn.example.com".into(),
            username: "alice".into(),
            auth: rustyconnect_core::AuthMode::Password,
            backend: rustyconnect_core::Backend::Openconnect,
            reuse_credentials: true,
            password: None,
            password_storage: rustyconnect_core::PasswordStorage::Keyring,
            hip_report: rustyconnect_core::HipReport::Auto,
            gateway: None,
        });
        cfg.last_portal = Some(0);
        cfg.settings.close_to_tray = true;
        let json = serde_json::to_string(&cfg).unwrap();
        let back: rustyconnect_core::AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cfg);
        // No portal password field: `password_storage` in settings is fine,
        // a stored secret under `"password":` is not.
        assert!(!json.contains("\"password\":"));
    }

    #[test]
    fn portal_crud_keeps_no_secrets() {
        let password = "super-secret-value";
        let portal = rustyconnect_core::PortalConfig {
            name: "Lab".into(),
            portal: "vpn.example.com".into(),
            username: "alice".into(),
            auth: rustyconnect_core::AuthMode::Password,
            backend: rustyconnect_core::Backend::Openconnect,
            reuse_credentials: true,
            password: None,
            password_storage: rustyconnect_core::PasswordStorage::Keyring,
            hip_report: rustyconnect_core::HipReport::Auto,
            gateway: None,
        };
        let json = serde_json::to_string(&portal).unwrap();
        assert!(!json.contains(password));
        assert_eq!(portal.portal, "vpn.example.com");
        assert_eq!(portal.username, "alice");
    }

    #[test]
    fn credential_validation_rejects_empty_values() {
        assert!(!credential_valid(""));
    }

    #[test]
    fn status_for_disconnected_shows_connect_subtitle() {
        let (title, subtitle, dot) = status_for(&ConnState::Disconnected);
        assert_eq!(title, "Not Connected");
        assert_eq!(subtitle, "Select a portal and press Connect.");
        assert_eq!(dot, 0x8a8a8a);
    }

    #[test]
    fn strips_csi_and_osc_sequences() {
        assert_eq!(
            strip_ansi("\u{1b}[?25l? Password: \u{1b}[12C\u{1b}[?25h"),
            "? Password:"
        );
        assert_eq!(strip_ansi("\u{1b}[?2004hplain text"), "plain text");
        assert_eq!(strip_ansi("a\u{1b}]0;title\u{7}b"), "ab");
        assert_eq!(strip_ansi("no escapes here"), "no escapes here");
    }

    #[test]
    fn portal_validation_rejects_missing_host_or_username() {
        assert!(portal_valid("Work", "vpn.example.com", "alice"));
        assert!(!portal_valid("Work", "", "alice"));
        assert!(!portal_valid("Work", "  ", "alice"));
        assert!(!portal_valid("Work", "vpn.example.com", ""));
        assert!(!portal_valid("", "vpn.example.com", " "));
    }
}
