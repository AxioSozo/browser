//! AxioSozo Native compositor (M1 item 2): one plain native window, UI-toolkit agnostic.
//!
//! - [`compositor::Compositor`] decides what is on screen from the shell's and the
//!   receiver's state (contract engine-surface-v2 §7, §16, §17a) and drives a [`Backend`].
//! - [`channel`] runs one surface channel per host (Mach on macOS, SOCK_SEQPACKET on
//!   Linux) into the `native-surface` receiver.
//! - Backends: [`headless::SoftHeadless`] (offscreen, read back by tests), the CALayer tree
//!   on macOS (`mac`), and the Wayland window on Linux (`wayland`, not run in CI).

pub mod backend;
pub mod buffers;
pub mod channel;
pub mod compositor;
pub mod font;
pub mod headless;
pub mod input;
#[cfg(target_os = "macos")]
pub mod mac;
pub mod scene;
pub mod soft;
pub mod timing;
#[cfg(target_os = "linux")]
pub mod wayland;

use std::sync::OnceLock;
use std::time::Instant;

pub use backend::{Backend, Presented};
pub use compositor::{Compositor, Config, FrameReport, Stats};
pub use scene::{Geometry, Image};

/// The compositor's clock origin (process-wide, so backends and channels agree).
pub fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Nanoseconds on the compositor's clock.
pub fn now_ns() -> u64 {
    channel::ns_since(epoch())
}
