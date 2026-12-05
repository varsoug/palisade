#!/bin/sh
# Install RustyConnect's non-NixOS privilege helper. Run with pkexec/sudo.
# Build first: cargo build --release --manifest-path rustyconnect-helper/Cargo.toml
# Optional: pass the absolute path to gpclient as the first argument.
set -eu

src=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo=$(CDPATH= cd -- "$src/../.." && pwd)
target=${CARGO_TARGET_DIR:-$repo/rustyconnect-helper/target}
gpclient_bin=${1:-/usr/bin/gpclient}
openconnect_bin=${2:-/usr/sbin/openconnect}

install -Dm755 "$target/release/rustyconnect-helper" /usr/local/libexec/rustyconnect-helper
install -Dm644 "$src/com.rustyconnect.vpn.policy" /usr/share/polkit-1/actions/com.rustyconnect.vpn.policy
mkdir -p /usr/local/etc
umask 022
printf '{\n  "gpclient_bin": "%s",\n  "openconnect_bin": "%s"\n}\n' \
    "$gpclient_bin" "$openconnect_bin" > /usr/local/etc/rustyconnect-helper.json
chmod 644 /usr/local/etc/rustyconnect-helper.json

echo 'Installed the RustyConnect privileged helper, config and polkit policy'
echo 'Now run install-user-wrappers.sh as the desktop user'
