//! AxioSozo Native M0-X5 prototype of contracts/engine-surface-v2.md.
//!
//! - [`wire`]: the platform-neutral message codec (normative layouts, §5).
//! - [`state`]: the shell's receiver state machine: navigation record and generations
//!   (I3), one identity per channel (I2), process-wide budgets, present-retire-release,
//!   holds, pacing and message budgets, input gating, heartbeats and deadlines (I1).
//! - [`latest`]: page-driven latest-state messages (cursor, text input, and the control
//!   channel's title, same-document commit, loading state): held for their document's
//!   commit, coalesced over budget, never fatal by rate.
//! - [`restart`]: the crash-loop limit (strikes, not a rate) and the restore plan.
//! - [`outbox`]: ordered, bounded, non-blocking sends with u64 sequence numbers.
//! - [`cap`]: per-period CPU cap for a real-time thread that receives messages (applied
//!   by the transport's receive call, not left to callers).
//! - [`mach`] (macOS): Mach messages + IOSurface port descriptors.
//! - [`mach_shell`] (macOS): the shell's channel port: the §3.1 handshake (private port,
//!   pinned audit token) and the per-channel CPU cap, enforced on every receive.
//! - [`fd`] (Linux): SOCK_SEQPACKET + SCM_RIGHTS/SCM_CREDENTIALS, memfd, dmabuf, sync_file,
//!   and the shell's capped channel end ([`fd::ShellSocket`]).
//! - [`stats`]: latency histograms for the bench.

pub mod cap;
pub mod latest;
pub mod outbox;
pub mod restart;
pub mod state;
pub mod stats;
pub mod wire;

#[cfg(target_os = "macos")]
pub mod mach;

#[cfg(target_os = "macos")]
pub mod mach_shell;

#[cfg(target_os = "linux")]
pub mod fd;
