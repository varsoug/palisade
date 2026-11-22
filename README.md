# Palisade

GlobalProtect is Palo Alto's corporate VPN. The official client is closed,
heavy and Windows-only. **Palisade is an open-source alternative**: a small
native GUI client that speaks the GlobalProtect protocol through
[OpenConnect](https://www.infradead.org/openconnect/) — no webview, no Qt/GTK
runtime, single binary. NixOS is a first-class target: the repo is a flake with
a package, a NixOS module, and a dev shell.

## ✨ Features

| | |
| --- | --- |
| 🪶 **Lightweight** | Pure-Rust [egui](https://github.com/emilk/egui) interface (glow backend). One native binary, no webview, no widget-runtime. |
| 🔓 **Open source** | GPL-3.0-or-later. The protocol is handled by OpenConnect, the free GlobalProtect implementation. |
| 🔒 **No secrets on disk** | Passwords live in the OS keyring (Windows Credential Manager / Secret Service / macOS Keychain). Config files contain no secrets. |
| 🔑 **Two auth modes** | Username/password and SAML SSO via your own browser (OpenConnect `--external-browser`). One-time-code (MFA) prompts are answered in a small dialog. |
| 🧩 **Two backends** | Drive the tunnel with the `openconnect` CLI (default) or with `gpclient`, which performs the portal login itself and presents a different client profile to the portal. |
| 🧅 **Real VPN** | Portal discovery, gateway connect, ESP tunnel, reconnect on unexpected drop, live log view. |
| 🐧 **NixOS-first** | `nix build`, a `services.palisade` NixOS module (declarative portals, sudo wrapper, keyring), and a ready dev shell. |
| 🪟 **Windows target** | Builds for Windows; OpenConnect handles the tunnel (unsigned builds for now). |
| 📋 **Error mapping** | Failure messages mapped to the official client's taxonomy (see `docs/protocol-notes.md`, REA-backed RE notes). |

## 🚀 Usage

1. Start the app, click **Add portal…**, enter the portal hostname (e.g.
   `vpn.example.com`) and your username.
2. Choose **Password** or **SAML (browser)** auth.
3. Pick a **backend**: `openconnect` (default) or `gpclient`. See
   [Backends](#backends) if the portal asks for a one-time code.
4. Click **Connect**. For password auth you can choose to remember the password
   in the system keyring.

Config lives in the platform config dir (`~/.config/palisade/config.json` on
Linux, `%APPDATA%\Palisade\palisade\` on Windows). When there is no user
config, the app falls back to `/etc/palisade/config.json` — that is how the
NixOS module provisions portals declaratively.

### Tray behaviour: X11 and Wayland

Enable **Close to tray** in Settings to keep the VPN connected when the window
is closed. How that works depends on the session type:

| Session | What closing the window does |
| --- | --- |
| X11 | The GUI window is hidden (the existing direct-mode path) and the tray icon stays in the GUI process. Reopen from the tray. |
| Wayland, with a StatusNotifier tray host | The window is destroyed and the GUI process exits, but `palisade-daemon` keeps the VPN session, connection state, and tray icon alive. Clicking the tray icon launches a fresh `palisade` window and reconnects to the daemon, which restores state and pending prompts. |
| No StatusNotifier tray host (or flag off) | Close quits the app and disconnects the VPN as usual. Settings shows "No system tray on this desktop — closing still quits." |

The daemon is started automatically by the GUI on Wayland when the flag is
enabled. It is unprivileged; in daemon mode it owns the privileged VPN helper,
so closing a window cannot tear down the tunnel. It listens only on a
user-private Unix socket (`palisade-daemon.sock`, mode `0600`) under
`$XDG_RUNTIME_DIR` and verifies the connecting user. Passwords are never sent
over that socket: a daemon-mode password must be saved in the OS keyring (the
GUI says so if you try to decline), and the daemon reads it itself. One-time
verification codes do cross this IPC socket so the daemon can write them to the
child PTY. The Nix package installs both `palisade` and `palisade-daemon`, with
`palisade-daemon` alongside the GUI in `$out/bin`.

To quit for good, use **Quit** in the tray menu: it disconnects the VPN and
stops the daemon. On X11, the tray Quit closes the GUI and ends the session;
closing the window with the flag on only hides it.

## 🐧 NixOS

This repo is a flake. Install the app on NixOS with the module:

```nix
{
  inputs.palisade.url = "github:varsoug/Palisade";

  outputs = { nixpkgs, palisade, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      modules = [
        palisade.nixosModules.default
        {
          services.palisade = {
            enable = true;
            backend = "openconnect";  # default for portals without their own backend
            reuseCredentials = true;  # reuse keyring password on repeat prompts
            connectAtStartup = false;
            closeToTray = false;
            allowedUsers = [ "alice" ];  # sudo NOPASSWD for openconnect
            portals = [
              {
                name = "Work";
                portal = "vpn.example.com";
                username = "alice";
                auth = "password";
                backend = "gpclient";  # overrides the service-level backend
              }
              { name = "Other"; portal = "vpn2.example.com"; username = "alice"; }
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
to `/etc/palisade/config.json`, and — when `allowedUsers` is non-empty —
installs a `palisade-openconnect` sudo wrapper plus a matching NOPASSWD
sudoers rule, so the unprivileged GUI can spawn openconnect as root.

`backend` applies to every portal unless that portal sets its own `backend`.
When `gpclient` is selected (service-level or per portal), the module installs
`gpclient` automatically and points `gpclient_bin` at it in the generated
config. When `gpclient` is not selected, `gpclient_bin` is left empty: the app
then falls back to finding `gpclient` on `PATH`, but no portal is configured to
use it. The module does **not** configure root privileges for gpclient: its
upstream privilege flow is unverified on NixOS and may need separate helper
integration. `connectAtStartup` is written to the config but does not apply to
the declarative fallback, which has no last-used portal. The generated config
contains no passwords — those stay in the OS keyring.

## 🔍 How it works

Palisade does not reimplement the GlobalProtect protocol. It spawns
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

gpclient needs a real terminal to prompt for credentials; Palisade gives it
one (a PTY) and types the password and any verification code there. Note that
`--passwd-on-stdin` does **not** work with gpclient: its prompt library refuses
to read from a pipe.

The backend is per portal (portal editor → **Backend**). Binary paths come from
Settings → **openconnect binary** / **gpclient binary**; each empty field means
"find that backend's binary on `PATH`" (`openconnect` and `gpclient`
respectively). A path in **openconnect binary** is never used for a gpclient
portal. The NixOS module points `openconnect_bin` at a sudo wrapper when
`allowedUsers` is set.

On non-NixOS Linux, `packaging/linux/` contains the polkit policy and
installer for `palisade-helper`. The GUI starts this root helper once through
`pkexec` at application startup; connect, disconnect and reconnect then use a
user-private Unix socket and the already-privileged helper, so no additional
password dialogs appear. The helper accepts only the supported VPN backends
and verifies the peer UID.

To install it after `cargo build --release` and
`cargo build --release --manifest-path palisade-helper/Cargo.toml`:

```
pkexec sh packaging/linux/install-privilege-helper.sh /path/to/gpclient
sh packaging/linux/install-user-wrappers.sh
```

The root helper reads `/usr/local/etc/palisade-helper.json`, which the installer
writes with the trusted absolute paths of the two backend binaries.

## 🔁 Differences from the official GlobalProtect client

| | Official client | Palisade |
| --- | --- | --- |
| Source available | ❌ | ✅ GPL-3.0-or-later |
| SAML via your own browser | ❌ (embedded IE WebBrowser) | ✅ |
| Secrets on disk | registry/config files | ❌ keyring only |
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

## 🤝 Contributing

Bug reports and pull requests are welcome. Please open an issue first for
larger changes. Keep `cargo clippy -- -D warnings` and `nix flake check` green.

## 📄 License

GPL-3.0-or-later. Not affiliated with or endorsed by Palo Alto Networks.
GlobalProtect is a trademark of Palo Alto Networks.
