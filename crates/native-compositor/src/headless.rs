//! The headless backend: composes each transaction in software into an offscreen canvas and
//! reports it presented at the next poll (one "refresh" later). Tests read the canvas
//! back. On Linux it reads shm and udmabuf frames through the receiver's read-only mapping;
//! on macOS the CALayer backend's offscreen renderer is the headless mode instead, and this
//! one draws chrome and covers only.

use crate::backend::{Backend, Presented};
use crate::scene::{Geometry, Image, Scene};
use crate::soft::{render, Canvas};

pub struct SoftHeadless {
    canvas: Canvas,
    committed: Vec<u64>,
}

impl SoftHeadless {
    pub fn new(geometry: &Geometry) -> SoftHeadless {
        let (w, h) = geometry.physical_size();
        SoftHeadless { canvas: Canvas::new(w, h), committed: Vec::new() }
    }
}

impl Backend for SoftHeadless {
    fn name(&self) -> &'static str {
        "soft-headless"
    }

    fn commit(&mut self, txn: u64, geometry: &Geometry, scene: &Scene) {
        let (w, h) = geometry.physical_size();
        if (w, h) != (self.canvas.width, self.canvas.height) {
            self.canvas = Canvas::new(w, h);
        }
        render(&mut self.canvas, geometry, scene);
        self.committed.push(txn);
    }

    fn poll(&mut self) -> Vec<Presented> {
        let at_ns = crate::now_ns();
        self.committed.drain(..).map(|txn| Presented { txn, at_ns }).collect()
    }

    fn in_use(&self, _channel: u64, _target: u64, _buffer_id: u32) -> bool {
        // The canvas holds a copy; nothing reads a buffer after `commit` returns.
        false
    }

    fn readback(&mut self) -> Option<Image> {
        Some(self.canvas.image())
    }

    fn reset(&mut self) {
        self.canvas.pixels.fill(0);
        self.committed.clear();
    }
}
