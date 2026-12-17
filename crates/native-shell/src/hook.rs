//! What the compositor (M1 item 2) learns from the shell core, in the shell's own call stack
//! so that no message of a host can overtake it.
//!
//! - A host's surface channel is handed over when the host starts
//!   ([`CompositorHook::host_started`]).
//! - A target is bound on the compositor's receiver **before** the host is told about it
//!   ([`CompositorHook::target_bound`] runs before `create` is sent), so a host that
//!   registers buffers as soon as it learns of a target never names an unknown one.
//! - Every commit the shell applies and every `first_paint` that counts reach the
//!   compositor in the same call ([`CompositorHook::committed`], [`CompositorHook::painted`]).
//!
//! With a hook installed, remote-layer mode sends `commit_ack` only when the compositor says
//! the cover over that target was committed to the render server
//! ([`crate::Shell::cover_committed`], contract §17a item 2).

use native_engine::{HostId, SurfaceEnd};

pub trait CompositorHook {
    /// A host started: the shell's end of its surface channel (frames, or size and input
    /// only for a remote-layer slot, §17a.1).
    fn host_started(&mut self, end: SurfaceEnd);
    /// `target` of `host` exists from now on (covered, no document yet). Called before the
    /// host receives `create`.
    fn target_bound(&mut self, host: HostId, target: u64, identity: u32);
    /// `target` is gone: closed, moved to a new host, or its host failed.
    fn target_unbound(&mut self, host: HostId, target: u64);
    /// The shell applied the cross-document commit of host generation `gen` to `target`;
    /// the address line shows `origin` from now on.
    fn committed(&mut self, target: u64, gen: u64, origin: &str);
    /// `first_paint` of `target`'s committed generation `gen` counts (it may have arrived
    /// before its commit).
    fn painted(&mut self, target: u64, gen: u64);
    /// Whether the window can show a remote layer: the compositor's self-test of the
    /// remote-layer API, run once at its start. `Err`: no remote-layer engine is started
    /// (contract §17a, `private_api_missing`).
    fn remote_layer(&self) -> Result<(), String> {
        Ok(())
    }
    /// Remote-layer mode (§17a.1 item 1): the host says its published tree has the size of
    /// TARGET_CONFIG `config_seq` of `target`. `Ok(true)`: the newest such answer, apply it;
    /// `Ok(false)`: older than one already applied, drop it; `Err`: a config the
    /// compositor never sent (`unknown_config`), a fault of the host.
    fn layer_config(&mut self, target: u64, config_seq: u32) -> Result<bool, &'static str> {
        let _ = (target, config_seq);
        Ok(true)
    }
}
