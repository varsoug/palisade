# Wayland close-to-tray daemon Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make `closeToTray` on KDE/Wayland keep the VPN and tray alive in a daemon while the GUI window is disposable, without changing the working X11 path.

**Architecture:** Add an unprivileged `rustyconnect-daemon` that owns `Session`, `AppConfig`, and the SNI tray, with a JSON-lines Unix-socket IPC. The GUI becomes a thin client on Wayland; on X11 it keeps the current direct `Session` + `Visible(false)` path. The root helper is owned by the daemon so closing the GUI never tears down the backend.

**Tech Stack:** Rust, `rustyconnect-core`, `eframe 0.31.1`, `winit 0.30.13`, `ksni 0.3.7`, `tokio`, `serde_json`, Unix domain sockets with `SO_PEERCRED`.

**Spec:** `docs/superpowers/specs/2026-11-09-wayland-tray-daemon-design.md`

## Global Constraints

- No passwords in IPC, logs, config files, or argv; passwords stay in the OS keyring.
- `closeToTray = true` on Wayland: closing GUI keeps VPN/tray alive; `false`: exit disconnects.
- X11 close-to-tray path via `ViewportCommand::Visible(false)` (commit `9ead20a`) must remain unchanged.
- Root helper must be started by the daemon with the daemon PID; helper dies only when daemon exits.
- Daemon is the sole owner/authority of `AppConfig`; all GUI mutations go through IPC.
- IPC socket is `$XDG_RUNTIME_DIR/rustyconnect-daemon.sock`, mode `0600`, peer UID checked.
- ksni activation token with short retry under KDE; spawn a new GUI with `XDG_ACTIVATION_TOKEN`.
- If no SNI host exists, `closeToTray` is unavailable and Close exits/disconnects.
- Keep `nix flake check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` green.
- On NixOS with rustup absent, use `nix develop -c` with `unset NIX_LDFLAGS` for cargo commands in paths with spaces.

## Review Focus

- No SNI host: `closeToTray` must not hide the window into nothing. Task 3 test: `mode selection` unit test on helper `should_use_daemon()` with `WAYLAND_DISPLAY` set/unset and tray availability flag false → returns false.
- Password absent from keyring in daemon mode: must not send password over IPC or start connect. Task 2 test: `connect_requires_keyring_password` in daemon IPC handler returns error when keyring lookup fails.
- Stale portal index after GUI edits: config authority must prevent out-of-range connect. Task 2 test: `connect_rejects_unknown_portal_index`.
- Pending OTP prompt when GUI closes: daemon retains and replays it; new GUI can answer. Task 2 test: `pending_prompt_survives_gui_disconnect` in daemon state tests.
- Root helper tied to GUI PID would kill VPN on Wayland close. Task 3 test: code review assertion + unit test that `start_helper` receives daemon PID in daemon branch; no direct automated process test.

---

### Task 1: IPC protocol and daemon skeleton

**Files:**
- Create: `rustyconnect-daemon/Cargo.toml`
- Create: `rustyconnect-daemon/src/main.rs`
- Create: `rustyconnect-daemon/src/ipc.rs`
- Modify: `Cargo.toml` (workspace members)
- Test: `rustyconnect-daemon/src/ipc.rs` (`#[cfg(test)]`)

**Interfaces:**
- Consumes: `rustyconnect_core::{AppConfig, ConnEvent, ConnState, PortalConfig, Session, AuthMode, Backend, get_password, store_password}`.
- Produces:
  - `enum DaemonRequest` — `Connect { portal_index: usize }`, `Disconnect`, `Respond(String)`, `ConfigGet`, `ConfigSave(AppConfig)`, `GetState`.
  - `enum DaemonResponse` — `State(ConnState)`, `Event(ConnEvent)`, `Config(AppConfig)`, `Error(String)`, `Ok`.
  - `fn decode_request(line: &str) -> Result<DaemonRequest, serde_json::Error>`
  - `fn encode_response(resp: &DaemonResponse) -> Result<String, serde_json::Error>`
  - `fn socket_path() -> Option<std::path::PathBuf>` — `$XDG_RUNTIME_DIR/rustyconnect-daemon.sock`.

- [ ] **Step 1: Write failing tests for JSON IPC**

In `rustyconnect-daemon/src/ipc.rs`, add tests asserting: `decode_request` round-trips each `DaemonRequest` variant; `encode_response` emits exactly `"{\"Ok\":null}"` style JSON for `Ok`; a request containing a `password` field is rejected as unknown field (`deny_unknown_fields`).

- [ ] **Step 2: Run tests to verify fail**

Run: `nix develop --no-write-lock-file -c sh -c 'unset NIX_LDFLAGS; cargo test -p rustyconnect-daemon ipc'`
Expected: FAIL — crate/module does not exist yet.

- [ ] **Step 3: Create daemon crate and implement IPC types**

Create Cargo.toml with deps matching `rustyconnect-core`, `tokio` (sync, net, macros, rt), `serde`, `serde_json`, `nix` (socket peer credentials), `tracing`. Implement `DaemonRequest`/`DaemonResponse` with `#[serde(deny_unknown_fields)]`, encode/decode helpers, and `socket_path()`.

- [ ] **Step 4: Run tests to verify pass**

Run: `nix develop --no-write-lock-file -c sh -c 'unset NIX_LDFLAGS; cargo test -p rustyconnect-daemon ipc'`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock rustyconnect-daemon
git commit -m "feat(daemon): add IPC protocol skeleton"
```

---

### Task 2: Daemon state owner (Session, config, prompts)

**Files:**
- Modify: `rustyconnect-daemon/src/ipc.rs`
- Create: `rustyconnect-daemon/src/state.rs`
- Test: `rustyconnect-daemon/src/state.rs`

**Interfaces:**
- Consumes: `DaemonRequest`/`DaemonResponse` from Task 1; `rustyconnect_core::*` as listed there.
- Produces:
  - `struct DaemonState { config: AppConfig, session: Session, events: UnboundedReceiver<ConnEvent>, pending_prompt: Option<PendingPrompt> }`
  - `enum PendingPrompt { Password { portal_index: usize, remember: bool }, Otp { message: String } }`
  - `impl DaemonState { fn new(config: AppConfig) -> io::Result<Self>; fn handle(&mut self, req: DaemonRequest) -> DaemonResponse; fn drain_events(&mut self) -> Vec<DaemonResponse>; }`
  - `fn start_helper_with_daemon_pid()` — calls `rustyconnect-gui::privilege` logic moved/duplicated into daemon with `std::process::id()`.

- [ ] **Step 1: Write failing state tests**

Add tests: `connect_rejects_unknown_portal_index` (index 99 → `Error`), `connect_requires_keyring_password` (no keyring entry → `Error`, no IPC password field exists), `pending_prompt_survives_gui_disconnect` (set `pending_prompt`, drop/recreate GUI-like receiver, prompt still present), `config_save_updates_portal_index` (save config with one portal after two → old index becomes invalid).

- [ ] **Step 2: Run to verify fail**

Run: `nix develop --no-write-lock-file -c sh -c 'unset NIX_LDFLAGS; cargo test -p rustyconnect-daemon state'`
Expected: FAIL.

- [ ] **Step 3: Implement DaemonState**

`new`: start helper with daemon PID; spawn `Session`; load config. `handle`: implement all `DaemonRequest` variants; `Connect` checks index, reads keyring password (error if absent for password auth), calls `session.connect`; `ConfigSave` writes via `AppConfig::save()` and replaces in-memory copy. `drain_events`: `try_recv` and map `ConnEvent` to `DaemonResponse::Event`, including `Challenge` → set `pending_prompt`.

- [ ] **Step 4: Run to verify pass**

Run: `nix develop --no-write-lock-file -c sh -c 'unset NIX_LDFLAGS; cargo test -p rustyconnect-daemon state'`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add rustyconnect-daemon/src/state.rs rustyconnect-daemon/src/ipc.rs
git commit -m "feat(daemon): own session, config, and prompt state"
```

---

### Task 3: Daemon listener + Wayland GUI client mode

**Files:**
- Modify: `rustyconnect-daemon/src/main.rs`
- Modify: `rustyconnect-gui/src/app.rs`
- Modify: `rustyconnect-gui/src/main.rs`
- Modify: `rustyconnect-gui/src/tray.rs`
- Test: `rustyconnect-gui/src/app.rs` (unit test for mode helper)

**Interfaces:**
- Consumes: `DaemonState` from Task 2; existing `GpConnect` UI.
- Produces:
  - `pub enum RunMode { Direct, DaemonClient }`
  - `pub fn choose_mode(close_to_tray: bool, has_sni_host: bool, wayland: bool) -> RunMode`
  - Daemon listener: binds socket, sets mode `0600`, accepts connections, checks `SO_PEERCRED` UID equals daemon UID, reads JSON lines, calls `DaemonState::handle`, writes JSON-line responses.
  - Tray activation: `ksni::current_xdg_activation_token()` with retry; spawn `rustyconnect` GUI with `XDG_ACTIVATION_TOKEN`.

- [ ] **Step 1: Write failing mode tests**

In `rustyconnect-gui/src/app.rs`, add tests: `choose_mode_direct_without_flag`, `choose_mode_direct_without_sni`, `choose_mode_daemon_on_wayland_with_tray`, `choose_mode_direct_on_x11_with_tray`.

- [ ] **Step 2: Run to verify fail**

Run: `nix develop --no-write-lock-file -c sh -c 'unset NIX_LDFLAGS; cargo test -p rustyconnect-gui choose_mode'`
Expected: FAIL.

- [ ] **Step 3: Implement mode helper and daemon listener**

`choose_mode`: `DaemonClient` only when `close_to_tray && has_sni_host && wayland`; else `Direct`. Implement daemon main listener per Interfaces. Move `privilege::start_helper()` call into daemon main; GUI calls it only in `Direct` mode.

- [ ] **Step 4: Implement GUI daemon client**

In `rustyconnect-gui`, add a `DaemonClient` that connects to the socket, serializes user actions into `DaemonRequest`, and feeds `DaemonResponse` back into the existing `GpConnect` state machine (reuse `drain_events` shape). On Wayland Close with `RunMode::DaemonClient`, call `std::process::exit(0)` without calling `Session::disconnect` (daemon owns session). On `Direct` X11, keep current `Visible(false)` path.

- [ ] **Step 5: Verify**

Run: `nix develop --no-write-lock-file -c sh -c 'unset NIX_LDFLAGS; cargo clippy --all-targets -- -D warnings && cargo test'`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add rustyconnect-daemon/src/main.rs rustyconnect-gui/src
git commit -m "feat(gui): add daemon client mode and Wayland close handling"
```

---

### Task 4: Packaging, docs, and end-to-end verification

**Files:**
- Modify: `nix/package.nix`, `nix/dev-shell.nix`
- Modify: `README.md`
- Test: manual X11 and Wayland runs

**Interfaces:**
- Consumes: binaries from Tasks 1–3.
- Produces: `rustyconnect-daemon` binary installed with package; dev shell has it on PATH; README documents daemon mode and caveat.

- [ ] **Step 1: Install daemon in Nix package/dev shell**

In `nix/package.nix`, add `cargoBuildFlags`/postInstall as needed so both `rustyconnect` and `rustyconnect-daemon` land in `$out/bin`. In `nix/dev-shell.nix`, ensure the workspace build includes the new crate (no extra package needed for cargo).

- [ ] **Step 2: Document behavior**

In README, add a section: close-to-tray on Wayland runs `rustyconnect-daemon`; X11 direct mode unchanged; no-tray fallback; how to quit from tray.

- [ ] **Step 3: Run full verification**

Run: `nix flake check --no-write-lock-file`
Expected: PASS.

Run: `nix develop --no-write-lock-file -c sh -c 'unset NIX_LDFLAGS; cargo clippy --all-targets -- -D warnings && cargo test'`
Expected: PASS.

Manual: launch on X11/XFCE with `closeToTray=true`, close window, confirm icon remains and VPN connected, reopen from tray. Launch on KDE Wayland, close, confirm window gone, tray alive, VPN connected, reopen via tray.

- [ ] **Step 4: Commit**

```bash
git add nix README.md
git commit -m "docs+packaging: ship rustyconnect-daemon and document tray modes"
```

## Final Verification

- `nix flake check` and `cargo clippy/test` green.
- No password or secret appears in IPC, logs, or config.
- X11 close-to-tray regression verified.
- KDE Wayland close/reopen/VPN-continues verified manually.
- Root helper ownership test confirms daemon PID usage.
