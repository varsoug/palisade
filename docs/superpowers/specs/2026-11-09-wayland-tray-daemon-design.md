# Wayland close-to-tray daemon design

## Intent

Make `closeToTray` behave the same on KDE/Wayland as it already does on X11:
closing the window hides it from view, keeps the VPN connected, and leaves a
working tray icon. Without the flag, closing the window still exits the app
and tears down the VPN.

## Goals

- On Wayland + `closeToTray = true`: close destroys the eframe window, but a
  long-lived unprivileged daemon keeps `Session`, the tray icon, and the VPN
  alive.
- Tray click reopens the GUI with a fresh window and an XDG activation token.
- On X11: keep the existing, user-verified `Visible(false)` hide path.
- Without `closeToTray`: current exit-and-disconnect behavior unchanged.

## Non-goals

- No privileged helper changes; root backend privileges stay as they are.
- No changes to NixOS module options from the previous feature.
- No support for desktops without a StatusNotifier host beyond a clear fallback.

## Anti-goals

- Keeping a hidden Wayland eframe window alive: hidden surfaces stop receiving
  frame callbacks and eframe 0.31 cannot reliably show them again.
- Hiding the window when no tray icon exists — the user would lose the app.
- Storing passwords or backend secrets in IPC messages, daemon files, or logs.

## Constraints

- `eframe 0.31.1`, `winit 0.30.13`, `ksni 0.3.7`; winit marks
  `set_visible`/focus/unminimize unsupported on Wayland.
- `ksni::current_xdg_activation_token()` is delivered on tray activation and
  may arrive slightly later under KDE; the daemon must retry briefly.
- Existing `single_instance::claim()` kills an older GUI by PID; the daemon
  must not be killed by the new GUI's singleton logic.
- The current X11 close-to-tray path uses `ViewportCommand::Visible(false)`
  (commit `9ead20a`) and is confirmed working on XFCE.
- All IPC is local, user-private (`0600` socket under `$XDG_RUNTIME_DIR`).

## Approaches

1. **X11 reuse + Wayland daemon (chosen).** Keep the working X11 hide path;
   on Wayland, move `Session`/tray into an unprivileged daemon and make the GUI
   disposable. Smallest change to the verified behavior, matches how modern
   Linux apps handle SNI, but adds IPC and process lifecycle work.
2. **One daemon for X11 and Wayland.** Simpler mental model, but replaces a
   working X11 path and changes behavior for all users.
3. **Patched winit / foreign-toplevel/activation of existing window.** Keeps one
   process, but compositor-specific and unsupported by KWin/Mutter; fragile.

## Decisions

- Add a new workspace binary `rustyconnect-daemon` (`rustyconnect-daemon/` crate) in
  Rust, sharing `rustyconnect-core` for `AppConfig`, `Session`, `ConnEvent`, and
  keyring helpers. No new heavy dependencies; IPC with serde_json over a
  Unix socket using existing deps or `tokio` already in the tree.
- Daemon owns: `Session`, `AppConfig`, `TrayHandle`, current `ConnState`/logs,
  and the IPC listener. It starts on demand and stays alive while
  `closeToTray` is enabled.
- GUI becomes a thin client: sends `connect`, `disconnect`, `respond`, and
  state requests; receives the same `ConnEvent`s and renders windows.
  Password/OTP prompts remain in the GUI; answers travel back over IPC.
- Add a `runtime_mode` helper: on Wayland (`WAYLAND_DISPLAY` set) and
  `closeToTray=true`, Close requests a "hide" from the daemon; daemon destroys
  the GUI process's window but keeps its own state. On X11, existing
  `Visible(false)` path remains.
- On tray activation under Wayland, daemon reads
  `ksni::current_xdg_activation_token()` (with a short KDE retry), sets
  `XDG_ACTIVATION_TOKEN` for a newly spawned `rustyconnect` GUI process, and does
  not let `single_instance::claim()` kill the daemon — daemon and GUI use
  separate instance identities or the daemon holds a distinct lock.
- Tray `Quit` tells daemon to disconnect, stop, and exit. Without a tray host,
  `closeToTray` is treated as unavailable: Close exits/disconnects normally.
- The daemon socket is `$XDG_RUNTIME_DIR/rustyconnect-daemon.sock`, `0600`, peer
  UID checked with `SO_PEERCRED` (reusing the pattern from
  `rustyconnect-helper/src/main.rs`).
- IPC messages carry no passwords: `connect` references a portal index, and
  the daemon reads the password from the OS keyring itself. OTP challenge text
  may be shown; only the user-entered code is sent back.
- Password prompt in daemon mode: the GUI stores an entered password in the
  keyring before sending `connect` (behaves like "Remember" already checked);
  if the user declines to remember, daemon mode reports a clear error and
  refuses that connect. No password is ever serialized over IPC.
- Privileged helper ownership moves to the daemon: it starts `pkexec` helper
  with the daemon PID, so closing the GUI does not kill the root backend. The
  helper exits only when the daemon exits.
- `AppConfig` authority is the daemon: portal edits, settings, removal, and
  `last_portal` all go through IPC (`config_get`/`config_save`). The GUI works
  on a copy and sends changes back, so portal indices cannot drift.
- Prompt state lives in the daemon. If the GUI closes or crashes while a
  password/OTP prompt is pending, a newly spawned GUI replays that prompt and
  can answer it; the attempt is never left stuck.

## What is left to the builder

- Split `rustyconnect-gui` state into a GUI-side client and daemon-side owner.
- Define and implement the JSON IPC protocol and socket lifecycle.
- Add the daemon crate to the workspace, packaging/dev shell entries, and
  autostart logic as needed.
- Add tests for IPC serialization, UID check, and mode selection.
- Manually verify X11 hide/restore (regression) and KDE Wayland
  close/reopen/VPN-continues.
