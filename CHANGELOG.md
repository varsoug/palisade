# Changelog

All notable changes to RustyConnect. The project was renamed from Palisade
during development; pre-rename history lives in git.

## [Unreleased]

### Added

- CPUI native GUI (`cpui` crate): portal list editor, password and
  one-time-code dialogs, rolling log view, settings — no webview.
- Windows system tray (`Shell_NotifyIconW`): left-click toggles the window,
  middle-click toggles the tunnel, right-click menu (Show / Connect /
  Disconnect / Quit). Solar Bold icons, theme-aware via
  `WM_THEMECHANGED`/`WM_SETTINGCHANGE("ImmersiveColorSet")`.
- Close-to-tray on Windows (hidden window keeps the session alive).
- Reconnect on wake: `WM_POWERBROADCAST` resume triggers a clean
  stop→connect cycle when `reconnect_on_drop` is on.
- Second-instance activation: a new launch shows the running instance
  (`FindWindowW` + `WM_TRAY_SHOW`) instead of starting a second session.
- Per-portal secrets: password storage is Keyring (default) or ConfigFile
  (opt-in with warning) per portal.
- Per-portal HIP report (`PortalConfig.hip_report`): Auto / Off / Built-in /
  custom script — mapped to openconnect `--csd-wrapper` and gpclient `--hip`.
- Per-portal direct-gateway connect (`PortalConfig.gateway`): gpclient
  `--as-gateway`, openconnect pointed at the gateway host directly.
- Connection-info probes (`rustyconnect_core::netinfo::NetInfo`): tunnel IP,
  routes, DNS, traffic counters — data layer for the connection-details UI.
- Windows self-elevation via `ShellExecuteW(runas)`; `RUSTYCONNECT_NO_ELEVATE`
  for debugging.
- GPConnect service cleanup: graceful disconnect and stale-session cleanup
  restart the service so routes/DNS are restored; stale detection skips the
  restart when no tunnel/adapter/stray process exists.
- Config migration from Palisade: legacy config files are adopted/merged,
  keyring falls back to the `palisade` service, the `Palisade` autostart
  Run value migrates to `RustyConnect`.
- NixOS-first packaging: flake, `services.rustyconnect` module, dev shell,
  `rustyconnect-helper` privileged-helper workspace (Linux).

### Fixed

- Tray actions queued forever behind a Win32-hidden window (no `WM_PAINT`
  → no frames): tray actions now unhide the main window first.
- `ipconfig /all` tunnel-IP parsing never matched (blank line after each
  adapter header reset the section state).
- Portal auth rejection (`auth-failed`/`status=512`) treated as terminal —
  no reconnect loop.
- Password written through `input_slot` on Windows (gpclient blocks on
  `read_line()` otherwise).

## [0.1.0] — never released under this name

Development line; see git history for the egui/Slint/CPUI evolution.
