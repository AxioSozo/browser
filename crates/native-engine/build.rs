//! Linux: compiles the host launcher (`launcher/main.rs`, `std` only) with `rustc`, so that
//! every shell that links this crate finds one (`launch::candidates`), whatever it builds:
//! a test of another package, `apps/native/shell-ui` (a workspace of its own), a clean
//! target. Its path is `AXIO_HOST_LAUNCH_BUILT` at compile time.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=launcher/main.rs");
    println!("cargo:rerun-if-changed=launcher/sys.rs");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let launcher = out.join("axio-host-launch");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let target = std::env::var("TARGET").expect("TARGET");
    let status = Command::new(rustc)
        .args(["--edition", "2021", "--crate-type", "bin", "--crate-name", "axio_host_launch"])
        .args(["-C", "opt-level=2", "-C", "debuginfo=0", "--target", &target])
        .arg("-o")
        .arg(&launcher)
        .arg("launcher/main.rs")
        .status()
        .expect("run rustc for the launcher");
    assert!(status.success(), "the launcher (launcher/main.rs) did not compile");
    println!("cargo:rustc-env=AXIO_HOST_LAUNCH_BUILT={}", launcher.display());
}
