fn main() {
    let target = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target == "macos" {
        println!("cargo:rerun-if-changed=src/mac/calayer.m");
        cc::Build::new()
            .file("src/mac/calayer.m")
            .flag("-fobjc-arc")
            .flag("-fmodules")
            .warnings(true)
            .compile("axc_calayer");
        for framework in ["Foundation", "QuartzCore", "Metal", "IOSurface", "AppKit", "CoreGraphics"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}
