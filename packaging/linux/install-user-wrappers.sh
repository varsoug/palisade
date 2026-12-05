#!/bin/sh
# Install RustyConnect's per-user helper client and backend wrappers.
# Build first: cargo build --release --manifest-path rustyconnect-helper/Cargo.toml
set -eu

src=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo=$(CDPATH= cd -- "$src/../.." && pwd)
target=${CARGO_TARGET_DIR:-$repo/rustyconnect-helper/target}
bin=${HOME}/.local/bin
install -Dm755 "$target/release/rustyconnect-helper-client" "$bin/rustyconnect-helper-client"
install -Dm755 "$src/rustyconnect-gpclient-wrapper" "$bin/gpclient"
install -Dm755 "$src/rustyconnect-openconnect-wrapper" "$bin/rustyconnect-openconnect"

echo "Installed RustyConnect helper client and wrappers in $bin"
