//! A backend shows scenes: a CALayer tree (macOS), a software or GL composition into an
//! offscreen target (headless tests), or a Wayland window.

use crate::scene::{Geometry, Image, Scene};

/// The backend put transaction `txn` on screen (or into its offscreen target) at `at_ns`
/// (the compositor's clock, [`crate::now_ns`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Presented {
    pub txn: u64,
    pub at_ns: u64,
}

pub trait Backend {
    /// A short name for reports ("soft-headless", "calayer-offscreen", ...).
    fn name(&self) -> &'static str;
    /// Applies `scene` as one transaction (§7.2: one call, one UI transaction) and returns
    /// once it is with the render server (macOS: the `CATransaction` is committed and
    /// flushed). `txn` increases by one per call.
    fn commit(&mut self, txn: u64, geometry: &Geometry, scene: &Scene);
    /// Both panes must become visible in the same display transaction. Single-pane
    /// backends reject split mode before any visibility or input is changed.
    fn supports_split(&self) -> bool {
        false
    }
    fn commit_split(&mut self, _txn: u64, _left: (Geometry, &Scene), _right: (Geometry, &Scene), _origin: (u32, u32)) {
        unreachable!("backend does not support split view")
    }
    /// Transactions presented since the last call, in order.
    fn poll(&mut self) -> Vec<Presented>;
    /// Whether the backend (or the system compositor) may still read the buffer of
    /// `(channel, target, buffer_id)` that left the scene in a presented transaction
    /// (macOS: `IOSurfaceIsInUse`; Wayland: no `wl_buffer.release` yet).
    fn in_use(&self, channel: u64, target: u64, buffer_id: u32) -> bool;
    /// The backend's own output, if it renders offscreen (headless tests).
    fn readback(&mut self) -> Option<Image>;
    /// Drops every layer and resource (a compositor recovery). The next `commit` builds the
    /// tree again from the scene; nothing about covers is kept here, so a recovery shows
    /// exactly the cover state the shell and receiver hold.
    fn reset(&mut self);
    /// Whether the remote-layer API passed its self-test (macOS `CALayerHost`).
    fn remote_layer(&self) -> Result<(), String> {
        Err("private_api_missing: no remote layer on this backend".into())
    }
}
