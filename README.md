# RustyConnect

GlobalProtect is Palo Alto's corporate VPN. The official client is closed,
heavy and Windows-only. **RustyConnect is an open-source alternative**: a small
native GUI client that speaks the GlobalProtect protocol through
[OpenConnect](https://www.infradead.org/openconnect/) — no webview, no Qt/GTK
runtime, single binary. **Windows is the primary platform.** Linux (including
a NixOS flake with a package, module and dev shell) and macOS are best-effort.

## ✨ Features

| | |
| --- | --- |
| 🪶 **Lightweight** | Native [CPUI](https://cpui.io/) interface — CPU-rendered, immediate-mode Rust UI. One small native binary, no webview, no Qt/GTK runtime. |
| 🔓 **Open source** | GPL-3.0-or-later. The protocol is handled by OpenConnect, the free GlobalProtect implementation. |
| 🔒 **Secrets off disk by default** | Passwords live in the OS keyring (Windows Credential Manager / Secret Service / macOS Keychain); storing them in `config.json` is a per-portal opt-in with a warning. |
| 🔑 **Two auth modes** | Username/password and SAML SSO via your own browser (OpenConnect `--external-browser`). One-time-code (MFA) prompts are answered in a small dialog. |
| 🧩 **Two backends** | Drive the tunnel with the `openconnect` CLI (default) or with `gpclient`, which performs the portal login itself and presents a different client profile to the portal. |
| 🧅 **Real VPN** | Portal discovery, gateway connect, ESP tunnel, reconnect on unexpected drop, live log view. |
| 🪟 **Windows first** | The primary platform: system tray, self-elevation, Credential Manager, GPConnect service cleanup. |
| 🐧 **NixOS-first** | `nix build`, a `services.rustyconnect` NixOS module (declarative portals, sudo wrapper, keyring), and a ready dev shell. |
| 📋 **Error mapping** | Failure messages mapped to the official client's taxonomy (see `docs/protocol-notes.md`, REA-backed RE notes). |

## 🚀 Usage

1. Start the app, click **Add portal…**, enter the portal hostname (e.g.
   `vpn.example.com`) and your username.
2. Choose **Password** or **SAML (browser)** auth.
3. Pick a **backend**: `openconnect` (default) or `gpclient`. See
   [Backends](#backends) if the portal asks for a one-time code.
4. Click **Connect**. For password auth you can choose to remember the
   password — per portal, either in the system keyring or (with a warning)
   in the config file.

Config lives in the platform config dir (`~/.config/rustyconnect/config.json` on
Linux, `%APPDATA%\RustyConnect\rustyconnect\` on Windows). When there is no user
config, the app falls back to `/etc/rustyconnect/config.json` — that is how the
NixOS module provisions portals declaratively.

## 🐧 NixOS

This repo is a flake. Install the app on NixOS with the module:

```nix
{
  inputs.rustyconnect.url = "github:varsoug/RustyConnect";

  outputs = { nixpkgs, rustyconnect, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      modules = [
        rustyconnect.nixosModules.default
        {
          services.rustyconnect = {
            enable = true;
            allowedUsers = [ "alice" ];  # sudo NOPASSWD for openconnect
            portals = [
              { name = "Work"; portal = "vpn.example.com"; username = "alice"; auth = "password"; }
            ];
          };
        }
      ];
    };
  };
}
```

The module installs the package, loads the `tun` kernel module, enables
GNOME keyring (Secret Service for stored passwords), writes the portal config
to `/etc/rustyconnect/config.json`, and — when `allowedUsers` is non-empty —
installs a `rustyconnect-openconnect` sudo wrapper plus a matching NOPASSWD
sudoers rule, so the unprivileged GUI can spawn openconnect as root.

## 🔍 How it works

RustyConnect does not reimplement the GlobalProtect protocol. It spawns
`openconnect --protocol=gp` as a managed child process (password on stdin for
password auth, `--external-browser` for SAML), parses its output into a
connection state machine, and kills/restarts it as needed. Tunnel I/O, TLS,
ESP framing and HIP stay in battle-tested OpenConnect code. The official
client's wire vocabulary — `prelogin.esp` → `getconfig.esp` →
`ssl-tunnel-connect.sslvpn` → `hipreport.esp` — is exactly what OpenConnect
speaks (confirmed by REA-backed analysis of the official 5.2.13-48 binaries,
see `docs/protocol-notes.md`).

On Unix the child runs on a PTY, so follow-up prompts (a one-time code
challenge) can be answered from the GUI instead of a terminal. The password and
the code are written to that PTY like typed input — never passed as command-line
arguments, where other local users could read them from `ps`.

## 🧩 Backends

| Backend | Login handled by | Use when |
| --- | --- | --- |
| `openconnect` (default) | the openconnect CLI | the portal accepts a plain password, or SAML |
| `gpclient` | [gpclient](https://github.com/yuezk/GlobalProtect-openconnect), which does the portal login itself over HTTP and then runs the tunnel through the openconnect library | openconnect's login stalls after a one-time code is sent, or you need gpclient's client profile |

Both backends ask the portal to see us as a **Windows** client — `--os=win`
for openconnect, `--os=Windows` for gpclient (each validates its own spelling).
Portals routinely reject unknown client OSes — a Linux profile can be answered
with `status=512 auth-failed` — and on Windows the client uses a different
version string and nonce, so the two are not interchangeable.

gpclient insists on an interactive prompt for credentials: on Unix RustyConnect
gives it a PTY and types the password and any verification code there; on
Windows its stdin is a pipe and the password is written through a dedicated
input handle (gpclient's prompt library refuses `--passwd-on-stdin`).

The backend is per portal (portal editor → **Backend**). Binary paths come from
Settings → **openconnect binary** / **gpclient binary**; each empty field means
"use the bundled copy, else find that backend's binary on `PATH`". The bundled
copy is `<name>\<name>.exe` next to `palisade.exe` and exists only on Windows:
the release zip (`.github/workflows/release.yml`, run on `v*` tags or by hand)
ships the official OpenConnect build in `openconnect\`. A path in **openconnect binary** is never used for a gpclient
portal. The NixOS module points `openconnect_bin` at a sudo wrapper when
`allowedUsers` is set.

On non-NixOS Linux, `packaging/linux/` contains the polkit policy and
installer for `rustyconnect-helper`. The GUI starts this root helper once through
`pkexec` at application startup; connect, disconnect and reconnect then use a
user-private Unix socket and the already-privileged helper, so no additional
password dialogs appear. The helper accepts only the supported VPN backends
and verifies the peer UID.

To install it after `cargo build --release` and
`cargo build --release --manifest-path rustyconnect-helper/Cargo.toml`:

```
pkexec sh packaging/linux/install-privilege-helper.sh /path/to/gpclient
sh packaging/linux/install-user-wrappers.sh
```

The root helper reads `/usr/local/etc/rustyconnect-helper.json`, which the installer
writes with the trusted absolute paths of the two backend binaries.

## 🔁 Differences from the official GlobalProtect client

| | Official client | RustyConnect |
| --- | --- | --- |
| Source available | ❌ | ✅ GPL-3.0-or-later |
| SAML via your own browser | ❌ (embedded IE WebBrowser) | ✅ |
| Secrets on disk | registry/config files | ❌ keyring by default (config-file storage is opt-in per portal) |
| Declarative NixOS setup | ❌ | ✅ module |
| Telemetry | ✅ | ❌ |
| Windows code signing | ✅ | ❌ (unsigned builds) |
| Vendor support | ✅ | ❌ community |

## 🔧 Building from source

Requires a Rust toolchain. On NixOS use the dev shell (rustup does not run there):

```
nix develop        # or: nix-shell
cargo build --release
```

On other systems: install Rust via [rustup](https://rustup.rs/), then
`cargo build --release`. OpenConnect is not needed to build, only at runtime.

Other checks:

```
cargo clippy --all-targets -- -D warnings
cargo test
nix build && nix flake check     # package + NixOS module type-check
```

### Windows

Install [Rust via rustup](https://rustup.rs/) (x86_64-pc-windows-msvc), then:

```
cargo build --release --target x86_64-pc-windows-msvc
```

OpenConnect on Windows needs a TUN/TAP driver; see the OpenConnect
documentation. Builds are unsigned — expect SmartScreen warnings.

## 🗺️ Roadmap: Slint UI

The egui frontend is being replaced by [Slint](https://slint.dev): declarative
`.slint` files plus a thin Rust bridge. `palisade-core` stays the source of
truth (config, keyring, session, connection state); only `palisade-gui`
changes.

- **Starting point:** branch `sdd/slint-client` (`ui/*.slint`, `src/bridge.rs`,
  design spec in `docs/superpowers/specs/2026-11-23-slint-client-design.md`).
  It predates the Windows work on `main`, so port it onto `main` rather than
  merging the branch.
- **Mockups:** `docs/design-mockups/` (16 screens, `contact-sheet.png`, HTML
  prototype in `app/index.html`). Build the UI from them, with three
  deliberate deviations:
  1. **Name:** the mockups say "GPConnect"; the window and tray say
     "Palisade".
  2. **Connected screen:** below the mockup's Portal / Username / Tunnel IP
     rows, add a collapsible **Connection details** block: split/full mode,
     routes, gateway, transport, DNS, traffic, subnet-conflict and WSL
     warnings, and a **Copy** button (data: `TunnelInfo` + `netinfo::NetInfo`).
  3. **Settings:** add the gpclient toggles that the mockup lacks:
     "Ignore TLS certificate errors" (`gpclient_ignore_tls_errors`) and
     "Submit HIP report" (`gpclient_hip`).
- **Keep:** Windows tray, self-elevation, single instance, HKCU autostart,
  backends next to the exe, close-to-tray, password/OTP dialogs, keyring-only
  secrets.
- **Done when:** feature parity with the egui UI, egui removed, Windows and
  Linux/Nix CI green, Windows release zip still builds.

## 🤝 Contributing

Bug reports and pull requests are welcome. Please open an issue first for
larger changes. Keep `cargo clippy -- -D warnings` and `nix flake check` green.

## 📄 License

GPL-3.0-or-later. Not affiliated with or endorsed by Palo Alto Networks.
GlobalProtect is a trademark of Palo Alto Networks.

Tray icons are based on the Solar Bold icon set by 480 Design
(CC BY 4.0, https://www.figma.com/community/file/1166831539721848736) —
sources in `assets/tray-src/`.
