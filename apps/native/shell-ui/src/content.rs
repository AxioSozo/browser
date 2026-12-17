//! The engine's pixels in the GPUI window: two `native_compositor::Backend`s. The
//! compositor decides the scene (which frame, the cover, I3); these only show it.
//!
//! - [`MacView`] (macOS): a layer-hosting NSView that GPUI places as a `NativeView` beneath
//!   its Metal layer. Remote-layer hosts (the M1 WebKit host) show through a `CALayerHost`;
//!   frames hosts' IOSurfaces become layer contents. No copy, no GPUI redraw per engine
//!   frame (the bake-off's recommendation).
//! - [`Soft`] (Linux, and headless tests anywhere): the compositor's software composition
//!   of the content area into shell memory, drawn by GPUI as an image. It copies every
//!   frame; zero-copy dma-buf import into GPUI is not built (see README).
//!
//! The compositor's geometry keeps its 40 px chrome slot on top (its stand-in address
//! line); both backends show only the content rectangle below it. GPUI draws the real
//! chrome from the same navigation record.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use native_compositor::backend::{Backend, Presented};
use native_compositor::headless::SoftHeadless;
use native_compositor::scene::{Geometry, Image, Scene, CHROME_HEIGHT};

/// The compositor's geometry for a content area of `w`x`h` logical px.
pub fn geometry(w: u32, h: u32, scale_120: u32) -> Geometry {
    Geometry { width: w, height: h + CHROME_HEIGHT, scale_120 }
}

/// What the UI shows in the content area.
#[derive(Clone)]
pub enum Content {
    /// An NSView to attach as a `NativeView` (retained by [`MacView`] for its lifetime).
    #[cfg(target_os = "macos")]
    View(MacViewHandle),
    /// The latest composed content image.
    Image(Arc<SoftShared>),
}

// ---------------------------------------------------------------------------------------
// Software path

/// Shared between the compositor's backend and the UI.
#[derive(Default)]
pub struct SoftShared {
    /// Opt in per GPUI fixture. Production software windows remain single-pane.
    #[cfg(feature = "test-support")]
    pub test_split: std::sync::atomic::AtomicBool,
    #[cfg(all(test, target_os = "macos"))]
    pub sample: Mutex<Option<[u32; 19]>>,
    #[cfg(all(test, target_os = "macos", feature = "offline-gecko-reopen", debug_assertions))]
    pub sampled_content_size: Mutex<Option<(u32, u32)>>,
    /// (transaction, image of the content area), newest only.
    pub latest: Mutex<Option<(u64, Arc<Image>)>>,
    /// The newest transaction the UI has painted (set from GPUI's frame callback).
    pub painted: AtomicU64,
}

/// (transaction, the image transaction whose painting presents it).
type Shown = (u64, u64);

pub struct Soft {
    inner: SoftHeadless,
    shared: Arc<SoftShared>,
    /// (transaction, the image transaction whose painting presents it). A refresh whose
    /// pixels equal the latest image's reuses that image, so an idle page costs the UI no
    /// render; it is presented once those identical pixels are painted.
    committed: Vec<(u64, u64)>,
    /// What the last composed scene showed. A refresh with the same scene (the same frames,
    /// cover, chrome and geometry) composes nothing: the image of the last one is current.
    last: Option<String>,
}

impl Soft {
    pub fn new(geometry: &Geometry) -> (Soft, Arc<SoftShared>) {
        let shared = Arc::new(SoftShared::default());
        (Soft { inner: SoftHeadless::new(geometry), shared: shared.clone(), committed: Vec::new(), last: None }, shared)
    }
}

/// Everything a composition depends on: which frame (channel, target, frame id, buffer, size)
/// and popup it shows, the cover, the chrome, the geometry. Frames are immutable once sent
/// (a new paint is a new frame id), so equal signatures compose equal images.
fn scene_signature(geometry: &Geometry, scene: &Scene) -> String {
    let frame = |f: &native_compositor::scene::FrameRef| (f.channel, f.target, f.frame_id, f.buffer_id, f.content);
    format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        geometry,
        scene.content.as_ref().map(frame),
        scene.popup.as_ref().map(|(f, x, y)| (frame(f), *x, *y)),
        (scene.remote, scene.remote_size),
        scene.cover,
        scene.chrome
    )
}

fn same_pixels(a: &Image, b: &Image) -> bool {
    a.width == b.width && a.height == b.height && a.pixels == b.pixels
}

/// The content rows of a full compositor image (the chrome slot cut off).
fn crop_content(image: &Image, geometry: &Geometry) -> Image {
    let top = geometry.physical(CHROME_HEIGHT).min(image.height);
    let start = (top * image.width) as usize;
    Image { width: image.width, height: image.height - top, pixels: image.pixels[start..].to_vec() }
}

// SoftHeadless does not composite macOS IOSurfaces. Observe the actual selected
// frame while it is still owned by this transaction, never the white canvas.
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn sample_fixture_surface(
    surface: &native_surface::mach::Surface, content: (u32, u32), geometry: &Geometry,
) -> Option<[u32; 19]> {
    use std::{ffi::c_void, ptr::null_mut};
    #[link(name = "IOSurface", kind = "framework")]
    unsafe extern "C" {
        fn IOSurfaceLock(s: *mut c_void, flags: u32, seed: *mut u32) -> i32;
        fn IOSurfaceUnlock(s: *mut c_void, flags: u32, seed: *mut u32) -> i32;
        fn IOSurfaceGetBaseAddress(s: *mut c_void) -> *const u8;
    }
    // Two distant header pixels, the drag target and the page background
    // of fixtures::page in window points. Read a single frame.
    // Then sample the live fixture's RGB, page, parity and eight counter bits, then marker and focus.
    let points = [
        (600, 48), (535, 16), (46, 110), (12, 144),
        (20, 20), (60, 20), (100, 20), (140, 20), (180, 20),
        (20, 60), (60, 60), (100, 60), (140, 60), (180, 60), (220, 60), (260, 60), (300, 60),
        (220, 20), (260, 20),
    ].map(|(x, y)| (geometry.physical(x) as usize, geometry.physical(y) as usize));
    let stride = surface.bytes_per_row();
    for &(x, y) in &points {
        if content.0 as usize <= x || content.1 as usize <= y
            || surface.width() as usize <= x || surface.height() as usize <= y
            || stride < (x + 1) * 4 || stride.checked_mul(y + 1).is_none_or(|end| end > surface.alloc_size()) {
            return None;
        }
    }
    let raw = surface.raw();
    // SAFETY: the live imported AR24 surface is read-locked and bounds checked above.
    unsafe {
        if IOSurfaceLock(raw, 1, null_mut()) != 0 { return None; }
        let base = IOSurfaceGetBaseAddress(raw);
        let pixels = (!base.is_null()).then(|| {
            points.map(|(x, y)| base.add(y * stride + x * 4).cast::<u32>().read_unaligned() & 0xffffff)
        });
        IOSurfaceUnlock(raw, 1, null_mut());
        pixels
    }
}

impl Backend for Soft {
    fn name(&self) -> &'static str {
        "gpui-soft"
    }

    #[cfg(feature = "test-support")]
    fn supports_split(&self) -> bool {
        self.shared.test_split.load(Ordering::Relaxed)
    }

    /// Publish both synthetic panes as one image, with the same paint fence as a single page.
    #[cfg(feature = "test-support")]
    fn commit_split(&mut self, txn: u64, left: (Geometry, &Scene), right: (Geometry, &Scene), origin: (u32, u32)) {
        let render = |(g, scene): (Geometry, &Scene)| {
            let mut canvas = SoftHeadless::new(&g);
            canvas.commit(txn, &g, scene);
            crop_content(&canvas.readback().unwrap(), &g)
        };
        let (x, y) = (left.0.physical(origin.0), left.0.physical(origin.1));
        let (a, b) = (render(left), render(right));
        let (width, height) = (a.width.max(x + b.width), a.height.max(y + b.height));
        let mut pixels = vec![0xff808080; (width * height) as usize];
        for (pane, x, y) in [(&a, 0, 0), (&b, x, y)] {
            for (i, row) in pane.pixels.chunks_exact(pane.width as usize).enumerate() {
                let start = (y as usize + i) * width as usize + x as usize;
                pixels[start..start + row.len()].copy_from_slice(row);
            }
        }
        self.last = None;
        *self.shared.latest.lock().unwrap() = Some((txn, Arc::new(Image { width, height, pixels })));
        self.committed.push((txn, txn));
    }

    fn commit(&mut self, txn: u64, geometry: &Geometry, scene: &Scene) {
        let signature = scene_signature(geometry, scene);
        if self.last.as_ref() == Some(&signature) {
            let latest = self.shared.latest.lock().unwrap().as_ref().map(|(t, _)| *t);
            if let Some(shows) = latest {
                self.committed.push((txn, shows));
                return;
            }
        }
        self.last = Some(signature);
        #[cfg(all(test, target_os = "macos", feature = "offline-gecko-reopen", debug_assertions))]
        { *self.shared.sampled_content_size.lock().unwrap() = scene.content.as_ref().map(|frame| frame.content); }
        #[cfg(all(test, target_os = "macos"))]
        { *self.shared.sample.lock().unwrap() = scene.content.as_ref().and_then(|frame| {
            sample_fixture_surface(&frame.buffer.surface, frame.content, geometry)
        }); }
        self.inner.commit(txn, geometry, scene);
        // The composition is synchronous; drain its own "presented" now, ours comes from GPUI.
        let _ = self.inner.poll();
        let mut shows = txn;
        if let Some(full) = self.inner.readback() {
            let content = crop_content(&full, geometry);
            let mut latest = self.shared.latest.lock().unwrap();
            match latest.as_ref() {
                Some((same, image)) if same_pixels(image, &content) => shows = *same,
                _ => *latest = Some((txn, Arc::new(content))),
            }
        }
        self.committed.push((txn, shows));
    }

    /// Presented only once GPUI painted the image of that transaction (or a later one).
    fn poll(&mut self) -> Vec<Presented> {
        let painted = self.shared.painted.load(Ordering::Acquire);
        let at_ns = native_compositor::now_ns();
        let (done, pending): (Vec<Shown>, Vec<Shown>) = self.committed.iter().partition(|(_, shows)| *shows <= painted);
        self.committed = pending;
        done.into_iter().map(|(txn, _)| Presented { txn, at_ns }).collect()
    }

    fn in_use(&self, _channel: u64, _target: u64, _buffer_id: u32) -> bool {
        false // the canvas holds a copy
    }

    fn readback(&mut self) -> Option<Image> {
        self.shared.latest.lock().unwrap().as_ref().map(|(_, i)| (**i).clone())
    }

    fn reset(&mut self) {
        self.last = None;
        self.inner.reset();
        self.committed.clear();
        *self.shared.latest.lock().unwrap() = None;
    }
}

// ---------------------------------------------------------------------------------------
// macOS view

#[cfg(target_os = "macos")]
pub use mac::*;

#[cfg(target_os = "macos")]
mod mac {
    use std::collections::HashMap;
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::sync::Arc;

    use native_compositor::backend::{Backend, Presented};
    use native_compositor::buffers::Imported;
    use native_compositor::input::Route;
    use native_engine::channel::Wake;
    use native_compositor::scene::{Geometry, Image, Scene};
    use native_compositor::soft::{cover_canvas, Canvas};

    #[repr(C)]
    struct AxcvImage {
        pixels: *const u32,
        width: u32,
        height: u32,
    }

    #[repr(C)]
    struct AxcvScene {
        txn: u64,
        cw: u32,
        ch: u32,
        scale: f64,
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
        cover: AxcvImage,
    }

    /// content_view.m `AxcvEvent`.
    #[repr(C)]
    pub struct AxcvEvent {
        kind: u32,
        code: u32,
        modifiers: u32,
        button: u32,
        clicks: u32,
        sel_start: u32,
        sel_end: u32,
        repeat: u32,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        precise: u32,
        /// Wheel: the wire's `Phase` of the gesture and of its momentum (0 none).
        phase: u32,
        momentum: u32,
        text: *const c_char,
    }

    pub type Sink = extern "C" fn(*mut c_void, *const AxcvEvent);

    unsafe extern "C" {
        fn axcv_create() -> *mut c_void;
        fn axcv_release(handle: *mut c_void);
        fn axcv_set_sink(handle: *mut c_void, sink: Sink, ctx: *mut c_void);
        fn axcv_set_label(handle: *mut c_void, label: *const c_char);
        fn axcv_clip_radius(handle: *mut c_void) -> f64;
        fn axcv_lab_shot(handle: *mut c_void, path: *const c_char);
        fn axcv_drive(handle: *mut c_void, step: i32);
        fn axcv_focus_pane(handle: *mut c_void, side: u32);
        fn axcv_set_style(handle: *mut c_void, rgb: u32, edge: u32, radius: f64, covered: i32);
        fn axcv_set_window_buttons_hidden(handle: *mut c_void, hidden: i32);
        fn axcv_reduce_motion() -> i32;
        fn axcv_remote_available() -> i32;
        fn axcv_commit(handle: *mut c_void, scene: *const AxcvScene, right: *const AxcvScene, x: u32, y: u32);
        fn axcv_shown(handle: *mut c_void) -> u64;
        fn axcv_ticks(handle: *mut c_void) -> u64;
        fn axcv_in_use(surface: *mut c_void) -> i32;
        fn axcv_reset(handle: *mut c_void);
        fn axcv_max_fps() -> i32;
        fn axcv_state(handle: *mut c_void) -> u32;
        fn axcv_screen_origin(handle: *mut c_void, x: *mut f64, y: *mut f64, display: *mut u32) -> i32;
        fn axcv_set_secure(handle: *mut c_void, on: i32);
        fn axcv_secure(handle: *mut c_void) -> i32;
        fn axcv_set_text_input(handle: *mut c_void, mode: u32, x: f64, y: f64, w: f64, h: f64, composing: i32);
        fn axcv_end_composition(handle: *mut c_void) -> i32;
        fn axcv_forget_presses(handle: *mut c_void);
        // The view's own rule for Ctrl-Cmd-Space; Rust calls it only in the tests.
        #[cfg(test)]
        fn axcv_opens_character_palette(key_code: u16, flags: u64, text_mode: u32) -> i32;
        #[cfg(test)]
        fn axcv_page_has_keyboard(first_responder: i32, key_window: i32, palette: i32, app_active: i32) -> i32;
    }

    /// A page-bound input event from the content view, stamped with what the window showed
    /// when it arrived (the tab and document it was aimed at, §17a.1).
    #[derive(Clone, Debug, PartialEq)]
    pub struct ViewEvent {
        /// 1 key down, 2 key up, 3 pointer down, 4 pointer up, 5 pointer move, 6 wheel,
        /// 7 composition, 8 commit, 9 composition finished, 10 composition cancelled. (11,
        /// the view's focus or the app's activation changed, only wakes the refresh loop,
        /// and 13, the view ended a composition, are never queued; 12, a key press went to
        /// the input method, is queued as the user's new input: see [`Composition`].)
        pub kind: u32,
        pub mac_code: u32,
        pub modifiers: u32,
        /// 1 left, 2 middle, 3 right (pointer).
        pub button: u32,
        pub clicks: u32,
        pub selection: (u32, u32),
        pub repeat: bool,
        pub text: String,
        /// Content-relative logical px.
        pub x: f64,
        pub y: f64,
        /// Wheel deltas in logical px, or AppKit magnification delta in dx (kind 14).
        pub dx: f64,
        pub dy: f64,
        pub precise: bool,
        /// Wheel: the wire's `Phase` of the gesture and of its momentum (0 none: a notch).
        pub phase: u8,
        pub momentum: u8,
        /// What the window showed when the event arrived; `None`: nothing could take input.
        pub route: Option<Route>,
    }

    impl ViewEvent {
        /// The user's new input to the input method (kind 12), with no content.
        fn marker(route: Option<Route>) -> ViewEvent {
            ViewEvent {
                kind: 12,
                mac_code: 0,
                modifiers: 0,
                button: 0,
                clicks: 0,
                selection: (0, 0),
                repeat: false,
                text: String::new(),
                x: 0.0,
                y: 0.0,
                dx: 0.0,
                dy: 0.0,
                precise: false,
                phase: 0,
                momentum: 0,
                route,
            }
        }
    }

    static EVENTS: std::sync::Mutex<Vec<ViewEvent>> = std::sync::Mutex::new(Vec::new());
    /// What the window shows now (the engine sets it after every refresh and clears it when
    /// the user switches tabs): events are stamped with it when AppKit delivers them, so one
    /// that waits in the queue across a switch is routed against the tab it was aimed at.
    static ROUTE: std::sync::Mutex<Option<Route>> = std::sync::Mutex::new(None);

    /// The input method's composition, as the sink sees it (§17a.1 item 3: a composition is
    /// one input, aimed at one document).
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Composition {
        /// In progress, begun on this route: its later steps (more marked text, the commit,
        /// the end) are stamped with it, not with what the window shows when they arrive.
        Open(Option<Route>),
        /// Ended by the shell (a route change, the page losing the keyboard; the page got
        /// IME_FINISH) at `at`. Every step the input method still sends is dropped until the
        /// user's next key or button press: marked text (kind 7: the input method going on
        /// with it, or answering a held key's repeat) with no time limit, and the commit,
        /// finish or cancel of marked text dropped so (`ghost`). One fallback, for a commit
        /// with no marked text before it and no key of its own (the emoji picker, an accent
        /// chosen with the mouse): [`ENDED_FOR`] after the end it is the user's new input.
        Ended { at: std::time::Instant, ghost: bool },
    }

    /// How long after a composition was ended a commit with no marked text before it (and
    /// no press since) is still taken as a late step of it. The input method's own late
    /// steps come within milliseconds.
    pub const ENDED_FOR: std::time::Duration = std::time::Duration::from_secs(1);

    static COMPOSITION: std::sync::Mutex<Option<Composition>> = std::sync::Mutex::new(None);

    /// Ends the open composition, if any (see [`Composition::Ended`]). `true`: there was one.
    fn end_open_composition() -> bool {
        let Ok(mut c) = COMPOSITION.lock() else { return false };
        let open = matches!(*c, Some(Composition::Open(_)));
        if open {
            *c = Some(Composition::Ended { at: std::time::Instant::now(), ghost: false });
        }
        open
    }

    /// Rung when the view queues an event or its focus or the app's activation changes: the
    /// refresh loop sleeps on it with the hosts' wakers (an idle window does not poll).
    static WAKE: std::sync::OnceLock<Arc<Wake>> = std::sync::OnceLock::new();

    pub fn view_waker() -> Arc<Wake> {
        WAKE.get_or_init(|| Arc::new(Wake::default())).clone()
    }

    /// What the window shows now. `true`: it changed while a composition was open, which
    /// is now ended in the shell (the caller clears the view's marked text with
    /// [`end_composition`]; the compositor ends it on the page it began on).
    pub fn set_route(route: Option<Route>) -> bool {
        let changed = ROUTE.lock().map(|mut r| std::mem::replace(&mut *r, route) != route).unwrap_or(false);
        changed && end_open_composition()
    }

    /// What the window shows now, as the view's events are stamped.
    pub fn shown_route() -> Option<Route> {
        ROUTE.lock().ok().and_then(|r| *r)
    }

    /// The route changed: a key the input method got the press of on the old route is no
    /// longer the input method's; its repeats go as keys (and are dropped as repeats whose
    /// press the page did not get, `unmatched_repeat`).
    pub fn forget_presses(view: &MacViewHandle) {
        // SAFETY: a live view, main thread.
        unsafe { axcv_forget_presses(view.ns_view()) }
    }

    /// Ends the composition in the shell (its late steps are dropped from now on), drops the
    /// view's marked text and tells the input method to forget it, so nothing of it is
    /// continued: not on another tab after a switch, not on the same page after the UI had
    /// the keyboard. `true`: the view had marked text.
    pub fn end_composition(view: &MacViewHandle) -> bool {
        end_open_composition();
        // SAFETY: a live view, main thread.
        unsafe { axcv_end_composition(view.ns_view()) != 0 }
    }

    extern "C" fn sink(_ctx: *mut c_void, e: *const AxcvEvent) {
        if e.is_null() {
            return;
        }
        // SAFETY: valid for this call (content_view.m passes a stack struct).
        let e = unsafe { &*e };
        // SAFETY: a NUL-terminated UTF-8 string from NSString, valid for this call.
        let text = if e.text.is_null() { String::new() } else { unsafe { CStr::from_ptr(e.text) }.to_string_lossy().into() };
        if e.kind == 11 {
            view_waker().notify();
            return;
        }
        if e.kind == 13 {
            end_open_composition();
            return;
        }
        let mut route = ROUTE.lock().ok().and_then(|r| *r);
        let Ok(mut c) = COMPOSITION.lock() else { return };
        // The user's own new input: what the input method sends from now on is not a late
        // step of a composition the shell ended. A press the input method takes (kind 12)
        // goes on to the engine as the compositor's word of it (`note_new_input`).
        let new_input = e.kind == 12 || (e.kind == 1 && e.repeat == 0) || e.kind == 3;
        if new_input && matches!(*c, Some(Composition::Ended { .. })) {
            *c = None;
        }
        let mut new_by_fallback = false;
        if (7..=10).contains(&e.kind) {
            if let Some(Composition::Ended { at, ghost }) = *c {
                match e.kind {
                    7 if !text.is_empty() => {
                        *c = Some(Composition::Ended { at, ghost: true });
                        return;
                    }
                    8 if !ghost && at.elapsed() >= ENDED_FOR => {
                        *c = None;
                        new_by_fallback = true;
                    }
                    _ => {
                        *c = Some(Composition::Ended { at, ghost: false });
                        return;
                    }
                }
            }
            match *c {
                Some(Composition::Ended { .. }) => return,
                Some(Composition::Open(began)) => route = began,
                // A composition begins; a commit without one (the emoji picker, dictation)
                // is an input of its own.
                None if e.kind == 7 && !text.is_empty() => *c = Some(Composition::Open(route)),
                None => {}
            }
            // A composition ends with its commit, finish or cancel (and an empty one).
            if e.kind != 7 || text.is_empty() {
                *c = None;
            }
        }
        drop(c);
        if let Ok(mut q) = EVENTS.lock() {
            if new_by_fallback && q.len() < 1024 {
                q.push(ViewEvent::marker(route));
            }
            // Pointer moves are latest-state: a queue full of them keeps only the newest.
            if e.kind == 5 && q.last().is_some_and(|l| l.kind == 5 && l.route == route) {
                q.pop();
            }
            if q.len() < 1024 {
                q.push(ViewEvent {
                    kind: e.kind,
                    mac_code: e.code,
                    modifiers: e.modifiers,
                    button: e.button,
                    clicks: e.clicks,
                    selection: (e.sel_start, e.sel_end),
                    repeat: e.repeat != 0,
                    text,
                    x: e.x,
                    y: e.y,
                    dx: e.dx,
                    dy: e.dy,
                    precise: e.precise != 0,
                    phase: e.phase.min(6) as u8,
                    momentum: e.momentum.min(6) as u8,
                    route,
                });
            }
        }
        view_waker().notify();
    }

    /// What the view knows of focus: (the page has keyboard focus in the key window, the app
    /// is active).
    pub fn view_state(view: &MacViewHandle) -> (bool, bool) {
        // SAFETY: a live view, main thread.
        let bits = unsafe { axcv_state(view.ns_view()) };
        (bits & 1 != 0, bits & 2 != 0)
    }

    /// The content's top left on screen (AppKit global, y up) and its display.
    pub fn screen_origin(view: &MacViewHandle) -> Option<(f64, f64, u32)> {
        let (mut x, mut y, mut display) = (0.0, 0.0, 0);
        // SAFETY: a live view, main thread; out-pointers to locals.
        (unsafe { axcv_screen_origin(view.ns_view(), &mut x, &mut y, &mut display) } != 0).then_some((x, y, display))
    }

    pub fn set_secure(view: &MacViewHandle, on: bool) {
        // SAFETY: a live view, main thread.
        unsafe { axcv_set_secure(view.ns_view(), on as i32) }
    }

    pub fn secure(view: &MacViewHandle) -> bool {
        // SAFETY: a live view.
        unsafe { axcv_secure(view.ns_view()) != 0 }
    }

    /// The page's focused field for the input method: mode (wire `TextMode` as u8), caret.
    pub fn set_text_input(view: &MacViewHandle, mode: u8, caret: (f64, f64, f64, f64), composing: bool) {
        // SAFETY: a live view, main thread.
        unsafe { axcv_set_text_input(view.ns_view(), mode as u32, caret.0, caret.1, caret.2, caret.3, composing as i32) }
    }

    /// Page-bound events since the last call (AppKit calls the sink outside GPUI's borrow;
    /// the engine's tick routes them).
    pub fn take_view_events() -> Vec<ViewEvent> {
        EVENTS.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
    }

    /// Review M2.5 findings 1 and 6, the view's half (no window: the sink is called as
    /// content_view.m calls it). One test: the queue, the route and the composition are
    /// process-wide.
    #[cfg(test)]
    mod view_tests {
        use super::*;
        use native_shell::TabId;

        fn event(kind: u32, text: &CStr) -> AxcvEvent {
            AxcvEvent {
                kind,
                code: 0,
                modifiers: 0,
                button: 0,
                clicks: 0,
                sel_start: 0,
                sel_end: 0,
                repeat: 0,
                x: 0.0,
                y: 0.0,
                dx: 0.0,
                dy: 0.0,
                precise: 0,
                phase: 0,
                momentum: 0,
                text: text.as_ptr(),
            }
        }

        /// Hands-on test, 12 Dec: Ctrl-Cmd-Space in a page field opened no emoji picker.
        /// The view opens it for a text field only; elsewhere the key stays the page's.
        #[test]
        fn ctrl_cmd_space_opens_the_picker_only_for_a_text_field() {
            const SHIFT: u64 = 1 << 17;
            const CTRL: u64 = 1 << 18;
            const OPT: u64 = 1 << 19;
            const CMD: u64 = 1 << 20;
            const CAPS: u64 = 1 << 16;
            let opens = |code, flags, mode| unsafe { axcv_opens_character_palette(code, flags, mode) } == 1;
            assert!(opens(49, CTRL | CMD, 1), "text field");
            assert!(opens(49, CTRL | CMD | CAPS, 1), "Caps Lock does not matter");
            assert!(!opens(49, CTRL | CMD, 2), "password field: no picker");
            assert!(!opens(49, CTRL | CMD, 0), "no field: the key is the page's");
            assert!(!opens(49, CMD, 1), "Cmd-Space is Spotlight's, not this");
            assert!(!opens(49, CTRL | CMD | SHIFT, 1));
            assert!(!opens(49, CTRL | CMD | OPT, 1));
            assert!(!opens(0, CTRL | CMD, 1), "another key");
        }

        /// The picker takes key status from the window while it is open; the page keeps the
        /// keyboard then, so the pick is not dropped (`page_not_focused`, on-screen run of
        /// 13 Dec), but only if this view opened it and the app is still active.
        #[test]
        fn the_page_keeps_the_keyboard_while_its_character_picker_is_open() {
            let has = |first, key, palette, active| unsafe { axcv_page_has_keyboard(first, key, palette, active) } == 1;
            assert!(has(1, 1, 0, 1), "first responder in the key window");
            assert!(!has(1, 0, 0, 1), "another window is key");
            assert!(has(1, 0, 1, 1), "the picker this view opened is key");
            assert!(!has(1, 0, 1, 0), "the app was left with the picker open");
            assert!(!has(0, 1, 0, 1), "the UI has the keyboard");
            assert!(!has(0, 0, 1, 1), "the view resigned while the picker was open");
        }

        /// The queue, the route and the composition are process-wide: one test at a time.
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

        #[test]
        fn a_composition_keeps_its_route_and_queued_input_wakes_the_loop() {
            let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            *COMPOSITION.lock().unwrap() = None;
            let a = Route { tab: TabId(1), target: 1, generation: 1 };
            let b = Route { tab: TabId(2), target: 2, generation: 1 };
            set_route(Some(a));
            take_view_events();
            sink(std::ptr::null_mut(), &event(7, c"niho"));
            // The switch: the route changes while the composition is open; it is ended.
            assert!(set_route(Some(b)), "the route change ends the open composition");
            // What the input method still sends for it (from discardMarkedText, or queued)
            // is dropped, whatever the window shows now (recheck finding 3).
            sink(std::ptr::null_mut(), &event(8, c"nihon"));
            sink(std::ptr::null_mut(), &event(7, c"nihon"));
            sink(std::ptr::null_mut(), &event(9, c""));
            // The user's next key press (to the input method, kind 12) begins new input: a
            // fresh composition on B is B's.
            sink(std::ptr::null_mut(), &event(12, c""));
            sink(std::ptr::null_mut(), &event(7, c"ka"));
            // The window shows nothing that takes input (a switch began): that ends it too.
            assert!(set_route(None));
            sink(std::ptr::null_mut(), &event(8, c"ka"));
            // A step of an ended composition more than ENDED_FOR later, with no key of its own
            // (the emoji picker's commit), is the user's again.
            set_route(Some(b));
            std::thread::sleep(ENDED_FOR + std::time::Duration::from_millis(50));
            sink(std::ptr::null_mut(), &event(8, c"x"));
            // A composition the view itself ended (kind 13: it resigned first responder, the
            // UI took the keyboard; recheck finding 5) is not continued on the same route.
            sink(std::ptr::null_mut(), &event(7, c"ni"));
            sink(std::ptr::null_mut(), &event(13, c""));
            sink(std::ptr::null_mut(), &event(7, c"nih"));
            sink(std::ptr::null_mut(), &event(8, c"nihon"));
            let routes: Vec<_> = take_view_events().into_iter().map(|e| (e.kind, e.text, e.route)).collect();
            assert_eq!(
                routes,
                vec![
                    (7, "niho".into(), Some(a)),
                    // The press (kind 12) goes on as the compositor's word of new input.
                    (12, "".into(), Some(b)),
                    (7, "ka".into(), Some(b)),
                    // The fallback commit is new input too.
                    (12, "".into(), Some(b)),
                    (8, "x".into(), Some(b)),
                    (7, "ni".into(), Some(b)),
                ]
            );
            // Finding 6: queuing an event (or a focus change, kind 11) wakes the refresh loop.
            let wake = view_waker();
            let mut samples = vec![];
            for kind in [1u32, 11] {
                for _ in 0..50 {
                    let seen = wake.count();
                    let (tx, rx) = std::sync::mpsc::channel();
                    let waiter = std::thread::spawn({
                        let wake = wake.clone();
                        move || {
                            tx.send(()).unwrap();
                            wake.wait(seen, std::time::Duration::from_secs(2));
                            std::time::Instant::now()
                        }
                    });
                    rx.recv().unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    let at = std::time::Instant::now();
                    sink(std::ptr::null_mut(), &event(kind, c""));
                    let woke = waiter.join().unwrap();
                    samples.push(woke.saturating_duration_since(at).as_secs_f64() * 1000.0);
                }
            }
            take_view_events();
            samples.sort_by(|x, y| x.total_cmp(y));
            let (median, max) = (samples[samples.len() / 2], samples[samples.len() - 1]);
            eprintln!("VIEW_WAKE {{\"samples\": {}, \"median_ms\": {median:.3}, \"max_ms\": {max:.3}}}", samples.len());
            assert!(max < 100.0, "a queued event woke the loop after {max} ms");
        }

        #[link(name = "objc")]
        unsafe extern "C" {
            fn objc_msgSend();
            fn objc_getClass(name: *const c_char) -> *mut c_void;
            fn sel_registerName(name: *const c_char) -> *mut c_void;
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventCreateScrollWheelEvent2(source: *const c_void, units: u32, count: u32, y: i32, x: i32, z: i32) -> *mut c_void;
            fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
        }
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFRelease(cf: *const c_void);
        }

        #[repr(C)]
        #[derive(Clone, Copy)]
        struct NsRange {
            location: usize,
            length: usize,
        }

        type Id = *mut c_void;

        /// Sends a selector to the view as AppKit does (no window, nothing posted to the
        /// window system, no input method).
        struct Objc;
        impl Objc {
            fn sel(name: &CStr) -> Id {
                // SAFETY: a NUL-terminated selector name.
                unsafe { sel_registerName(name.as_ptr()) }
            }
            fn string(text: &CStr) -> Id {
                // SAFETY: +[NSString stringWithUTF8String:] with a valid C string.
                unsafe {
                    let send: extern "C" fn(Id, Id, *const c_char) -> Id = std::mem::transmute(objc_msgSend as *const ());
                    send(objc_getClass(c"NSString".as_ptr()), Self::sel(c"stringWithUTF8String:"), text.as_ptr())
                }
            }
            fn set_marked(view: Id, text: &CStr) {
                let none = NsRange { location: usize::MAX >> 1, length: 0 };
                let at = NsRange { location: text.to_bytes().len(), length: 0 };
                // SAFETY: -[NSTextInputClient setMarkedText:selectedRange:replacementRange:].
                unsafe {
                    let send: extern "C" fn(Id, Id, Id, NsRange, NsRange) = std::mem::transmute(objc_msgSend as *const ());
                    send(view, Self::sel(c"setMarkedText:selectedRange:replacementRange:"), Self::string(text), at, none)
                }
            }
            fn insert(view: Id, text: &CStr) {
                let none = NsRange { location: usize::MAX >> 1, length: 0 };
                // SAFETY: -[NSTextInputClient insertText:replacementRange:].
                unsafe {
                    let send: extern "C" fn(Id, Id, Id, NsRange) = std::mem::transmute(objc_msgSend as *const ());
                    send(view, Self::sel(c"insertText:replacementRange:"), Self::string(text), none)
                }
            }
            fn yes(view: Id, selector: &CStr) -> bool {
                // SAFETY: a BOOL method without arguments.
                unsafe {
                    let send: extern "C" fn(Id, Id) -> bool = std::mem::transmute(objc_msgSend as *const ());
                    send(view, Self::sel(selector))
                }
            }
            /// A trackpad scroll event: CoreGraphics' scroll and momentum phase fields.
            fn scroll(view: Id, dy: i32, phase: i64, momentum: i64) {
                // SAFETY: a CGEvent made and released here; +[NSEvent eventWithCGEvent:] and
                // -[NSView scrollWheel:].
                unsafe {
                    let cg = CGEventCreateScrollWheelEvent2(std::ptr::null(), 0, 1, dy, 0, 0);
                    CGEventSetIntegerValueField(cg, 88, 1); // kCGScrollWheelEventIsContinuous
                    CGEventSetIntegerValueField(cg, 99, phase); // kCGScrollWheelEventScrollPhase
                    CGEventSetIntegerValueField(cg, 123, momentum); // kCGScrollWheelEventMomentumPhase
                    let from: extern "C" fn(Id, Id, *mut c_void) -> Id = std::mem::transmute(objc_msgSend as *const ());
                    let event = from(objc_getClass(c"NSEvent".as_ptr()), Self::sel(c"eventWithCGEvent:"), cg);
                    let send: extern "C" fn(Id, Id, Id) = std::mem::transmute(objc_msgSend as *const ());
                    send(view, Self::sel(c"scrollWheel:"), event);
                    CFRelease(cg);
                }
            }
        }

        /// Recheck findings 4 and 5, the content view itself (content_view.m, called as
        /// AppKit calls it): a trackpad scroll's phases reach the engine (the compositor
        /// ends a gesture on its own page and drops the rest after a switch), and the view
        /// losing first responder (the UI takes the keyboard) drops its marked text, so the
        /// input method's next step of that composition goes nowhere.
        #[test]
        fn the_view_sends_scroll_phases_and_ends_a_composition_when_it_loses_the_keyboard() {
            let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            *COMPOSITION.lock().unwrap() = None;
            let a = Route { tab: TabId(1), target: 1, generation: 1 };
            set_route(Some(a));
            // SAFETY: a view made, used and released here.
            let view = unsafe { axcv_create() };
            assert!(!view.is_null());
            // SAFETY: a live view; `sink` lives for the process.
            unsafe { axcv_set_sink(view, sink, std::ptr::null_mut()) };
            take_view_events();
            // CoreGraphics: scroll phase 1 began, 2 changed, 4 ended; momentum 1 begin, 3 end.
            Objc::scroll(view, 10, 1, 0);
            Objc::scroll(view, 10, 2, 0);
            Objc::scroll(view, 0, 4, 0);
            Objc::scroll(view, 8, 0, 1);
            Objc::scroll(view, 0, 0, 3);
            let phases: Vec<_> = take_view_events().into_iter().map(|e| (e.kind, e.phase, e.momentum)).collect();
            eprintln!("VIEW_WHEEL {phases:?}");
            // The wire's Phase: 2 began, 3 changed, 5 ended.
            assert_eq!(phases, vec![(6, 2, 0), (6, 3, 0), (6, 5, 0), (6, 0, 2), (6, 0, 5)]);

            Objc::set_marked(view, c"niho");
            assert!(Objc::yes(view, c"hasMarkedText"));
            assert!(Objc::yes(view, c"resignFirstResponder"), "a view in no window resigns");
            let marked_after = Objc::yes(view, c"hasMarkedText");
            // The input method goes on with the same composition (its late steps).
            Objc::set_marked(view, c"nihon");
            Objc::insert(view, c"nihon");
            let after: Vec<_> = take_view_events().into_iter().map(|e| (e.kind, e.text, e.route)).collect();
            eprintln!("VIEW_FOCUS {{\"marked_after_resign\": {marked_after}, \"events\": \"{after:?}\"}}");
            assert!(!marked_after, "the view kept its marked text after losing the keyboard");
            assert_eq!(after, vec![(7, "niho".into(), Some(a))], "only the step before the UI took the keyboard");
            // SAFETY: the +1 reference from axcv_create.
            unsafe { axcv_release(view) };
            set_route(None);
        }

        // ---- the recheck 2 probes (m2-remote-layer-input-recheck2), kept as tests (fix round 3) ----

        /// Recheck 2 finding 2, the view's half (the sink is called as content_view.m calls
        /// it; no input method runs). A key the input method takes is held on A (Japanese:
        /// "a" held gives あ, ああ, ...). `keyDown:` sends kind 12 only for the press, hands
        /// every repeat to the input context too, and the input method answers each with
        /// marked text (kind 7). After a switch to B the key is still down.
        #[test]
        fn r_recheck2_view_a_held_keys_repeat_through_the_input_method_after_a_switch() {
            let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            *COMPOSITION.lock().unwrap() = None;
            let a = Route { tab: TabId(1), target: 1, generation: 1 };
            let b = Route { tab: TabId(2), target: 2, generation: 1 };
            set_route(Some(a));
            take_view_events();
            sink(std::ptr::null_mut(), &event(12, c"")); // the press
            sink(std::ptr::null_mut(), &event(7, c"a"));
            sink(std::ptr::null_mut(), &event(7, c"aa")); // its first repeat, still on A
            assert!(set_route(Some(b)), "the switch ends the composition");
            let on_a = take_view_events().len();
            // 30 repeats a second for 1.6 s; the input method starts over after
            // discardMarkedText ("a", "aa", ...). No kind 12: none of them is a press.
            let started = std::time::Instant::now();
            let mut text = String::new();
            let mut first = None;
            let mut sent = 0;
            while started.elapsed() < std::time::Duration::from_millis(1600) {
                text.push('a');
                let c = std::ffi::CString::new(text.clone()).unwrap();
                sink(std::ptr::null_mut(), &event(7, &c));
                sent += 1;
                let got = EVENTS.lock().unwrap().len();
                if first.is_none() && got > 0 {
                    first = Some(started.elapsed().as_millis());
                }
                std::thread::sleep(std::time::Duration::from_millis(33));
            }
            // The key is released; the input method commits what it has.
            let c = std::ffi::CString::new(text.clone()).unwrap();
            sink(std::ptr::null_mut(), &event(8, &c));
            let after: Vec<_> = take_view_events().into_iter().map(|e| (e.kind, e.text.chars().count(), e.route)).collect();
            let for_b = after.iter().filter(|e| e.2 == Some(b)).count();
            eprintln!(
                "RC2 {{\"test\": \"view_ime_repeat_after_switch\", \"steps_on_a\": {on_a}, \"repeats_after_switch\": {sent}, \"stamped_for_b\": {for_b}, \"first_for_b_ms\": {first:?}, \"last\": \"{:?}\"}}",
                after.last()
            );
            set_route(None);
            *COMPOSITION.lock().unwrap() = None;
            assert_eq!(for_b, 0, "the repeats of a key held on A became a composition on B after {first:?} ms");
        }

        /// Recheck 2, fix 3: input with no key press of its own inside the 1 s window on the
        /// same page (the UI had the keyboard for a moment). Printed: what is lost.
        #[test]
        fn r_recheck2_view_input_without_a_key_inside_the_window() {
            let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            *COMPOSITION.lock().unwrap() = None;
            let a = Route { tab: TabId(1), target: 1, generation: 1 };
            set_route(Some(a));
            take_view_events();
            let mut rows = Vec::new();
            for (what, wait_ms, steps) in [
                ("dictation goes on (marked text, then its commit)", 300u64, vec![(7, c"hello"), (7, c"hello wor"), (8, c"hello world")]),
                ("a candidate or accent picked with the mouse (commit only)", 300, vec![(8, c"\u{e9}")]),
                ("the same after 1.05 s", 1050, vec![(8, c"\u{e9}")]),
                ("a press first (kind 12), then a new composition", 50, vec![(12, c""), (7, c"ka"), (8, c"ka")]),
            ] {
                sink(std::ptr::null_mut(), &event(12, c""));
                sink(std::ptr::null_mut(), &event(7, c"ni"));
                sink(std::ptr::null_mut(), &event(13, c"")); // the view resigned first responder (Cmd-L)
                take_view_events();
                std::thread::sleep(std::time::Duration::from_millis(wait_ms));
                let sent = steps.iter().filter(|s| s.0 != 12).count();
                for (kind, text) in steps {
                    sink(std::ptr::null_mut(), &event(kind, text));
                }
                let got = take_view_events().len();
                rows.push(format!("{{\"case\": \"{what}\", \"after_ms\": {wait_ms}, \"steps\": {sent}, \"reached_the_page\": {got}}}"));
                *COMPOSITION.lock().unwrap() = None;
            }
            eprintln!("RC2 {{\"test\": \"view_no_key_inside_window\", \"rows\": [{}]}}", rows.join(", "));
            set_route(None);
        }
    }

    /// The system's Reduce motion setting.
    pub fn reduce_motion() -> bool {
        // SAFETY: reads NSWorkspace; no state.
        unsafe { axcv_reduce_motion() != 0 }
    }

    /// The neutral colour (0xRRGGBB) of a loading page: no address, no text, until its first
    /// frame (the UI sets it with the theme).
    pub static NEUTRAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0xffffff);

    pub fn max_fps() -> u32 {
        // SAFETY: reads NSScreen on the main thread.
        unsafe { axcv_max_fps() }.max(1) as u32
    }

    /// The NSView, retained while any clone lives.
    #[derive(Clone)]
    pub struct MacViewHandle(Arc<ViewRef>);

    pub struct ViewRef(*mut c_void);

    impl Drop for ViewRef {
        fn drop(&mut self) {
            // SAFETY: the +1 reference from axcv_create, released once.
            unsafe { axcv_release(self.0) }
        }
    }

    impl MacViewHandle {
        pub fn ns_view(&self) -> *mut c_void {
            self.0 .0
        }
        pub fn clip_radius(&self) -> f64 {
            // SAFETY: a live view, main thread.
            unsafe { axcv_clip_radius(self.0 .0) }
        }
        pub(crate) fn lab_shot(&self, path: &std::path::Path) {
            if let Ok(name) = CString::new(path.as_os_str().as_encoded_bytes()) {
                // SAFETY: live view on main thread. The function copies the name before returning.
                unsafe { axcv_lab_shot(self.0 .0, name.as_ptr()) }
            }
        }
        pub fn drive(&self, step: i32) {
            // SAFETY: a live view, main thread. The view owns its sink.
            unsafe { axcv_drive(self.0 .0, step) }
        }
        pub fn set_label(&self, label: &str) {
            let label = CString::new(label.replace('\0', "")).unwrap_or_default();
            // SAFETY: a live view, main thread.
            unsafe { axcv_set_label(self.0 .0, label.as_ptr()) }
        }
        /// The colour under the page (where it has not caught up with a resize, outside its
        /// rounded corners) and of the neutral loading cover; the card's corner radius.
        pub fn focus_pane(&self, side: u32) {
            // SAFETY: retained view on the AppKit thread.
            unsafe { axcv_focus_pane(self.0 .0, side) }
        }
        pub fn set_style(&self, rgb: u32, edge: u32, radius: f64, covered: bool) {
            NEUTRAL.store(rgb, std::sync::atomic::Ordering::Relaxed);
            // SAFETY: a live view, main thread.
            unsafe { axcv_set_style(self.0 .0, rgb, edge, radius, covered as i32) }
        }
        /// Hides or shows the window's traffic lights (no-op before the view is in a window).
        pub fn set_window_buttons_hidden(&self, hidden: bool) {
            // SAFETY: a live view, main thread.
            unsafe { axcv_set_window_buttons_hidden(self.0 .0, hidden as i32) }
        }
        /// Display-link ticks seen (0 while the view is not in a window on a display).
        pub fn ticks(&self) -> u64 {
            // SAFETY: a live view.
            unsafe { axcv_ticks(self.0 .0) }
        }
    }

    // SAFETY: the handle is only used on the main thread (GPUI's foreground); `Send`/`Sync`
    // are needed only because `Content` is stored next to `Arc`s.
    unsafe impl Send for ViewRef {}
    unsafe impl Sync for ViewRef {}

    pub struct MacView {
        view: MacViewHandle,
        geometry: Geometry,
        committed: Vec<u64>,
        last_shown: u64,
        surfaces: HashMap<(u64, u64, u32), Arc<Imported>>,
        current: Vec<(u64, u64, u32)>,
        remote: Result<(), String>,
        /// (signature, txn) of the last scene handed to the view.
        last: Option<(String, u64)>,
        /// Refreshes whose scene was the last one again: (txn, the committed txn it repeats);
        /// presented once that one was shown.
        repeats: Vec<(u64, u64)>,
    }

    impl MacView {
        /// Main thread only.
        pub fn new(geometry: &Geometry) -> MacView {
            // SAFETY: creates a retained NSView; the main thread is the caller's duty.
            let raw = unsafe { axcv_create() };
            assert!(!raw.is_null(), "content view");
            // SAFETY: a live view; `sink` lives for the process.
            unsafe { axcv_set_sink(raw, sink, std::ptr::null_mut()) };
            // SAFETY: class lookups and a throwaway layer.
            let remote = if unsafe { axcv_remote_available() } != 0 {
                Ok(())
            } else {
                Err("private_api_missing: CALayerHost".to_owned())
            };
            MacView {
                view: MacViewHandle(Arc::new(ViewRef(raw))),
                geometry: *geometry,
                committed: Vec::new(),
                last_shown: 0,
                surfaces: HashMap::new(),
                current: Vec::new(),
                remote,
                last: None,
                repeats: Vec::new(),
            }
        }

        pub fn handle(&self) -> MacViewHandle {
            self.view.clone()
        }
    }

    fn image(canvas: &Option<Canvas>) -> AxcvImage {
        match canvas {
            Some(c) => AxcvImage { pixels: c.pixels.as_ptr(), width: c.width, height: c.height },
            None => AxcvImage { pixels: std::ptr::null(), width: 0, height: 0 },
        }
    }

    impl MacView {
        // Keep the cover's pixel allocation alive through the synchronous AppKit commit.
        fn prepare_pane(&mut self, txn: u64, geometry: &Geometry, scene: &Scene) -> (AxcvScene, Option<Canvas>) {
            let content = geometry.content();
            // A page still loading is a neutral fill, never the stand-in address text; a panel
            // (crash, engine stopped) keeps its words.
            let cover = scene.cover.as_ref().map(|c| match c.kind {
                native_compositor::scene::CoverKind::Placeholder => {
                    let mut canvas = Canvas::new(1, 1);
                    canvas.fill(0, 0, 1, 1, 0xff00_0000 | NEUTRAL.load(std::sync::atomic::Ordering::Relaxed));
                    canvas
                }
                _ => cover_canvas(geometry, c),
            });
            let mut s = AxcvScene {
                txn,
                cw: content.width,
                ch: content.height,
                scale: geometry.scale_120 as f64 / 120.0,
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
            if let Some(frame) = &scene.content {
                s.content = frame.buffer.surface.raw();
                (s.content_w, s.content_h) = frame.content;
                self.current.push((frame.channel, frame.target, frame.buffer_id));
                self.surfaces.insert((frame.channel, frame.target, frame.buffer_id), frame.buffer.clone());
            }
            if let Some((frame, x, y)) = &scene.popup {
                s.popup = frame.buffer.surface.raw();
                (s.popup_w, s.popup_h) = frame.content;
                (s.popup_x, s.popup_y) = (*x, *y);
                self.current.push((frame.channel, frame.target, frame.buffer_id));
                self.surfaces.insert((frame.channel, frame.target, frame.buffer_id), frame.buffer.clone());
            }
            (s, cover)
        }

        fn display(&mut self, txn: u64, (geometry, scene): (Geometry, &Scene), right: Option<(Geometry, &Scene)>, origin: (u32, u32)) {
            let mut signature = super::scene_signature(&geometry, scene);
            if let Some((g, r)) = right {
                signature.push_str(&format!(" | second at {origin:?}: "));
                signature.push_str(&super::scene_signature(&g, r));
            }
            if let Some((last, shows)) = &self.last
                && *last == signature
            {
                self.repeats.push((txn, *shows));
                return;
            }
            self.last = Some((signature, txn));
            self.geometry = geometry;
            self.current.clear();
            let (left, _cover) = self.prepare_pane(txn, &geometry, scene);
            let second = right.map(|(g, r)| self.prepare_pane(txn, &g, r));
            // SAFETY: both canvases and all surfaces live through this call.
            let right = second.as_ref().map_or(std::ptr::null(), |(s, _)| s as *const _);
            unsafe { axcv_commit(self.view.ns_view(), &left, right, origin.0, origin.1) };
            self.committed.push(txn);
        }
    }

    impl Backend for MacView {
        fn name(&self) -> &'static str {
            "gpui-native-view"
        }

        fn commit(&mut self, txn: u64, geometry: &Geometry, scene: &Scene) {
            self.display(txn, (*geometry, scene), None, (0, 0));
        }

        fn supports_split(&self) -> bool { true }

        fn commit_split(&mut self, txn: u64, left: (Geometry, &Scene), right: (Geometry, &Scene), origin: (u32, u32)) {
            self.display(txn, left, Some(right), origin);
        }

        fn poll(&mut self) -> Vec<Presented> {
            let current = std::mem::take(&mut self.current);
            self.surfaces.retain(|key, b| {
                // SAFETY: a live IOSurfaceRef held by the Arc.
                current.contains(key) || unsafe { axcv_in_use(b.surface.raw()) } != 0
            });
            self.current = current;
            // SAFETY: a live view.
            let shown = unsafe { axcv_shown(self.view.ns_view()) };
            let mut out = Vec::new();
            let at_ns = native_compositor::now_ns();
            if shown > self.last_shown {
                self.last_shown = shown;
                self.committed.retain(|t| *t > shown);
                out.push(Presented { txn: shown, at_ns });
            }
            let last_shown = self.last_shown;
            let (done, pending): (Vec<_>, Vec<_>) = self.repeats.iter().partition(|(_, shows)| *shows <= last_shown);
            self.repeats = pending;
            out.extend(done.into_iter().map(|(txn, _)| Presented { txn, at_ns }));
            out
        }

        fn in_use(&self, channel: u64, target: u64, buffer_id: u32) -> bool {
            self.surfaces
                .get(&(channel, target, buffer_id))
                // SAFETY: a live IOSurfaceRef held by the Arc.
                .is_some_and(|b| unsafe { axcv_in_use(b.surface.raw()) } != 0)
        }

        fn readback(&mut self) -> Option<Image> {
            None
        }

        fn reset(&mut self) {
            self.last = None;
            self.repeats.clear();
            // SAFETY: a live view.
            unsafe { axcv_reset(self.view.ns_view()) };
            self.committed.clear();
        }

        fn remote_layer(&self) -> Result<(), String> {
            self.remote.clone()
        }
    }
}
