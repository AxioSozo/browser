//! What one window shows in one transaction, independent of the backend: the chrome slot
//! (a stand-in address line until the D7 toolkit exists), the content area of the one
//! selected tab, and the cover above it.
//!
//! Colours are BGRA words (`0xAARRGGBB`, little-endian bytes B, G, R, A), the layout of the
//! `AR24` buffers engines register. The palette is chosen so a test that reads the output
//! back can tell, for any pixel, whether it is the cover, chrome, or a frame, and from the
//! chrome's origin chip which origin the address line shows.

use std::sync::Arc;

use crate::buffers::Imported;

/// Height of the chrome slot in logical px.
pub const CHROME_HEIGHT: u32 = 40;
/// The origin chip: a square in the chrome slot (logical px).
pub const CHIP: (u32, u32, u32) = (8, 8, 24);
/// Left edge of the address text (logical px).
pub const ADDRESS_X: u32 = 40;

pub const CHROME_BG: u32 = 0xFFF2_F2F2;
pub const CHROME_TEXT: u32 = 0xFF20_2020;
pub const CONTENT_BG: u32 = 0xFFFF_FFFF;
pub const COVER: u32 = 0xFF30_3030;
pub const COVER_TEXT: u32 = 0xFFD0_D0D0;
/// A panel (crash, fault, restart limit) over the content: also a cover.
pub const PANEL: u32 = 0xFF50_2828;

/// Window geometry in logical px and the scale in 1/120 units (as on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub width: u32,
    pub height: u32,
    pub scale_120: u32,
}

impl Geometry {
    pub fn physical(&self, logical: u32) -> u32 {
        (logical as u64 * self.scale_120 as u64).div_ceil(120) as u32
    }
    pub fn physical_size(&self) -> (u32, u32) {
        (self.physical(self.width), self.physical(self.height))
    }
    /// The content rectangle (logical): everything below the chrome slot.
    pub fn content(&self) -> Rect {
        Rect { x: 0, y: CHROME_HEIGHT, width: self.width, height: self.height.saturating_sub(CHROME_HEIGHT) }
    }
    pub fn chrome(&self) -> Rect {
        Rect { x: 0, y: 0, width: self.width, height: CHROME_HEIGHT.min(self.height) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x as f64
            && y >= self.y as f64
            && x < (self.x + self.width) as f64
            && y < (self.y + self.height) as f64
    }
}

/// The address line: always the shell's navigation record of the selected tab, never an
/// engine's word.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chrome {
    pub address: String,
    pub origin: String,
    pub secure: bool,
}

/// One frame the backend shows: the registered buffer (kept alive by the scene while the
/// backend may read it) and the part of it the host painted.
#[derive(Clone)]
pub struct FrameRef {
    pub channel: u64,
    pub target: u64,
    pub frame_id: u64,
    pub buffer_id: u32,
    pub buffer: Arc<Imported>,
    /// Physical px actually painted (drawn top-left, never stretched, §8).
    pub content: (u32, u32),
}

impl std::fmt::Debug for FrameRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FrameRef(t{} f{} b{} {:?})", self.target, self.frame_id, self.buffer_id, self.content)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoverKind {
    /// The placeholder of §16: the new origin, until the document has shown itself.
    Placeholder,
    /// A panel (crashed, tab fault, host failed, restart limit, unloaded).
    Panel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cover {
    pub kind: CoverKind,
    pub label: String,
}

#[derive(Clone, Debug, Default)]
pub struct Scene {
    pub chrome: Chrome,
    /// The selected tab's content frame (frames mode).
    pub content: Option<FrameRef>,
    /// Its popup, at logical px relative to the content origin, clipped to the content.
    pub popup: Option<(FrameRef, i32, i32)>,
    /// Remote-layer mode: the context id the host published (macOS only).
    pub remote: Option<u32>,
    /// Remote-layer mode: the logical size the host layer is shown at, from the content
    /// origin, clipped there (contract §17a.1 item 1): the size the host last confirmed
    /// (`layer_config`), never the newer size the shell asked for, and never stretched.
    /// The rest of the content rectangle shows the content background.
    pub remote_size: Option<(u32, u32)>,
    /// Above the content, inside the same clip. `None`: uncovered.
    pub cover: Option<Cover>,
}

/// A small, stable hash of an origin to one of [`TAGS`] chip colours.
pub fn origin_tag(origin: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in origin.bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    TAGS[(hash % TAGS.len() as u32) as usize]
}

/// Chip colours: red high, blue low, green stepping. Disjoint from frame colours (blue high)
/// and from the cover and chrome greys.
pub const TAGS: [u32; 8] =
    [0xFFE0_1010, 0xFFE0_3010, 0xFFE0_5010, 0xFFE0_7010, 0xFFE0_9010, 0xFFE0_B010, 0xFFE0_D010, 0xFFE0_F010];

fn channels(bgra: u32) -> (i32, i32, i32) {
    (((bgra >> 16) & 0xff) as i32, ((bgra >> 8) & 0xff) as i32, (bgra & 0xff) as i32)
}

fn near(a: u32, b: u32, tolerance: i32) -> bool {
    let (ar, ag, ab) = channels(a);
    let (br, bg, bb) = channels(b);
    (ar - br).abs() <= tolerance && (ag - bg).abs() <= tolerance && (ab - bb).abs() <= tolerance
}

/// Which chip colour `bgra` is, if any (tolerance for colour-managed readback).
pub fn decode_tag(bgra: u32) -> Option<usize> {
    TAGS.iter().position(|tag| near(*tag, bgra, 6))
}

pub fn is_cover(bgra: u32) -> bool {
    near(bgra, COVER, 6) || near(bgra, PANEL, 6)
}

/// The fake host's frame colour (`axio-fake-host`'s `fake_surface::pixel`): `(target % 6,
/// gen % 8)`, or `None` if `bgra` is not a frame colour.
pub fn decode_frame_pixel(bgra: u32) -> Option<(u64, u64)> {
    let (r, g, b) = channels(bgra);
    if (b - 0xc0).abs() > 8 || r < 0x18 {
        return None;
    }
    let target = ((r - 0x20 + 0x10).div_euclid(0x20)) as u64;
    let gen = ((g - 0x10 + 0x10).div_euclid(0x20)) as u64;
    let expect_r = 0x20 + target as i32 * 0x20;
    let expect_g = gen as i32 * 0x20 + 0x10;
    ((r - expect_r).abs() <= 8 && (g - expect_g).abs() <= 8 && target < 6 && gen < 8).then_some((target, gen))
}

/// The same colour function as the fake host (for tests).
pub fn frame_pixel(target: u64, gen: u64) -> u32 {
    let r = 0x20 + (target as u32 % 6) * 0x20;
    let g = (gen as u32 % 8) * 0x20 + 0x10;
    0xc0 | (g << 8) | (r << 16) | (0xff << 24)
}

/// An RGBA readback of the compositor's own output (BGRA words, row-major).
#[derive(Clone, Debug)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

impl Image {
    pub fn at(&self, x: u32, y: u32) -> u32 {
        self.pixels[(y.min(self.height - 1) * self.width + x.min(self.width - 1)) as usize]
    }
}
