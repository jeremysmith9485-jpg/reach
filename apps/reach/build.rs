fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    println!("cargo:rerun-if-changed=src/linux/pw_shim.c");

    let mut build = cc::Build::new();
    build.file("src/linux/pw_shim.c");
    build.warnings(true);

    let out = std::process::Command::new("pkg-config")
        .args(["--cflags-only-I", "libpipewire-0.3"])
        .output()
        .expect("run pkg-config --cflags-only-I libpipewire-0.3");
    if !out.status.success() {
        panic!(
            "pkg-config failed for libpipewire-0.3 (install libpipewire-0.3-dev): {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let cflags = String::from_utf8_lossy(&out.stdout);
    for token in cflags.split_whitespace() {
        if let Some(dir) = token.strip_prefix("-I") {
            build.include(dir);
        } else {
            build.flag(token);
        }
    }

    // Do NOT emit cargo:rustc-link-lib=pipewire-0.3: pw_shim.c uses dlopen("libpipewire-0.3.so.0")
    // at runtime so AppImage binaries have zero hard build-time PipeWire library linkage.
    build.compile("reach_pw_shim");
}
