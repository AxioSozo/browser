// Compiles the macOS content view (an NSView with the engine's layer, shown in the GPUI
// window as a NativeView). Nothing on other targets.
fn main() {
    println!("cargo:rerun-if-changed=src/mac/content_view.m");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new().file("src/mac/content_view.m").flag("-fobjc-arc").flag("-fmodules").compile("axio_content_view");
        for fw in ["AppKit", "Carbon", "QuartzCore", "IOSurface", "CoreVideo", "ScreenCaptureKit"] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }
    }
}
