# Research notes — other GlobalProtect clients

Mined from related open-source projects (see git history for the original
survey). Licensing decides what we may copy vs. only learn from.

## Hard rules

- **No web UI, ever.** RustyConnect is a native CPUI desktop app. Webview
  frontends (Tauri, WebKit, Electron) are permanently off the table — do not
  reconsider them for any reason.
- Before taking code from a GPL project, study it first; GPL code cannot be
  copied into this project. Permissive-licensed projects (Apache-2.0/MIT)
  are the only safe source of reusable code.

## Reusable code (Apache-2.0 / MIT)

### kyaky/openprotect

- Windows NRPT registry implementation (split DNS).
- HIP XML generator; pins the gateway IP for HIP reports so they survive
  flaky DNS.
- SAML paste flow via an ephemeral localhost port; detects Tailscale to
  avoid breaking local routing.
- Wintun cleanup; headless SAML over raw HTTP (works over SSH/containers);
  headless Okta (password, TOTP, push, SMS — no browser); multi-instance
  connects (`opc connect -i work`).

### techneut92/gp-protocol — evaluated, NOT a VPN protocol (2026-12)

Correction: despite the name this crate is **not** a GlobalProtect wire
implementation. It is the versioned IPC schema between the GP Client GUI
and its privileged `gpservice` backend (loopback WebSocket / D-Bus):
`WsRequest`/`WsEvent`, `ConnectRequest`, `VpnState`, etc. Useful only if we
ever build a gpservice-style privileged-helper architecture — which is
exactly what `rustyconnect-helper/` already is on Linux. It cannot replace
the `gpclient`/`openconnect` child backends.

Corollary (checked `kyaky/openprotect` crates): the only Rust GP clients
(`openprotect`, `gpclient`) still delegate the tunnel to **libopenconnect
via FFI** (`gp-openconnect-sys`). Nobody has a pure-Rust GP wire
implementation — writing one ourselves remains a research project, not a
feature.

## Study-only references (GPL — read, never copy)

Must be studied **before** borrowing any idea or implementation from them:

- **yuezk/GlobalProtect-openconnect** — the `gpclient` backend we wrap.
  Flag list for `gpclient connect`: `--as-gateway`, `--cookie-cache`,
  `--mtu`, `--os`, `--no-dtls`, `--disable-ipv6`, `--browser manual`,
  `--lock-file`, `--log-format json`. Its commercial GP Connect GUI has:
  SOCKS5 proxy mode, theme-aware tray icon, reconnect on wake, automated
  HIP reports / custom HIP scripts, direct gateway connect (no portal).
  gpservice/gpclient Windows service architecture explains why the tunnel
  survives client exit.
- **techneut92/GlobalProtect-openconnect-dw** — gpservice D-Bus daemon +
  separate GUI; the architectural reference for the Linux privileged-helper
  design (`rustyconnect-helper/`).
- **PiotrWieczorek98/gplatch** — minimal Linux tray client
  (StatusNotifierItem) + polkit rules. Reference for porting the tray to
  Linux after the first release.
- **MagiShira/globalprotect-openconnect-openui** — Tauri frontend; only
  useful as a UX reference, the stack itself is banned (see hard rules).

## Approved features

- **Reconnect on wake** — done (Windows `WM_POWERBROADCAST` in the tray
  window → `TrayAction::SystemResume` → clean Stop + reconnect).
- **Theme-aware tray icon** — done. Solar Bold glyphs (CC BY 4.0,
  attribution in README; SVG sources in `assets/tray-src/`): `shield` for
  idle, `shield-check` for connected, light/dark variants picked by the
  SYSTEM taskbar theme (`AppsUseLightTheme` registry, refreshed on
  `WM_THEMECHANGED`/`WM_SETTINGCHANGE("ImmersiveColorSet")` — the same
  notifications Chromium/Firefox/VS Code use) — deliberately not the app
  theme.

## Post-release ideas (do not implement before v1)

- Linux tray via StatusNotifierItem (ksni or gplatch-style), unlocking
  close-to-tray and wake-reconnect on Linux.
- NRPT split-DNS on Windows (study openprotect's implementation first).
- gpclient flags surfaced in Settings: `--mtu`, `--cookie-cache`,
  `--log-format json` (JSON logs would replace heuristic output parsing).
- SOCKS5 proxy mode (per-app VPN without a system tunnel).
- Automated HIP reports / custom HIP scripts.
- Direct gateway connect without a saved portal.
- Headless SAML/Okta flows (CLI-ish connect without a browser).
