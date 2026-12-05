# RustyConnect roadmap

Priorities reflect user decisions (see `docs/research-notes.md` for the
feature survey these came from). Status legend: ✅ done · 🔨 in progress ·
⬜ planned · 💡 idea.

## Release 1.0 — finish line

Everything below should land (or be consciously deferred) before tagging v1.

### ✅ Config migration Palisade → RustyConnect — done

`AppConfig::load()` now: (1) adopts a whole pre-rename config when the new
path is missing (writes it to the new location, old files kept); (2) when a
fresh new config exists but has no portals, merges portals/`last_portal`
from the first legacy file that has them (new settings win). Legacy paths:
`PALISADE_CONFIG` env, `%APPDATA%\Palisade\palisade\config\config.json`, and
the older flat `%APPDATA%\Palisade\palisade\config.json`. Keyring reads fall
back to the `palisade` service; `delete_password` clears both. Windows
autostart migrates the `Palisade` Run value to `RustyConnect` on next apply.
Verified live: ETSP portal adopted from the flat legacy file.

### 🔨 Wintun / stale-session cleanup — code done, live check pending

`clear_stale_session(portal, bin)` now runs once before the first connect
(any backend). Windows: `stale_session_present()` fast-path — VPN-ish
adapter with an IPv4 (`ipconfig /all` parse) or a stray `gpclient.exe`/
`openconnect.exe` (`tasklist`) — skips the GPConnect service restart
entirely when nothing is stale; otherwise `taskkill /F` on orphaned
backends then `restart_gpconnect_service()`. Unix unchanged: gpclient
`disconnect` only. Also fixed `parse_tunnel_ip`: ipconfig puts a blank
line after each adapter header, so the old parser never matched — the
tunnel IP lookup was silently dead. Live verification (kill GUI mid-
tunnel → restart → connect) stays on the manual checklist; do NOT run it
unattended — the portal blocks AI agents (see docs/workflow.md).

### 🔨 Per-portal HIP report option — code done, live check pending

`PortalConfig.hip_report: HipReport` (`Auto` default = old behaviour,
`Off`, `BuiltIn`, `CustomScript(PathBuf)`) with a radio group + script-path
field in the portal editor. Mapping: openconnect → `Off` drops
`--csd-wrapper`, `Auto`/`BuiltIn` keep the bundled `hipreport.sh`
discovery, `CustomScript` → `--csd-wrapper=<path>` (script prints XML on
stdout). gpclient → `Off` nothing, `Auto` follows the global
`Settings.gpclient_hip`, `BuiltIn` → `--hip`, `CustomScript` → `--hip`
plus a warning (gpclient has no custom-script flag — verified against
`gpclient connect --help`). A real HIP portal is needed for end-to-end
verification; arg plumbing is unit-tested.

### 🔨 Per-portal direct-gateway connect — code done, live check pending

`PortalConfig.gateway: Option<String>` — when set, the connect target is
the gateway instead of the portal. gpclient gets `--as-gateway` (verified
in `gpclient connect --help`); openconnect has no such flag, so the
gateway host is simply the positional argument (GP gateways serve the
same XML API — needs live verification). Editor: optional "Gateway"
field; empty = normal portal flow. Future: auto-fallback — cache the
gateway address from the portal's getconfig response and offer/auto-use
it when the portal is unreachable.

### ✅ gp-protocol evaluation — done, negative result

`techneut92/gp-protocol` turned out to be the GUI↔`gpservice` IPC schema,
not a GlobalProtect wire implementation — it cannot replace the
`gpclient`/`openconnect` backends (details in `docs/research-notes.md`).
Also verified `kyaky/openprotect` still tunnels through libopenconnect via
FFI (`gp-openconnect-sys`): no pure-Rust GP protocol implementation exists
to adopt. The child-process backend architecture stays; "native protocol
backend" moves to far-future research.

### 🔨 Release engineering — in progress

- ✅ `CHANGELOG.md` created; release process documented in
  `docs/workflow.md` (changelog → version bump → `v*` tag → release.yml
  zip). Version stays `0.1.0` until the first tagged release.
- ✅ CI now builds `rustyconnect-helper` (was missing).
- ⬜ Remaining: sign off the manual checklist (needs a HIP portal for the
  HIP item and failsafe-armed live tests), first `v0.1.0` tag, installer
  story or documented manual install (manual install already documented).
- ✅ Linux tray timing — decided: **post-1.0**. Windows is the primary
  target; close-to-tray degrades to quit on Linux until
  StatusNotifierItem lands (already in Post-1.0 backlog).

## Post-1.0 backlog

- **NRPT split DNS (Windows)** — approved ("тогда делаем"). Server pushes
  the domain list; we write NRPT rules so corporate domains resolve via
  tunnel DNS. Study openprotect's registry implementation first (Apache-2.0).
  Per-portal or global toggle TBD during implementation.
- **SOCKS5 proxy mode** — per-portal `routing: FullTunnel | SocksProxy`.
  On Windows it's niche (per-app VPN without route takeover); on Linux
  it's the no-root path. Needs UI to tell the user which apps to point at
  the proxy. Design before building.
- **SAML paste flow** — manual SAML-response paste as fallback when the
  localhost redirect channel is broken (Tailscale etc.). Backlog; user has
  no way to test it yet.
- **gpclient flags in Settings** — surface `--mtu`, `--cookie-cache`,
  `--log-format json` (JSON logs would replace heuristic output parsing).
  Cheap wins once Settings UI stabilises.
- **Linux tray (StatusNotifierItem)** — ksni or gplatch-style; unlocks
  close-to-tray + wake-reconnect on Linux. Reference: gplatch (GPL —
  study only).

## Far future

- **Headless SAML / Okta** — full HTTP auth without a browser (SSH,
  containers). Farthest backlog; mostly irrelevant for a GUI client.
- **Multi-instance tunnels** — several portals connected at once
  (`connect -i work`). Requires reworking the single-`Session` architecture
  into per-tunnel sessions. Biggest architectural change on this list.
- **Native protocol backend** — research project: no pure-Rust GP wire
  implementation exists today (gp-protocol is IPC, openprotect wraps
  libopenconnect). Only revisit if one appears or we commit to writing it.
