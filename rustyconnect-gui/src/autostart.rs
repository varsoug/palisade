//! Login autostart.
//!
//! - Unix: a plain `.desktop` file in `$XDG_CONFIG_HOME/autostart`, which
//!   GNOME, KDE and most other desktops honour. Unlike a systemd user unit
//!   this needs no service manager API and no extra dependency.
//! - Windows: a `RustyConnect` value under the per-user `Run` registry key,
//!   managed through `reg.exe` so no registry crate is needed.

#[cfg(windows)]
#[allow(unused_imports)]
pub use windows::{apply, is_enabled};

#[cfg(not(windows))]
use std::path::PathBuf;

/// Apply the requested autostart state. Returns an error string suitable for
/// showing in the UI; a no-op when the state already matches.
#[cfg(not(windows))]
pub fn apply(enabled: bool) -> Result<(), String> {
    let Some(path) = entry_path() else {
        return Err("no config directory for the autostart entry".into());
    };

    if !enabled {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("could not remove autostart entry: {e}")),
        };
    }

    let exe = std::env::current_exe()
        .map_err(|e| format!("could not resolve the executable path: {e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    }
    let contents = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=RustyConnect\n\
         Comment=Open-source GlobalProtect VPN client\n\
         Exec={}\n\
         Icon=network-vpn\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        exe.display()
    );
    std::fs::write(&path, contents).map_err(|e| format!("could not write autostart entry: {e}"))
}

/// Whether an autostart entry currently exists.
#[cfg(not(windows))]
pub fn is_enabled() -> bool {
    entry_path().map(|p| p.exists()).unwrap_or(false)
}

#[cfg(not(windows))]
fn entry_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("autostart").join("rustyconnect.desktop"))
}

#[cfg(windows)]
mod windows {
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "RustyConnect";
    /// Pre-rename value name; removed on the next `apply` so a stale entry
    /// pointing at the old `palisade.exe` path cannot linger.
    const LEGACY_VALUE: &str = "Palisade";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Full path: RustyConnect runs elevated, and a bare `reg` is looked up in
    /// the exe's own (possibly user-writable) directory first.
    fn reg_exe() -> PathBuf {
        std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32")
            .join("reg.exe")
    }

    fn reg(args: &[&str]) -> std::io::Result<std::process::Output> {
        Command::new(reg_exe())
            .args(args)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
    }

    /// Apply the requested autostart state. Returns an error string suitable
    /// for showing in the UI; a no-op when the state already matches.
    pub fn apply(enabled: bool) -> Result<(), String> {
        if !enabled {
            if !is_enabled() {
                return Ok(());
            }
            let out = reg(&["delete", RUN_KEY, "/v", VALUE, "/f"])
                .map_err(|e| format!("could not run reg.exe: {e}"))?;
            return if out.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "could not remove autostart entry: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            };
        }
        let exe = std::env::current_exe()
            .map_err(|e| format!("could not resolve the executable path: {e}"))?;
        let data = format!("\"{}\"", exe.display());
        let out = reg(&[
            "add", RUN_KEY, "/v", VALUE, "/t", "REG_SZ", "/d", &data, "/f",
        ])
        .map_err(|e| format!("could not run reg.exe: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "could not write autostart entry: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        // Migration: drop the pre-rename `Palisade` value (it points at the
        // old exe path). Best-effort — failure must not fail the apply.
        if is_enabled_legacy() {
            let _ = reg(&["delete", RUN_KEY, "/v", LEGACY_VALUE, "/f"]);
        }
        Ok(())
    }

    fn is_enabled_legacy() -> bool {
        reg(&["query", RUN_KEY, "/v", LEGACY_VALUE])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Whether the `Run` value currently exists (either the current or the
    /// pre-rename name, so a not-yet-migrated install still reports enabled).
    pub fn is_enabled() -> bool {
        is_enabled_legacy()
            || reg(&["query", RUN_KEY, "/v", VALUE])
                .map(|o| o.status.success())
                .unwrap_or(false)
    }
}
