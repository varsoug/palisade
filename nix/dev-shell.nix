{ lib
, mkShell
, cargo
, rustc
, clippy
, rustfmt
, pkg-config
, openssl
, dbus
, libGL
, libxkbcommon
, wayland
, libx11
, libxcursor
, libxrandr
, libxi
, libxext
, openconnect
, palisade
}:

mkShell {
  # The packaged derivation installs both binaries (palisade and
  # palisade-daemon) into $out/bin, so they are directly on PATH here.
  packages = [
    cargo rustc clippy rustfmt pkg-config openssl dbus.dev openconnect
    palisade
  ];

  LD_LIBRARY_PATH = lib.makeLibraryPath [
    libGL
    libxkbcommon
    wayland
    libx11
    libxcursor
    libxrandr
    libxi
    libxext
  ];

  shellHook = ''
    echo "palisade dev shell — cargo build / cargo clippy --all-targets -- -D warnings / cargo test"
    echo "packaged binaries on PATH: palisade (palisade-gui), palisade-daemon"
  '';
}
