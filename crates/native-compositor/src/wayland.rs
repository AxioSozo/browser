//! The Linux window: one xdg-shell toplevel on Wayland, composed in software into wl_shm
//! buffers (the shm path), presentation times from `wp_presentation`.
//!
//! Frames from shm and udmabuf buffers are copied through the receiver's read-only mapping
//! (`soft::render`), so the system compositor never reads a host's buffer and a frame
//! retires as soon as the transaction that replaced it is presented. Forwarding GPU
//! dma-bufs zero-copy (`zwp_linux_dmabuf_v1` subsurfaces) and importing them for the
//! headless readback (EGL/GBM) need a render node: not built yet, see the README.
//!
//! Not run: the test machine has no Wayland compositor. `axio-compositor-demo` opens this
//! window on a Wayland session.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::wp::presentation_time::client::{wp_presentation, wp_presentation_feedback};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::backend::{Backend, Presented};
use crate::scene::{Geometry, Image, Scene};
use crate::soft::{render, Canvas};

struct Shm {
    buffer: wl_buffer::WlBuffer,
    map: native_surface::fd::WriteMapping,
    _fd: OwnedFd,
    busy: bool,
}

#[derive(Default)]
struct State {
    configured: bool,
    closed: bool,
    released: Vec<usize>,
    /// Presented transactions with their CLOCK_MONOTONIC time.
    presented: Vec<(u64, u64)>,
}

pub struct Wayland {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    qh: QueueHandle<State>,
    shm: wl_shm::WlShm,
    surface: wl_surface::WlSurface,
    _xdg: (xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel),
    presentation: Option<wp_presentation::WpPresentation>,
    buffers: Vec<Shm>,
    size: (u32, u32),
    canvas: Canvas,
    committed: Vec<u64>,
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid out pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

impl Wayland {
    /// A window on the session's Wayland display (`WAYLAND_DISPLAY`), or why not.
    pub fn new(geometry: &Geometry, title: &str) -> Result<Wayland, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("wayland: {e}"))?;
        let (globals, queue) = registry_queue_init::<State>(&conn).map_err(|e| format!("wayland registry: {e}"))?;
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor =
            globals.bind(&qh, 4..=6, ()).map_err(|e| format!("wl_compositor: {e}"))?;
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).map_err(|e| format!("wl_shm: {e}"))?;
        let wm: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=6, ()).map_err(|e| format!("xdg_wm_base: {e}"))?;
        let presentation = globals.bind::<wp_presentation::WpPresentation, _, _>(&qh, 1..=1, ()).ok();
        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        toplevel.set_title(title.to_owned());
        toplevel.set_app_id("dev.axiosozo.native".to_owned());
        surface.commit();
        let size = geometry.physical_size();
        let mut window = Wayland {
            conn,
            queue,
            state: State::default(),
            qh,
            shm,
            surface,
            _xdg: (xdg_surface, toplevel),
            presentation,
            buffers: Vec::new(),
            size,
            canvas: Canvas::new(size.0, size.1),
            committed: Vec::new(),
        };
        while !window.state.configured {
            window.queue.blocking_dispatch(&mut window.state).map_err(|e| format!("wayland: {e}"))?;
        }
        window.allocate(size)?;
        Ok(window)
    }

    /// False once the user closed the window.
    pub fn open(&self) -> bool {
        !self.state.closed
    }

    fn allocate(&mut self, (w, h): (u32, u32)) -> Result<(), String> {
        self.buffers.clear();
        let stride = w as usize * 4;
        let bytes = stride * h as usize;
        for index in 0..2 {
            let fd = native_surface::fd::memfd("axio-window", bytes, 0).map_err(|e| format!("memfd: {e}"))?;
            let map = native_surface::fd::WriteMapping::new(fd.as_raw_fd(), bytes).map_err(|e| format!("mmap: {e}"))?;
            let pool = self.shm.create_pool(fd.as_fd(), bytes as i32, &self.qh, ());
            let buffer =
                pool.create_buffer(0, w as i32, h as i32, stride as i32, wl_shm::Format::Argb8888, &self.qh, index);
            pool.destroy();
            self.buffers.push(Shm { buffer, map, _fd: fd, busy: false });
        }
        self.size = (w, h);
        self.canvas = Canvas::new(w, h);
        Ok(())
    }

    fn pump(&mut self) {
        if let Some(guard) = self.queue.prepare_read() {
            let _ = guard.read();
        }
        let _ = self.queue.dispatch_pending(&mut self.state);
        for index in self.state.released.drain(..) {
            if let Some(b) = self.buffers.get_mut(index) {
                b.busy = false;
            }
        }
    }
}

impl Backend for Wayland {
    fn name(&self) -> &'static str {
        "wayland-shm"
    }

    fn commit(&mut self, txn: u64, geometry: &Geometry, scene: &Scene) {
        self.pump();
        let size = geometry.physical_size();
        if size != self.size && self.allocate(size).is_err() {
            return;
        }
        render(&mut self.canvas, geometry, scene);
        // Both buffers with the system compositor: this transaction is skipped, the next
        // one carries the newer scene (its presentation covers this one, §7.2).
        let Some(index) = self.buffers.iter().position(|b| !b.busy) else { return };
        let shm = &mut self.buffers[index];
        for (i, pair) in self.canvas.pixels.chunks(2).enumerate() {
            let word = pair[0] as u64 | (pair.get(1).copied().unwrap_or(0) as u64) << 32;
            shm.map.write_u64(i * 8, word);
        }
        shm.busy = true;
        self.surface.attach(Some(&shm.buffer), 0, 0);
        self.surface.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        if let Some(presentation) = &self.presentation {
            presentation.feedback(&self.surface, &self.qh, txn);
        }
        self.surface.commit();
        let _ = self.conn.flush();
        self.committed.push(txn);
    }

    fn poll(&mut self) -> Vec<Presented> {
        self.pump();
        if self.presentation.is_none() {
            // No presentation-time protocol: committed counts as presented (less exact).
            let at_ns = crate::now_ns();
            return self.committed.drain(..).map(|txn| Presented { txn, at_ns }).collect();
        }
        let (now_mono, now) = (monotonic_ns(), crate::now_ns());
        let presented: Vec<Presented> = self
            .state
            .presented
            .drain(..)
            .map(|(txn, at)| Presented { txn, at_ns: now.saturating_sub(now_mono.saturating_sub(at)) })
            .collect();
        if let Some(last) = presented.iter().map(|p| p.txn).max() {
            self.committed.retain(|t| *t > last);
        }
        presented
    }

    fn in_use(&self, _channel: u64, _target: u64, _buffer_id: u32) -> bool {
        // Frames are copied into the window's own buffers.
        false
    }

    fn readback(&mut self) -> Option<Image> {
        Some(self.canvas.image())
    }

    fn reset(&mut self) {
        let size = self.size;
        let _ = self.allocate(size);
        self.committed.clear();
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wp_presentation::WpPresentation);

impl Dispatch<wl_buffer::WlBuffer, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.released.push(*index);
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            state.closed = true;
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, u64> for State {
    fn event(
        state: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        txn: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation_feedback::Event::Presented { tv_sec_hi, tv_sec_lo, tv_nsec, .. } = event {
            let secs = ((tv_sec_hi as u64) << 32) | tv_sec_lo as u64;
            state.presented.push((*txn, secs * 1_000_000_000 + tv_nsec as u64));
        }
    }
}
