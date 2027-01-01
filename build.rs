fn main() {
    println!("cargo:rerun-if-changed=assets/screenlayout.manifest");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let has_gui = std::env::var_os("CARGO_FEATURE_GUI").is_some();
    if target_os == "windows" && target_env == "msvc" {
        // GPUI's unoptimized debug render frames can exceed Windows' 1 MiB
        // default main-thread stack; reserve 8 MiB (matching Linux/macOS).
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        if !has_gui {
            let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
            let manifest_path = std::path::Path::new(&manifest_dir)
                .join("assets")
                .join("screenlayout.manifest");
            // Apply only to non-GUI binary targets: `gpui.lib` already embeds a
            // MANIFEST resource (ID 24/1/1033), so adding `/MANIFEST:EMBED` under
            // `--features gui` / `gui-test` causes a duplicate-resource link error.
            // Because the shipped `screenlayout` binary has `required-features = ["gui"]`,
            // it does not embed `assets/screenlayout.manifest`; instead,
            // `src/bin/screenlayout.rs` calls `ensure_per_monitor_v2_awareness()` at
            // startup before creating any windows or spawning worker/native/GPUI threads.
            println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
                manifest_path.display()
            );
        }
    }
}
