fn main() {
    println!("cargo:rerun-if-changed=assets/screenlayout.manifest");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
        let manifest_path = std::path::Path::new(&manifest_dir)
            .join("assets")
            .join("screenlayout.manifest");
        // Apply only to binary targets (`screenlayout.exe`) so test harnesses and
        // library builds never collide with linker manifest flags.
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }
}
