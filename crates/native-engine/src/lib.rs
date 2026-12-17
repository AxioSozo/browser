//! AxioSozo Native engine supervisor (M1 item 1). Engine-neutral: no Gecko, CEF or WebKit
//! code; an engine is a pinned host executable that speaks the control channel.
//!
//! - [`pin`]: which engine build may start, checked whole-directory before every spawn.
//! - [`profile`]: the profile's preference files, rewritten before every spawn.
//! - [`schema`]: the control channel's host events, every field of every event checked.
//! - [`channel`]: the shell's end of a host's socket pair: a bounded writer, reading with
//!   backpressure (contract §7.4), latest-state replaced in the queue, never a fatal rate.
//! - [`process`]: the host's exit, kill and reap, without ever signalling a reused pid.
//! - [`sandbox`]: the kernel's word on a host's sandbox (contract §17a), never the hello's.
//! - [`supervisor`]: start, readiness, deadlines, failures, strikes and reaping (§15).
//! - [`cgroup`] (Linux): each host in a cgroup of its own, killed whole and reaped only once
//!   empty, so an idle host costs no scan.
//! - [`launch`] (Linux): the launcher a host starts through: user, cgroup and mount
//!   namespaces, so nothing of a host's tree can leave its cgroup or ask systemd to.
//! - [`tree`]: where no cgroup bounds a host (macOS, Linux without one): its tree
//!   remembered, and ended by pause, kill and confirm.
//! - [`sys`]: the one module with `unsafe` code: `posix_spawn`, `waitid`, `kill`, pidfds,
//!   Landlock, kqueue, libproc, `sandbox_check` and the host side of the inherited channel.

#![deny(unsafe_code)]

#[cfg(target_os = "linux")]
pub mod cgroup;
pub mod channel;
#[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
mod gecko_lab;
#[cfg(all(target_os = "macos", feature = "preview-gecko"))]
pub mod gecko_preview;
#[cfg(target_os = "linux")]
pub mod launch;
pub mod pin;
pub mod process;
pub mod profile;
pub mod sandbox;
pub mod schema;
pub mod supervisor;
pub mod tree;

#[allow(unsafe_code)]
pub mod sys;

pub use supervisor::{
    Cause, Command, Confine, HostId, HostSpec, Refusal, SandboxReport, SlotKey, SlotView, Supervisor, SupervisorConfig,
    SupervisorEvent, SurfaceEnd, TreePolicy,
};
