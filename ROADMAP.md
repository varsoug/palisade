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

### ⬜ Per-portal HIP report option — **designed, needs UI**

Not all portals require HIP; those that do cut network access without a
report. Add to `PortalConfig`:

```rust
pub enum HipReport {
    Off,                    // default
    BuiltIn,                // generate a standard report ourselves
    CustomScript(PathBuf),  // run a user script; its stdout is the XML
}
```

Backend mapping: `gpclient` → `--hip` / `--hip=<path>`; `openconnect` →
`--csd-wrapper <script>` (script gets `--cookie/--md5/--client-ip` args and
prints XML on stdout — see openconnect `trojans/hipreport.sh`). For
`openconnect` + `BuiltIn` we need our own generator — **openprotect
(Apache-2.0) has one, including gateway-IP pinning for flaky DNS; study and
reuse**. UI: dropdown in the portal editor + explanation text. Testing:
user has no HIP portal — implement behind the flag, verify arg plumbing
with a mock script, mark manual verification pending.

### ⬜ Per-portal direct-gateway connect — **designed, needs UI**

`PortalConfig.direct_gateway: bool`. `gpclient` gets `--as-gateway`;
`openconnect` already talks to whatever host it's given, so pass the
gateway address as the portal host. Editor checkbox "Connect directly to
gateway (skip portal)". Future: auto-fallback — the portal's getconfig
response contains the gateway address; cache it and fall back when the
portal is unreachable.

### ⬜ gp-protocol evaluation — **high priority**

`techneut92/gp-protocol` (Apache-2.0/MIT) is a native Rust GlobalProtect
protocol implementation. Evaluate: can it replace the `gpclient`/`openconnect`
child-process backends entirely (auth, HIP, tunnel)? If yes, it removes
the external-binary dependency, the elevation dance and most parsing
heuristics. **Study it before writing any protocol code ourselves**
(see `docs/research-notes.md` hard rules). Deliverable: a short
feasibility note + prototype branch, not a commitment.

### ⬜ Release engineering

- Versioning + `CHANGELOG.md`, git tag workflow.
- `cargo build --release` pipeline docs; unsigned-binary SmartScreen note
  already in README — add installer story or document manual install.
- NixOS `nix flake check` must stay green; verify `rustyconnect-helper`
  workspace still builds.
- Decide Linux tray timing (see backlog) — close-to-tray currently degrades
  to quit on Linux.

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
- **Native protocol backend** — if gp-protocol proves out, a
  `Backend::Native` variant that drops the external binary entirely.
