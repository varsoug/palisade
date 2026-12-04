# AGENTS.md

Guidance for AI coding agents working in this repository.

## Project overview

Palisade is an **open-source, cross-platform GUI client for Palo Alto
GlobalProtect VPN** — a free alternative to the official GlobalProtect client.
Written in Rust with a native Slint UI (`winit-skia-software` backend): no
webview, no Qt/GTK, single small binary. Windows is the primary target,
Linux/macOS best-effort.

The GlobalProtect protocol itself is **not reimplemented** — it is delegated to
an external program, chosen per portal (`PortalConfig.backend`):

- `openconnect --protocol=gp` (default), or
- `gpclient` (yuezk's GlobalProtect-openconnect), which does the portal login
  over HTTP itself and runs the tunnel through the openconnect library.

Either way Palisade manages the child process (spawn, password/OTP on the PTY,
output parsing, kill-on-drop, reconnect-on-drop), the connection state machine,
config, and the OS keyring.

## Repository layout

- `Cargo.toml` — workspace (members: `palisade-core`, `palisade-gui`).
- `palisade-core/` — library:
  - `src/session.rs` — `Session` spawns a background thread with its own
    current-thread tokio runtime (the GUI is synchronous). Builds the command
    line for the portal's `Backend` and spawns it with `kill_on_drop(true)`:
    - `Backend::Openconnect` — `openconnect --protocol=gp --os=win --user U`
      with optional `--csd-wrapper` (HIP), `--external-browser=xdg-open|open|cmd`
      (SAML) and the portal host last; password goes over stdin/PTY.
    - `Backend::Gpclient` — `gpclient --ignore-tls-errors connect <portal>
      --os=Windows --user U` (+ `--browser` for SAML) (note: gpclient wants
      `Windows`, openconnect wants `win`). A gpclient portal looks up
      `Settings.gpclient_bin` (default `gpclient` on `PATH`); it must never be
      launched through the `openconnect_bin` wrapper. gpclient does the portal
      login over HTTP and submits HIP itself. On Unix it requires a TTY for
      its prompts (`inquire` bails with "The input device is not a TTY"). On
      Windows child stdin is a pipe and the password is written from
      `pump_output` through the `input_slot` handle (see Deployment).
    On Unix the child runs on a PTY so follow-up prompts can be answered; echo
    is disabled before spawn and the password/OTP are only ever written to the
    PTY, never passed as argv. The pump task parses "Connected as …"/auth-failure
    lines into `ConnState`, emits `ConnEvent::Challenge` for OTP prompts, and
    restarts the child on unexpected exit when `settings.reconnect_on_drop` is
    set.
  - `src/config.rs` — `AppConfig` (portals, last used, settings) as JSON in the
    platform config dir. **Contains no secrets.**
  - `src/lib.rs` — keyring helpers (`keyring` crate, service `palisade`,
    account `portal|username`). Secrets never touch disk.
- `ui/` — Slint markup: `app.slint` (main window), `dialogs.slint`
  (password/verification/portal-editor/settings panels), `theme.slint`
  (palette + small widgets), `tray.slint` (SystemTrayIcon component,
  re-exported from `app.slint`). Compiled by `slint-build` in
  `palisade-gui/build.rs`.
- `palisade-gui/` — Slint binary (`palisade`): portal list editor, password
  prompt, connect/disconnect, rolling log view, settings, system tray.
  `src/main.rs` holds the `Controller` (all state lives in Rust; Slint only
  renders properties and emits callbacks), `src/bridge.rs` is the pure
  state→UI mapping (unit-tested, includes `tray_state`), and the tray is the
  `TrayIcon` Slint component (`ui/tray.slint`): `SystemTrayIcon` maps to
  `Shell_NotifyIcon` on Windows and StatusNotifierItem on Linux — no
  hand-rolled tray code. `src/autostart.rs` is XDG-only (Linux);
  `src/single_instance.rs` guards against a second instance.
- `flake.nix`, `module.nix`, `shell.nix`, `nix/` — NixOS-first packaging:
  `nix/package.nix` (buildRustPackage + wrapProgram: openconnect on PATH,
  GL/Wayland/X11 runtime libs), `module.nix` (NixOS module:
  `services.palisade.*` options; writes /etc/palisade/config.json, sudo
  wrapper + NOPASSWD sudoers for openconnect, `tun` module, keyring),
  `nix/dev-shell.nix` (verified dev environment), `shell.nix` (nix-shell alias).
  Flakes only see git-tracked files — `git add` new Nix files before building.
- `palisade-helper/` — a separate Linux-only workspace (not a member of the
  root workspace, so Windows builds are unaffected). It contains the
  privileged helper and its thin client. The GUI starts the root helper once
  through `pkexec`; the client passes stdio fds over a user-private Unix
  socket. All subsequent connect/disconnect/reconnect commands reuse that
  process, so there is only one authentication dialog. The helper reads
  trusted backend paths from `/usr/local/etc/palisade-helper.json`.
  `packaging/linux/` contains the polkit policy and installers.
- `docs/protocol-notes.md` — REA-backed reverse-engineering notes from the
  official GlobalProtect 5.2.13-48 installers in `win_mac_binaries/` (kept
  out of git; `win_mac_binaries/re/` is the extraction scratch dir).
  Installers and extracted binaries must not be committed (proprietary).

## Build / test

Primary (Nix):

- `nix develop` (or `nix-shell`) — dev environment with the pinned toolchain
  deps; then `cargo build`, `cargo clippy --all-targets -- -D warnings`,
  `cargo fmt`, `cargo test`. Keep clippy and fmt clean.
- `nix build` — package; `nix flake check` — package + NixOS module type-check.

Plain cargo on non-Nix systems works too (needs a Rust toolchain and
`dbus-1`/`openssl` dev packages for the keyring crate). The Linux helper is a
separate workspace: build it with
`cargo build --release --manifest-path palisade-helper/Cargo.toml`.

Tests: `cargo test` (unit tests in the crates; no integration tests yet —
real VPN connectivity is verified manually against a portal). On this host,
the rustup binary does NOT run (NixOS); use the dev shell.

## Conventions and cautions

- Keep the GUI dependency-light: no webview, no heavy widget frameworks. The
  UI is Slint (`slint = "1.9"`, `backend-winit` + `renderer-skia`, software
  rasterizer via `SLINT_BACKEND=winit-skia-software`).
- Slint `PopupWindow` only opens on an explicit `.show()` call — an `if`
  inside it does NOT auto-open. All dialogs are therefore in-window overlays
  in `app.slint` (`dialog-overlay`), not popups; do not reintroduce
  `PopupWindow` for them or the dimming layer will swallow every click while
  the dialog stays invisible.
- Nothing async in the GUI crate; all async work happens inside
  `palisade-core`'s session thread. The `Controller` drains `ConnEvent`s and
  polls tray actions on a 50 ms `slint::Timer`.
- The session worker must never die from a failed openconnect run — failures
  become `ConnState::Error` events, not panics.
- Passwords are only in the OS keyring. Never add code that writes secrets to
  config files or logs (the log view shows raw child output — do not echo
  stdin into it), and never put a password in argv: it is visible in `ps` and
  `/proc/<pid>/cmdline`.
- On Unix the child runs on a PTY. Its echo must stay disabled (`spawn_openconnect`
  does this before the spawn, on the slave fd): otherwise the password we write
  is echoed back through the master and lands in the log. If you touch the PTY
  setup, keep that ordering.
- `is_auth_failure` pattern matching is heuristic; extend the patterns rather
  than parsing openconnect output rigidly (its wording changes between
  versions).

## Deployment

There is no installer automation yet. Release builds are plain
`cargo build --release`; Windows builds are unsigned (document SmartScreen in
the README when adding an installer).

Non-NixOS Debian/X11 deployment gotchas (gpclient PATH shadowing, forced
`--hip`, pkexec cwd, verified tunnelling results) are recorded in
[`docs/debian-x11-notes.md`](docs/debian-x11-notes.md).

Windows deployment (verified on Windows 11 / GPU Connect 3.7.1): the GUI
self-elevates via `ShellExecuteW(runas)` with `SW_HIDE` so gpclient gets the
high-integrity token it requires without showing a console. Both keyring
backends are enabled (`linux-native-sync-persistent` + `windows-native`), so
passwords live in Windows Credential Manager (`palisade` service). On Windows
child stdin is a pipe, not a PTY: the password must be written from
`pump_output` through the handle in `input_slot` — `spawn_openconnect` takes
and stores that handle, so taking it again from `child.stdin` writes nothing
and gpclient blocks forever on `read_line()`. Portal auth rejection
(`auth-failed` / `status=512`) is terminal: do not reconnect, show an error.
Portal certificates that are not in the system store need `--ignore-tls-errors`
(passed by the gpclient backend). On GP Connect 3.x the `gpclient connect`
command hands the tunnel to the `GPConnect` Windows service
(`gpservice.exe`): there is no `gpclient disconnect` subcommand and the tunnel
survives `gpclient.exe` exiting. `disconnect_cleanup`/`clear_stale_session`
therefore run `net stop GPConnect` + `net start GPConnect`
(`restart_gpconnect_service`), which makes the service run its own VPN-task
cancel path and restores routes/DNS — killing only the child leaves the
tunnel (and broken internet) behind. gpclient's "Connected to VPN" line
carries no address, so `tunnel_ip()` fills `TunnelInfo.ip` from `ipconfig
/all` (prefers adapters named Palo Alto/GlobalProtect/Wintun/PPP/VPN).
The tray is Slint's `SystemTrayIcon` (`ui/tray.slint`): native
`Shell_NotifyIcon` on Windows, StatusNotifierItem on Linux/*BSD, NSStatusItem
on macOS. Left click toggles the main window; the menu offers Show /
Connect-Disconnect / Quit. Without a tray `close_to_tray` degrades into
killing the app and tearing down the VPN. State is pushed from
`Controller::update_tray` on the 50 ms tick, deduplicated via `last_tray` so
the icon image is not re-decoded every frame.
The `.exe` icon comes from `assets/palisade-icon.ico` embedded via
`palisade-gui/build.rs` + `windres` (in MinGW's bin on PATH during builds).
Build with the MSVC target; Git Bash's `/usr/bin/link.exe` shadows the MSVC
linker, so exclude it from PATH during cargo builds. Verified with
`vpn.etsp.ru` (tunnel `GP Connect Tunnel`, routes `10.0.0.0/8`, `10.50.11.x`,
`172.16.24.x`).
