//! The macOS backend: a CALayer tree (`src/mac/calayer.m`). Frames are the hosts'
//! IOSurfaces set as layer contents (no copy); chrome and cover are small software-drawn
//! images. Offscreen mode renders with `CARenderer` into a Metal texture and reads it back
//! (headless tests); window mode shows an `NSWindow` (needs the main thread and an on-screen
//! session).

use std::collections::HashMap;
use std::ffi::{c_char, c_void};

use crate::backend::{Backend, Presented};
use crate::scene::{Geometry, Image, Scene};
use crate::soft::{chrome_canvas, cover_canvas, Canvas};

#[repr(C)]
struct AxcImage {
    pixels: *const u32,
    width: u32,
    height: u32,
}

#[repr(C)]
struct AxcScene {
    txn: u64,
    width: u32,
    height: u32,
    scale: f64,
    chrome: AxcImage,
    chrome_height: u32,
    cx: u32,
    cy: u32,
    cw: u32,
    ch: u32,
    content: *mut c_void,
    content_w: u32,
    content_h: u32,
    popup: *mut c_void,
    popup_x: i32,
    popup_y: i32,
    popup_w: u32,
    popup_h: u32,
    remote: u32,
    remote_w: u32,
    remote_h: u32,
    cover: AxcImage,
}

extern "C" {
    fn axc_create(width: u32, height: u32, scale: f64, offscreen: i32) -> *mut c_void;
    fn axc_destroy(handle: *mut c_void);
    fn axc_remote_selftest(err: *mut c_char, len: usize) -> i32;
    fn axc_commit(handle: *mut c_void, scene: *const AxcScene);
    fn axc_render(handle: *mut c_void, out: *mut u32, pw: u32, ph: u32) -> u64;
    fn axc_shown(handle: *mut c_void) -> u64;
    fn axc_in_use(surface: *mut c_void) -> i32;
    fn axc_reset(handle: *mut c_void);
    fn axc_app_init();
    fn axc_pump(handle: *mut c_void, seconds: f64) -> i32;
}

/// Window mode: sets up the application. Main thread only, before [`CaLayer::new`].
pub fn app_init() {
    // SAFETY: no arguments; AppKit calls on the main thread (the caller's duty).
    unsafe { axc_app_init() }
}

/// The private remote-layer API's self-test (contract §17a): `CALayerHost` exists and keeps
/// a context id. A failure refuses remote-layer engines (`private_api_missing`).
pub fn remote_selftest() -> Result<(), String> {
    let mut err = [0 as c_char; 160];
    // SAFETY: the shim writes a NUL-terminated string of at most `len` bytes.
    let failed = unsafe { axc_remote_selftest(err.as_mut_ptr(), err.len()) };
    if failed == 0 {
        Ok(())
    } else {
        // SAFETY: NUL-terminated by snprintf.
        Err(unsafe { std::ffi::CStr::from_ptr(err.as_ptr()) }.to_string_lossy().into_owned())
    }
}

pub struct CaLayer {
    handle: *mut c_void,
    offscreen: bool,
    geometry: Geometry,
    committed: Vec<u64>,
    last_shown: u64,
    image: Option<Image>,
    /// Surfaces of frames that left the scene, by (channel, target, buffer): still in use
    /// until the render server lets go of them.
    surfaces: HashMap<(u64, u64, u32), std::sync::Arc<crate::buffers::Imported>>,
    /// The surfaces of the last committed scene.
    current: Vec<(u64, u64, u32)>,
    remote: Result<(), String>,
}

impl CaLayer {
    /// `offscreen`: CARenderer into a texture (headless). Otherwise an NSWindow: only on the
    /// main thread with NSApplication running.
    pub fn new(geometry: &Geometry, offscreen: bool) -> Option<CaLayer> {
        let scale = geometry.scale_120 as f64 / 120.0;
        // SAFETY: plain values in; a retained handle (or null) out.
        let handle = unsafe { axc_create(geometry.width, geometry.height, scale, offscreen as i32) };
        if handle.is_null() {
            return None;
        }
        Some(CaLayer {
            handle,
            offscreen,
            geometry: *geometry,
            committed: Vec::new(),
            last_shown: 0,
            image: None,
            surfaces: HashMap::new(),
            current: Vec::new(),
            remote: remote_selftest(),
        })
    }
}

impl CaLayer {
    /// Window mode: handles window events for up to `seconds`; false once the window closed.
    /// Main thread only.
    pub fn pump(&mut self, seconds: f64) -> bool {
        // SAFETY: a live handle, on the main thread (the caller's duty).
        self.offscreen || unsafe { axc_pump(self.handle, seconds) } != 0
    }
}

impl Drop for CaLayer {
    fn drop(&mut self) {
        // SAFETY: the handle came from axc_create and is dropped once.
        unsafe { axc_destroy(self.handle) };
    }
}

fn image(canvas: &Option<Canvas>) -> AxcImage {
    match canvas {
        Some(c) => AxcImage { pixels: c.pixels.as_ptr(), width: c.width, height: c.height },
        None => AxcImage { pixels: std::ptr::null(), width: 0, height: 0 },
    }
}

impl Backend for CaLayer {
    fn name(&self) -> &'static str {
        if self.offscreen {
            "calayer-offscreen"
        } else {
            "calayer-window"
        }
    }

    fn commit(&mut self, txn: u64, geometry: &Geometry, scene: &Scene) {
        self.geometry = *geometry;
        let chrome = Some(chrome_canvas(geometry, &scene.chrome));
        let cover = scene.cover.as_ref().map(|c| cover_canvas(geometry, c));
        let content = geometry.content();
        let surface = |f: &crate::scene::FrameRef| f.buffer.surface.raw();
        let mut s = AxcScene {
            txn,
            width: geometry.width,
            height: geometry.height,
            scale: geometry.scale_120 as f64 / 120.0,
            chrome: image(&chrome),
            chrome_height: geometry.chrome().height,
            cx: content.x,
            cy: content.y,
            cw: content.width,
            ch: content.height,
            content: std::ptr::null_mut(),
            content_w: 0,
            content_h: 0,
            popup: std::ptr::null_mut(),
            popup_x: 0,
            popup_y: 0,
            popup_w: 0,
            popup_h: 0,
            remote: if self.remote.is_ok() { scene.remote.unwrap_or(0) } else { 0 },
            remote_w: scene.remote_size.map_or(0, |s| s.0),
            remote_h: scene.remote_size.map_or(0, |s| s.1),
            cover: image(&cover),
        };
        self.current.clear();
        if let Some(frame) = &scene.content {
            s.content = surface(frame);
            (s.content_w, s.content_h) = frame.content;
            self.current.push((frame.channel, frame.target, frame.buffer_id));
            self.surfaces.insert((frame.channel, frame.target, frame.buffer_id), frame.buffer.clone());
        }
        if let Some((frame, x, y)) = &scene.popup {
            s.popup = surface(frame);
            (s.popup_w, s.popup_h) = frame.content;
            (s.popup_x, s.popup_y) = (*x, *y);
            self.current.push((frame.channel, frame.target, frame.buffer_id));
            self.surfaces.insert((frame.channel, frame.target, frame.buffer_id), frame.buffer.clone());
        }
        // SAFETY: every pointer in `s` lives until the call returns; the layer tree retains
        // the IOSurfaces it shows (and `self.surfaces` keeps them registered meanwhile).
        unsafe { axc_commit(self.handle, &s) };
        self.committed.push(txn);
    }

    fn poll(&mut self) -> Vec<Presented> {
        // Surfaces no scene shows and the render server let go of.
        let current = std::mem::take(&mut self.current);
        self.surfaces.retain(|key, b| {
            // SAFETY: a live IOSurfaceRef held by the Arc.
            current.contains(key) || unsafe { axc_in_use(b.surface.raw()) } != 0
        });
        self.current = current;
        if self.offscreen {
            if self.committed.is_empty() {
                return Vec::new();
            }
            let (pw, ph) = self.geometry.physical_size();
            let mut pixels = vec![0u32; pw as usize * ph as usize];
            // SAFETY: `pixels` holds pw*ph words.
            let shown = unsafe { axc_render(self.handle, pixels.as_mut_ptr(), pw, ph) };
            let at_ns = crate::now_ns();
            if shown == 0 {
                return Vec::new();
            }
            // The texture's first row is the bottom of the tree: flip to top-down.
            let row = pw as usize;
            let flipped: Vec<u32> = pixels.chunks_exact(row).rev().flatten().copied().collect();
            self.image = Some(Image { width: pw, height: ph, pixels: flipped });
            self.committed.retain(|t| *t > shown);
            return vec![Presented { txn: shown, at_ns }];
        }
        // SAFETY: a live handle.
        let shown = unsafe { axc_shown(self.handle) };
        if shown > self.last_shown {
            self.last_shown = shown;
            self.committed.retain(|t| *t > shown);
            return vec![Presented { txn: shown, at_ns: crate::now_ns() }];
        }
        Vec::new()
    }

    fn in_use(&self, channel: u64, target: u64, buffer_id: u32) -> bool {
        self.surfaces
            .get(&(channel, target, buffer_id))
            // SAFETY: a live IOSurfaceRef held by the Arc.
            .is_some_and(|b| unsafe { axc_in_use(b.surface.raw()) } != 0)
    }

    fn readback(&mut self) -> Option<Image> {
        self.image.clone()
    }

    fn reset(&mut self) {
        // SAFETY: a live handle.
        unsafe { axc_reset(self.handle) };
        self.committed.clear();
    }

    fn remote_layer(&self) -> Result<(), String> {
        self.remote.clone()
    }
}
