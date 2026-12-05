# Debian trixie / X11 deployment notes (battle-tested 2026-11-26)

These are the practical gotchas found while bringing RustyConnect up on a
Butterbian 13 (Debian trixie) XFCE/X11 host with an AMD Radeon 780M against
the `vpn.etsp.ru` GlobalProtect portal (backend: `gpclient`). The upstream
README assumes NixOS first; this file is the non-NixOS field manual.

## Verified working setup

| Component | Version / path |
|---|---|
| `rustyconnect` GUI | `~/.local/bin/rustyconnect` (built from workspace root with `cargo build --release`) |
| Privileged helper | `/usr/local/libexec/rustyconnect-helper` (built via `rustyconnect-helper/Cargo.toml`, installed by `packaging/linux/install-privilege-helper.sh`) |
| Helper config | `/usr/local/etc/rustyconnect-helper.json` |
| polkit policy | `/usr/share/polkit-1/actions/com.rustyconnect.vpn.policy` |
| Per-user wrappers | `~/.local/bin/rustyconnect-helper-client`, `gpclient`, `rustyconnect-openconnect` (from `install-user-wrappers.sh`) |
| Backend engine | `globalprotect-openconnect` **2.6.4** (`.deb` from yuezk releases; provides `/usr/bin/gpclient`, `/usr/bin/gpservice`, `/usr/bin/gpauth`) |
| System openconnect | `openconnect 9.12` (`/usr/sbin/openconnect`), TUN kernel module present, `/dev/net/tun` available |

Install order that works:

```
# engine + system openconnect
sudo apt install openconnect
sudo apt install ./globalprotect-openconnect_2.6.4-1_amd64.deb
# helper (absolute paths matter — pkexec resets cwd)
pkexec sh "$PWD/packaging/linux/install-privilege-helper.sh" /usr/bin/gpclient /usr/sbin/openconnect
sh "$PWD/packaging/linux/install-user-wrappers.sh"
install -Dm755 target/release/rustyconnect ~/.local/bin/rustyconnect
```

## Gotcha 1: the system `gpclient` shadows the privileged wrapper

`packaging/linux/install-user-wrappers.sh` puts a `gpclient` wrapper in
`~/.local/bin` that forwards to `rustyconnect-helper-client`. But the upstream
`.deb` also installs `/usr/bin/gpclient`, and on this host `/usr/bin` comes
before `~/.local/bin` in `PATH`. Result: RustyConnect spawns the **unprivileged**
`/usr/bin/gpclient` directly; the tunnel authenticates fine but dies at:

```
Failed to bind local tun device (TUNSETIFF): Operation not permitted
To configure local networking, openconnect must be running as root
mkdir: cannot create directory '/var/run/vpnc': Permission denied
openconnect_mainloop returned -5
```

**Fix applied:** rename the system binary so the wrapper wins:

```
sudo mv /usr/bin/gpclient /usr/bin/gpclient.real
sudo vi /usr/local/etc/rustyconnect-helper.json   # gpclient_bin -> /usr/bin/gpclient.real
```

`which -a gpclient` must show only `~/.local/bin/gpclient`.
The helper config must point at the **real** binary (it runs as root and
cannot use the user wrapper).

## Gotcha 2: forced `--hip` breaks the connection through the helper

`rustyconnect-core/src/session.rs` used to always append `--hip` for the
`Backend::Gpclient` branch. `gpclient` then set `CSD_WRAPPER` to
`/usr/libexec/gpclient/hipreport.sh`. When gpclient is launched by the root
helper, that script runs as root and fails:

```
HIP script '/usr/libexec/gpclient/hipreport.sh' returned non-zero status: 1
openconnect_make_cstp_connection failed
Error: OpenConnect exited with status 1
```

Two contributing bugs in the upstream HIP wrapper:
- it hardcodes `LINUX_GPCLIENT_BIN="/usr/bin/gpclient"` (broken after Gotcha 1);
- it redirects stderr to `/tmp/gpclient-hipreport.log`, which root cannot
  overwrite safely when the file was created by the user.

For this portal HIP is **not** mandatory: the portal reports no CSC criteria,
and with `--hip` removed the tunnel comes up. Server only warns:

```
WARNING: Server asked us to submit HIP report with md5sum ...
VPN connectivity may be disabled or limited without HIP report submission.
```

In practice: `tun0` is created, routes to `10.0.0.0/8` and `10.50.11.x` are
installed, ICMP to corporate hosts works.

**Fix applied locally:** removed `.arg("--hip")` from the `Backend::Gpclient`
arm of `build_command()` in `rustyconnect-core/src/session.rs` (backup at
`session.rs.bak`) and rebuilt. If HIP becomes necessary, restore the flag
and fix the wrapper to call `/usr/bin/gpclient.real` as UID 1000 via
`--hip-user 1000`, with a world-writable or root-owned log path.

## Gotcha 3: pkexec resets cwd and strips XDG_RUNTIME_DIR

Always call the installer with an **absolute** script path:

```
pkexec sh "/media/oleg/Local Disk/Coding Projects/RustyConnect/packaging/linux/install-privilege-helper.sh" ...
```

`pkexec sh install-privilege-helper.sh` fails with "cannot open ...: No such
file". The helper receives the socket path as argv[1] from the GUI
(`/run/user/1000/rustyconnect-helper.sock`), so a missing `XDG_RUNTIME_DIR` in the
pkexec environment is not fatal — but the GUI logs
"privileged helper did not create its socket" if a stale helper from a
previous instance still owns the path. Stopping/restarting the GUI cleans
this up (the helper self-terminates ~20 s after its parent GUI exits).

## Gotcha 4: `pkill -f '/home/oleg/.local/bin/rustyconnect'` kills the calling shell

The pattern matches the shell's own command line. Use `pkill -x rustyconnect`
or resolve the exact PID before restarting the app from a script.

## Verified end state (2026-11-26)

```
$ ip -br link show tun0
tun0 UNKNOWN  <POINTOPOINT,MULTICAST,NOARP,UP,LOWER_UP>
$ ip addr show tun0 | grep inet
inet 172.16.24.172/32 scope global tun0
$ ip route show dev tun0
10.0.0.0/8 scope link
10.50.11.5 scope link
10.50.11.10 scope link
$ ping -c1 10.50.11.5
1 packets transmitted, 1 received, 0% packet loss, ~6.5 ms
```

`gpclient.real connect vpn.etsp.ru --os=Windows --user <user>` runs as root
via the helper; the GUI runs as the desktop user. Authentication uses a PTY
(password typed, never in argv). Portal-to-gateway login succeeds, ESP
session establishes, TUN device and split routes are configured by
`/usr/libexec/gpclient/vpnc-script`.

## Environment of this host

- X11 (Xorg 21.1, XFCE 4.20, lightdm), **not** Wayland — global hotkeys and
  X11-specific tools (ksnip, flameshot, xdotool) work directly.
- Russian/US layouts switch with Alt+Shift via
  `/etc/X11/xorg.conf.d/00-keyboard.conf` (`grp:alt_shift_toggle`).
- Compositing is handled by xfwm4; picom is installed but not enabled.
- Passwordless sudo via `/etc/sudoers.d/99-oleg-nopasswd` and a matching
  polkit rule for `org.freedesktop.policykit.exec`. Useful when iterating
  on helper installs, but keep the polkit policy for non-interactive cases.
