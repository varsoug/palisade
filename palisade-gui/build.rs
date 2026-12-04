fn main() {
    slint_build::compile_with_config(
        "../ui/app.slint",
        slint_build::CompilerConfiguration::new()
            .with_style("fluent".into())
            .with_include_paths(vec![std::path::PathBuf::from("../ui")]),
    )
    .expect("compile Slint UI");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // Embed the app icon (and version resource) into the .exe so Explorer,
        // the taskbar and the Start menu show Palisade's icon rather than the
        // default Rust/console icon.
        let rc = concat!(env!("CARGO_MANIFEST_DIR"), "/icons.rc");
        let out = concat!(env!("CARGO_MANIFEST_DIR"), "/../assets");
        println!("cargo:rerun-if-changed={rc}");
        println!("cargo:rerun-if-changed={out}/palisade-icon.ico");
        // windres is available from the MinGW toolchain; with MSVC builds the
        // Windows SDK `rc.exe` is used instead.
        let compiler = std::env::var("RC").unwrap_or_else(|_| "windres".into());
        let status = std::process::Command::new(&compiler)
            .arg("-i")
            .arg(rc)
            .arg("-o")
            .arg(std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("icons.res"))
            .status();
        match status {
            Ok(s) if s.success() => {
                println!(
                    "cargo:rustc-link-arg={}",
                    std::path::Path::new(&std::env::var("OUT_DIR").unwrap())
                        .join("icons.res")
                        .display()
                );
            }
            Ok(s) => println!("cargo:warning=resource compiler failed: {s}"),
            Err(e) => println!(
                "cargo:warning=resource compiler not found ({e}); exe will use default icon"
            ),
        }
    }
}
