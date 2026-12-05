# AGENTS.md

Guidance for AI coding agents working in this repository.

## Project overview

RustyConnect is an **open-source, cross-platform GUI client for Palo Alto
GlobalProtect VPN** — a free alternative to the official GlobalProtect client.
Written in Rust with a native CPUI UI (`cpui` crate, CPU-rendered,
immediate-mode): no webview, no Qt/GTK, small binary. Windows is the primary
target, Linux/macOS best-effort.

The GlobalProtect protocol itself is **not reimplemented** — it is delegated to
an external program, chosen per portal (`PortalConfig.backend`):

- `openconnect --protocol=gp` (default), or
- `gpclient` (yuezk's GlobalProtect-openconnect), which does the portal login
  over HTTP itself and runs the tunnel through the openconnect library.

Either way RustyConnect manages the child process (spawn, password/OTP on the PTY,
output parsing, kill-on-drop, reconnect-on-drop), the connection state machine,
config, and the OS keyring.

## Repository layout

- `Cargo.toml` — workspace (members: `rustyconnect-core`, `rustyconnect-gui`).
- `rustyconnect-core/` — library:
  - `src/session.rs` — `Session` spawns a background thread with its own
    current-thread tokio runtime (the GUI is synchronous). Builds the command
    line for the portal's `Backend` and spawns it with `kill_on_drop(true)`:
    - `Backend::Openconnect` — `openconnect --protocol=gp --os=win --user U`
      with optional `--csd-wrapper` (HIP, driven by `PortalConfig.hip_report`),
      `--external-browser=xdg-open|open|cmd` (SAML) and the connect target
      last — `PortalConfig.gateway` when set (direct gateway), else the
      portal host; password goes over stdin/PTY.
    - `Backend::Gpclient` — `gpclient [--ignore-tls-errors] connect <target>
      --os=Windows --user U` (+ `--browser` for SAML) [--hip] [--as-gateway]
      (TLS flag is opt-in via `Settings.gpclient_ignore_tls_errors`; `--hip`
      comes from `PortalConfig.hip_report`, `Auto` deferring to
      `Settings.gpclient_hip`; `--as-gateway` when `PortalConfig.gateway` is
      set; note: gpclient wants `Windows`, openconnect wants `win`). A
      gpclient portal looks up `Settings.gpclient_bin` (default `gpclient`
      on `PATH`); it must never be launched through the `openconnect_bin`
      wrapper. gpclient does the portal login over HTTP and submits HIP
      itself (its `--hip` is a bare flag — no custom script support). On
      Unix it requires a TTY for its prompts (`inquire` bails with "The
      input device is not a TTY"). On Windows child stdin is a pipe and the
      password is written from `pump_output` through the `input_slot` handle
      (see Deployment).
    On Unix the child runs on a PTY so follow-up prompts can be answered; echo
    is disabled before spawn and the password/OTP are only ever written to the
    PTY, never passed as argv. The pump task parses "Connected as …"/auth-failure
    lines into `ConnState`, emits `ConnEvent::Challenge` for OTP prompts, and
    restarts the child on unexpected exit when `settings.reconnect_on_drop` is
    set.
  - `src/config.rs` — `AppConfig` (portals, last used, settings) as JSON in the
    platform config dir. Contains no secrets by default; `PortalConfig.password`
    is populated only when the user opts into `PortalConfig::password_storage =
    ConfigFile` (plaintext — the portal editor shows a warning). `load()` also
    migrates pre-rename Palisade configs (adopt/merge portals, keep new
    settings) — see ROADMAP.md.
  - `src/lib.rs` — keyring helpers (`keyring` crate, service `rustyconnect`,
    account `portal|username`, read-fallback to the legacy `palisade`
    service). Also `src/netinfo.rs` — post-connect probes (tunnel IP,
    routes, DNS) behind `NetInfo`, data layer for a future
    connection-details UI.
- `rustyconnect-gui/` — CPUI binary (`rustyconnect`): portal list editor, password
  prompt, connect/disconnect, rolling log view, settings, system tray.
  `src/main.rs` holds `RustyConnect`, the `cpui::App` implementation — all UI
  state lives in it and `ui()` re-renders every frame (immediate mode).
  `src/bridge.rs` is the pure state→UI mapping (unit-tested). Session events
  arrive on a `tokio::mpsc` channel drained by a pump thread into a shared
  `VecDeque`; the thread calls the UI's `cpui::Waker` (stored on the first
  frame) so events schedule repaints — there is no frame timer anymore.
  `src/tray.rs` + `src/tray_win.rs` implement the Windows tray with
  `Shell_NotifyIconW` on its own thread; menu/click actions go into a shared
  queue the UI drains each frame, and clicks wake the UI through the same
  `WakeSlot`. The tray window also receives `WM_POWERBROADCAST` (resume →
  `TrayAction::SystemResume`) and theme-change broadcasts (system dark/light
  picks the icon glyph — independent of the app theme). `activate_running()`
  lets a second instance show the first one's window. Non-Windows
  `tray::start` returns `None` (no tray yet).
  Settings controls write straight into `config.settings` and save on every
  change (no draft/Save step); `settings.log_dir` overrides the default
  `logs/` next to the executable for per-session log files, pruned to
  `settings.log_keep`.
  `src/autostart.rs` is XDG-only (Linux); `src/single_instance.rs` guards
  against a second instance.
- `flake.nix`, `module.nix`, `shell.nix`, `nix/` — NixOS-first packaging:
  `nix/package.nix` (buildRustPackage + wrapProgram: openconnect on PATH,
  GL/Wayland/X11 runtime libs), `module.nix` (NixOS module:
  `services.rustyconnect.*` options; writes /etc/rustyconnect/config.json, sudo
  wrapper + NOPASSWD sudoers for openconnect, `tun` module, keyring),
  `nix/dev-shell.nix` (verified dev environment), `shell.nix` (nix-shell alias).
  Flakes only see git-tracked files — `git add` new Nix files before building.
- `rustyconnect-helper/` — a separate Linux-only workspace (not a member of the
  root workspace, so Windows builds are unaffected). It contains the
  privileged helper and its thin client. The GUI starts the root helper once
  through `pkexec`; the client passes stdio fds over a user-private Unix
  socket. All subsequent connect/disconnect/reconnect commands reuse that
  process, so there is only one authentication dialog. The helper reads
  trusted backend paths from `/usr/local/etc/rustyconnect-helper.json`.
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
`cargo build --release --manifest-path rustyconnect-helper/Cargo.toml`.

Tests: `cargo test` (unit tests in the crates; no integration tests yet —
real VPN connectivity is verified manually against a portal). On this host,
the rustup binary does NOT run (NixOS); use the dev shell.

## Conventions and cautions

- Update the docs (README, AGENTS.md, ROADMAP.md) in the same PR as the
  change they describe.
- Keep the GUI dependency-light: no webview, no heavy widget frameworks. The
  UI is CPUI (`cpui = "0.1.3"`, CPU-rendered, immediate-mode `App::ui`).
  **No web UI ever** — Tauri/Electron/WebKit frontends are permanently
  rejected; do not reconsider them.
- Mined features/ideas from other GlobalProtect clients (with licensing and
  study-first rules) live in [`docs/research-notes.md`](docs/research-notes.md).
  Approved so far: reconnect-on-wake; theme-aware tray icons (icon set must
  be user-approved first). Everything else there is post-release.
- Priorities and release plan: [`ROADMAP.md`](ROADMAP.md). Dev workflow,
  manual test checklist and this machine's quirks:
  [`docs/workflow.md`](docs/workflow.md).
- CPUI has **no public window hide/show API**. Close-to-tray on Windows is
  done by vetoing `App::close_requested` and calling
  `bridge::set_main_window_visible(false)`, which finds our HWND via
  `EnumWindows` (PID + exact title "RustyConnect") and `ShowWindow(SW_HIDE)`;
  tray Show/Toggle calls the same helper with `SW_SHOW`+`SetForegroundWindow`.
  Do not try to hide the window any other way. A Win32-hidden window gets no
  `WM_PAINT`, so winit never emits `RedrawRequested` and the UI stops
  producing frames entirely — tray actions would queue forever (Quit would
  never run). `tray_win::push_action` therefore calls `ensure_window_visible`
  first: it unhides the main window via `ShowWindow` if needed so frames
  resume and the queued action is processed.
- Nothing async in the GUI crate; all async work happens inside
  `rustyconnect-core`'s session thread. Events reach the UI through
  `spawn_event_pump` → shared `VecDeque` + `Waker`; dialogs are CPUI
  `ui.dialog(...)` modals driven by state flags (`password_portal`,
  `challenge`, `editor_open`) — `children` returning `None` means the user
  dismissed it via scrim/Escape, so resync the flag.
- The session worker must never die from a failed openconnect run — failures
  become `ConnState::Error` events, not panics.
- Passwords live in the OS keyring unless the portal's
  `PortalConfig::password_storage` is `ConfigFile` (per-portal, set in the
  portal editor via a confirmation dialog; then they sit plaintext in
  `config.json` — do not add other secret-on-disk paths). Never write secrets
  to logs (the log view
  shows raw child output — do not echo stdin into it), and never put a
  password in argv: it is visible in `ps` and `/proc/<pid>/cmdline`.
- On Unix the child runs on a PTY. Its echo must stay disabled (`spawn_openconnect`
  does this before the spawn, on the slave fd): otherwise the password we write
  is echoed back through the master and lands in the log. If you touch the PTY
  setup, keep that ordering.
- `is_auth_failure` pattern matching is heuristic; extend the patterns rather
  than parsing openconnect output rigidly (its wording changes between
  versions).
- Keep all `tracing` debug/instrumentation logging in place until the final
  release — the user asked for it to stay while the app is still being
  tested. Do not strip `tracing::info!`/`warn!` lines as "cleanup".
- **The corporate portal blocks AI agents/dev tools on this machine** (Devin
  and similar services) — a real connect test can cut the agent's own
  connection. Any test that can drop or alter the tunnel MUST run under a
  timed failsafe that restores connectivity (see "Safety rule" in
  `docs/workflow.md`). Prefer tests that never touch the live tunnel.

## Deployment

There is no installer automation yet. Release builds are plain
`cargo build --release`; Windows builds are unsigned (document SmartScreen in
the README when adding an installer).

Non-NixOS Debian/X11 deployment gotchas (gpclient PATH shadowing, forced
`--hip`, pkexec cwd, verified tunnelling results) are recorded in
[`docs/debian-x11-notes.md`](docs/debian-x11-notes.md).

Windows deployment (verified on Windows 11 / GPU Connect 3.7.1): the GUI
self-elevates via `ShellExecuteW(runas)` with `SW_HIDE` so gpclient gets the
high-integrity token it requires without showing a console; set
`RUSTYCONNECT_NO_ELEVATE=1` to skip the relaunch when debugging unelevated
(note: env vars do not propagate through the `runas` relaunch). Both keyring
backends are enabled (`linux-native-sync-persistent` + `windows-native`), so
passwords live in Windows Credential Manager (`rustyconnect` service). On Windows
child stdin is a pipe, not a PTY: the password must be written from
`pump_output` through the handle in `input_slot` — `spawn_openconnect` takes
and stores that handle, so taking it again from `child.stdin` writes nothing
and gpclient blocks forever on `read_line()`. Portal auth rejection
(`auth-failed` / `status=512`) is terminal: do not reconnect, show an error.
Portal certificates that are not in the system store need `--ignore-tls-errors`
(opt-in via `Settings.gpclient_ignore_tls_errors`, off by default). On GP Connect 3.x the `gpclient connect`
command hands the tunnel to the `GPConnect` Windows service
(`gpservice.exe`): there is no `gpclient disconnect` subcommand and the tunnel
survives `gpclient.exe` exiting. `disconnect_cleanup`/`clear_stale_session`
therefore run `net stop GPConnect` + `net start GPConnect`
(`restart_gpconnect_service`), which makes the service run its own VPN-task
cancel path and restores routes/DNS — killing only the child leaves the
tunnel (and broken internet) behind. `clear_stale_session` first checks
`stale_session_present()` (VPN-ish adapter with an IPv4 from `ipconfig
/all`, or a stray `gpclient.exe`/`openconnect.exe` from `tasklist`) and
skips the restart entirely when nothing is stale; otherwise it
`taskkill /F`s orphaned backends first. gpclient's "Connected to VPN" line
carries no address, so `tunnel_ip()` fills `TunnelInfo.ip` from `ipconfig
/all` (prefers adapters named Palo Alto/GlobalProtect/Wintun/PPP/VPN —
note ipconfig puts a blank line after each adapter header; `parse_tunnel_ip`
handles that).
The tray is hand-rolled Win32 (`tray_win.rs`): a hidden message window
receives `WM_TRAYICON` callbacks and owns the `NOTIFYICONDATA`; the icon is
a Solar Bold glyph set embedded via `icons.rc` (`IDI_TRAY_{IDLE,CONNECTED}_{LIGHT,DARK}`,
sources in `assets/tray-src/`). Left click toggles the
window (ShowWindow/SetForegroundWindow on the HWND found by `main_hwnd()`),
middle click toggles the tunnel, right click opens a native popup menu
(Show / Connect-Disconnect / Quit). Actions are pushed into a shared queue
drained by `RustyConnect::pump` each frame and wake the UI via `WakeSlot`. On
non-Windows platforms `tray::start` returns `None` and `close_to_tray`
degrades into killing the app and tearing down the VPN — a Linux tray
(ksni/StatusNotifierItem) is not yet ported to CPUI.
The `.exe` icon comes from `assets/rustyconnect-icon.ico` embedded via
`rustyconnect-gui/build.rs` + `windres` (in MinGW's bin on PATH during builds).
Build with the MSVC target; Git Bash's `/usr/bin/link.exe` shadows the MSVC
linker, so exclude it from PATH during cargo builds. Plain `cargo build`
outputs `target/debug/rustyconnect.exe` (host triple) — do NOT confuse it with
`target/x86_64-pc-windows-msvc/debug/`, which is only produced when passing
`--target` explicitly and is easy to leave stale. Verified with
`vpn.etsp.ru` (tunnel `GP Connect Tunnel`, routes `10.0.0.0/8`, `10.50.11.x`,
`172.16.24.x`).
