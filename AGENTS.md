# AGENTS.md

Guidance for AI coding agents working in this repository.

## Project overview

Palisade is an **open-source, cross-platform GUI client for Palo Alto
GlobalProtect VPN** — a free alternative to the official GlobalProtect client.
Written in Rust with a native egui (eframe, glow backend) UI: no webview, no
Qt/GTK, single small binary. Windows is the primary target, Linux/macOS
best-effort.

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
    - `Backend::Gpclient` — `gpclient [--ignore-tls-errors] connect <portal> --os=Windows --user U [--hip]`
      (both flags are opt-in via `Settings.gpclient_ignore_tls_errors` /
      `Settings.gpclient_hip`)
      (note: gpclient wants `Windows`, openconnect wants `win`). A gpclient
      portal looks up `Settings.gpclient_bin` (default `gpclient` on `PATH`);
      it must never be launched through the `openconnect_bin` wrapper.
      gpclient does the portal login over HTTP and submits HIP itself. It
      requires a TTY for its prompts (`inquire` bails with "The input device is
      not a TTY"), which is why the PTY above is mandatory for this backend;
      `--passwd-on-stdin` does not work.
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
- `palisade-gui/` — egui binary (`palisade`): portal list editor, password
  prompt window, connect/disconnect, rolling log view, settings.
  `src/app.rs` holds all UI code. It is being replaced by a Slint UI; the
  plan, mockups and required deviations are in README → "Roadmap: Slint UI".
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

- Update the docs (README, AGENTS.md) in the same PR as the change they
  describe.

- Keep the GUI dependency-light: no webview, no heavy widget frameworks. egui
  is used with `default-features = false` and only `glow` + `x11`/`wayland`.
- Nothing async in the GUI crate; all async work happens inside
  `palisade-core`'s session thread. UI communicates via `mpsc` channels and
  `try_recv` each frame.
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
(enable "Ignore TLS certificate errors" in Settings; off by default). `ksni` (StatusNotifier) does not exist on
Windows, so `tray_win.rs` implements the tray with `Shell_NotifyIconW`; without
it `close_to_tray` degrades into killing the app and tearing down the VPN.
The `.exe` icon comes from `assets/palisade-icon.ico` embedded via
`palisade-gui/build.rs` + `windres` (in MinGW's bin on PATH during builds).
Build with the MSVC target; Git Bash's `/usr/bin/link.exe` shadows the MSVC
linker, so exclude it from PATH during cargo builds. Verified with
`vpn.etsp.ru` (tunnel `GP Connect Tunnel`, routes `10.0.0.0/8`, `10.50.11.x`,
`172.16.24.x`).
