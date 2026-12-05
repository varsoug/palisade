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
, fontconfig
, freetype
, openconnect
}:

mkShell {
  env = {
    NIX_LDFLAGS = "";
    LIBRARY_PATH = lib.makeLibraryPath [ fontconfig freetype ];
  };

  packages = [ cargo rustc clippy rustfmt pkg-config openssl dbus.dev fontconfig.dev freetype.dev openconnect ];

  LD_LIBRARY_PATH = lib.makeLibraryPath [
    libGL
    libxkbcommon
    wayland
    libx11
    libxcursor
    libxrandr
    libxi
    libxext
    fontconfig
    freetype
  ];

  shellHook = ''
    echo "rustyconnect dev shell — cargo build / cargo clippy --all-targets -- -D warnings / cargo test"
  '';
}
