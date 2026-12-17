//! engine-surface-v2 bench: `surface-bench shell [options]` spawns a fake engine host
//! (`surface-bench producer`, same binary) and measures producer -> receiver frames.
//!
//! Options: --width --height --scale (1/120) --hz --seconds --warmup --buffers --paint
//! --qos; macOS: --protocol v1|v2 --crash; Linux: --storage shm|dmabuf --fences --copy.

#[path = "../bench/common.rs"]
mod common;
#[cfg(target_os = "linux")]
#[path = "../bench/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "../bench/mac.rs"]
mod platform;

fn main() {
    let args = common::Args::parse();
    let code = match args.command.as_str() {
        "shell" => platform::shell(&args),
        "producer" => platform::producer(&args),
        _ => {
            eprintln!("usage: surface-bench shell [--width W --height H --hz N --seconds S ...]");
            2
        }
    };
    std::process::exit(code);
}
