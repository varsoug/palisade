# Workflow

How we build, test, run and release RustyConnect. Machine-specific notes
for this dev box are at the bottom.

## Everyday loop

```sh
cargo build                 # debug build → target/debug/rustyconnect.exe
cargo clippy --all-targets -- -D warnings
cargo fmt
cargo test                  # unit tests in both crates
```

Keep clippy and fmt clean — CI/pre-commit expectations. There are no
integration tests; real VPN behaviour is verified manually (see checklist).

## Running the debug build on Windows

```sh
RUSTYCONNECT_NO_ELEVATE=1 ./target/debug/rustyconnect.exe
```

- `RUSTYCONNECT_NO_ELEVATE=1` skips the `ShellExecuteW(runas)` self-elevation
  relaunch — required for debugging, but **VPN connect will not work
  unelevated** (gpclient needs the high-integrity token). UI/tray/config
  features all work fine.
- Env vars do NOT propagate through the `runas` relaunch — elevated runs
  start with a clean environment.
- The exe is `target/debug/rustyconnect.exe` (host triple). Do not confuse
  it with `target/<triple>/debug/` — that only appears with an explicit
  `--target` flag and is easy to leave stale.

## Debugging

- `tracing` logs go to **stderr** at `info` level by default
  (`RUST_LOG` overrides via `EnvFilter`). Redirect to a file when needed:
  `./rustyconnect.exe > target/debug.log 2>&1`.
- **Do not strip `tracing::info!`/`warn!` instrumentation** — it stays until
  the final release (user request, see AGENTS.md).
- Session output is also shown live in the app's Log tab and written to
  per-session files under the log dir (Settings → Log directory).

## Safety rule: the corporate portal blocks AI agents/dev tools

This dev box is a normal machine — but the corporate GlobalProtect portal
**blocks connectivity to AI coding agents and AI-assisted dev environments**
(Devin, and similar services). Any test that actually connects through the
portal (or otherwise drops/alters the live tunnel, e.g. GPConnect service
restarts, route changes, `taskkill` of VPN processes) can cut the agent off
mid-task — for ANY AI agent or AI dev tool working on this repo, not just
one vendor.

- **Never run a real connect to the portal unattended.** If a task genuinely
  requires it, first arm a failsafe that tears the tunnel down after a
  bounded time, e.g.:

  ```sh
  # restore connectivity N seconds from now, whatever happens
  (sleep 120 && net stop GPConnect && net start GPConnect) &
  ```

  or a scheduled `schtasks`/`timeout`-guarded `gpclient disconnect` /
  `openconnect` cleanup. Pick the timeout to fit the task.
- Prefer tests that do NOT touch the live tunnel at all: unit tests,
  `--help` runs, dry-run command building, config/keyring paths, UI with
  `RUSTYCONNECT_NO_ELEVATE=1`.
- If connectivity is lost anyway: the failsafe (or the user) restores it —
  do not keep retrying connects.

## Testing checklist (manual, before release)

Real connectivity is only verified by hand — keep this list current, and run
each item under the watchdog rule above:

- [ ] Connect/disconnect to `vpn.etsp.ru` (gpclient backend) — tunnel IP
      appears, `ipconfig /all` shows the GP adapter.
- [ ] Tray: left-click toggle, middle-click connect/disconnect, right-click
      menu (Show/Connect/Quit), icon follows system theme, Quit removes the
      icon and stops the tunnel.
- [ ] Close-to-tray on: window X hides to tray, session keeps running,
      Quit from tray exits cleanly (no ghost icon).
- [ ] Sleep/resume while connected → automatic reconnect (Windows).
- [ ] Kill the exe (`taskkill /F`) → restart → stale-session cleanup runs,
      no broken routes/DNS.
- [ ] Password dialog: remember in keyring vs config file; per-portal
      storage switch moves the secret correctly.
- [ ] Portal editor: add/edit/delete, SAML vs password, openconnect vs
      gpclient backend.
- [ ] Settings: every control live-saves to `config.json`.

## Releasing

1. `cargo build --release` (Windows: MSVC target; see toolchain notes).
2. Tag `vX.Y.Z`, write `CHANGELOG.md` entry.
3. Windows builds are unsigned — SmartScreen warning is expected; document
   it (README already does). No installer automation yet.
4. `nix flake check` must pass for the NixOS module + package.
5. `rustyconnect-helper` is a separate workspace:
   `cargo build --release --manifest-path rustyconnect-helper/Cargo.toml`.

## This dev box (Windows 11)

- MSVC toolchain isn't on the default PATH in Git Bash. Prefix cargo
  commands with:

  ```sh
  export PATH="/c/Program Files/Microsoft Visual Studio/2022/Community/VC/Tools/MSVC/14.44.35207/bin/Hostx64/x64:/c/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64:$PATH"
  ```

  (`/usr/bin/link.exe` from Git Bash shadows the MSVC linker — the MSVC bin
  dir must come first.)
- `rustup` does not run here (NixOS host quirks) — use the system cargo.
- Config lives at `%APPDATA%\RustyConnect\rustyconnect\config\config.json`
  (override with `RUSTYCONNECT_CONFIG`).
- `taskkill //F` leaves **ghost tray icons** (no `NIM_DELETE` runs) — they
  linger until hovered or explorer restarts. For clean quits use tray →
  Quit, not the task manager.
- Tray icon PNG→ICO pipeline: `rsvg-convert` (MSYS2) renders the SVGs in
  `assets/tray-src/` to PNG; PIL (`python -c "from PIL import Image"`)
  packs them into multi-size `.ico`. Sources and attribution in README.
