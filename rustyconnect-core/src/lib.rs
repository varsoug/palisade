//! RustyConnect core: manages OpenConnect child processes that speak the
//! Palo Alto GlobalProtect protocol, plus config and credential storage.
//!
//! Secrets (VPN passwords) live in the OS keyring by default; storing them
//! in `config.json` is an explicit per-portal opt-in
//! (`PortalConfig::password_storage`).

mod config;
#[cfg(windows)]
pub mod gpconnect;
pub mod netinfo;
mod session;

pub use config::{
    AppConfig, AuthMode, Backend, HipReport, PasswordStorage, PortalConfig, Settings, Theme,
};
pub use netinfo::NetInfo;
pub use session::{
    ConnEvent, ConnState, Session, TunnelInfo, DEFAULT_GPCLIENT_BIN, DEFAULT_OPENCONNECT_BIN,
};

use keyring::Entry;

const KEYRING_SERVICE: &str = "rustyconnect";
/// Service name used before the Palisade → RustyConnect rename; entries are
/// read as a fallback so existing users keep their stored passwords.
const LEGACY_KEYRING_SERVICE: &str = "palisade";

fn entry(service: &str, portal: &str, username: &str) -> Result<Entry, keyring::Error> {
    Entry::new(service, &format!("{portal}|{username}"))
}

/// Store a portal password in the OS keyring.
pub fn store_password(portal: &str, username: &str, password: &str) -> Result<(), keyring::Error> {
    entry(KEYRING_SERVICE, portal, username)?.set_password(password)
}

/// Read a portal password from the OS keyring (None if not stored). Falls
/// back to the pre-rename `palisade` service so migrated users keep working.
pub fn get_password(portal: &str, username: &str) -> Option<String> {
    entry(KEYRING_SERVICE, portal, username)
        .and_then(|e| e.get_password())
        .ok()
        .or_else(|| {
            entry(LEGACY_KEYRING_SERVICE, portal, username)
                .and_then(|e| e.get_password())
                .ok()
        })
}

/// Delete a stored portal password (from both the current and the legacy
/// pre-rename service, so a migrated entry cannot resurrect).
pub fn delete_password(portal: &str, username: &str) -> Result<(), keyring::Error> {
    let _ = entry(LEGACY_KEYRING_SERVICE, portal, username).and_then(|e| e.delete_credential());
    entry(KEYRING_SERVICE, portal, username)?.delete_credential()
}
