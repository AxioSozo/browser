//! A buffer the receiver accepted (BUFFER_ADD), as the transport validated it: an IOSurface
//! on macOS, a read-only mapping (shm, udmabuf) or dma-buf planes on Linux. Kept behind an
//! `Arc` so a scene that the backend may still read keeps it alive; the receiver drops its
//! own reference only after the compositor retired every frame that reads it (§7.2).

use native_surface::wire::{BufferAdd, Storage, FOURCC_ABGR8888, FOURCC_XBGR8888};

pub struct Imported {
    pub add: BufferAdd,
    #[cfg(target_os = "linux")]
    pub buffer: native_surface::fd::Buffer,
    #[cfg(target_os = "macos")]
    pub surface: native_surface::mach::Surface,
}

// SAFETY: `Imported` hands out no reference into the buffer and has only `&self` reads:
// the Linux mapping is `PROT_READ` and read by copies (`ReadMapping::copy_into`), and an
// IOSurface reference is a CF object whose retain/release is thread-safe. The receive
// thread inserts it, the compositor thread reads it; nobody writes through it.
unsafe impl Sync for Imported {}

impl Imported {
    pub fn width(&self) -> u32 {
        self.add.width
    }
    pub fn height(&self) -> u32 {
        self.add.height
    }
    pub fn stride(&self) -> u32 {
        self.add.planes[0].stride
    }
    pub fn storage(&self) -> Storage {
        self.add.storage
    }
    /// Red and blue swapped against BGRA (`AB24`, `XB24`).
    pub fn rgba_order(&self) -> bool {
        matches!(self.add.fourcc, FOURCC_ABGR8888 | FOURCC_XBGR8888)
    }

    /// Copies row `y` (the first `out.len()` pixels) into shell memory as BGRA words, when
    /// the buffer is CPU-readable (shm, udmabuf). Never blocks: a dma-buf's fences were
    /// polled before its frame became ready, and the shell never maps a GPU exporter's
    /// dma-buf (§6.1).
    #[cfg(target_os = "linux")]
    pub fn read_row(&self, y: u32, out: &mut [u32]) -> bool {
        let Some(mapping) = self.buffer.mapping.as_ref() else { return false };
        let offset = self.add.planes[0].offset as usize + y as usize * self.stride() as usize;
        let bytes = unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, out.len() * 4) };
        if !mapping.copy_into(offset, bytes) {
            return false;
        }
        if self.rgba_order() {
            for px in out.iter_mut() {
                *px = (*px & 0xff00_ff00) | ((*px & 0xff) << 16) | ((*px >> 16) & 0xff);
            }
        }
        true
    }
}
