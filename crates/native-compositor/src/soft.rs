//! The software renderer: a scene into a BGRA canvas. The Linux headless backend composes
//! with it, and the Wayland backend draws its chrome and covers with it.

use crate::font;
use crate::scene::{
    origin_tag, Chrome, Cover, CoverKind, Geometry, Image, Scene, ADDRESS_X, CHIP, CHROME_BG, CHROME_TEXT, CONTENT_BG,
    COVER, COVER_TEXT, PANEL,
};

pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Canvas {
        Canvas { width, height, pixels: vec![0; width as usize * height as usize] }
    }

    pub fn fill(&mut self, x: i64, y: i64, w: i64, h: i64, color: u32) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(self.width as i64), (y + h).min(self.height as i64));
        for row in y0..y1 {
            let base = row as usize * self.width as usize;
            self.pixels[base + x0 as usize..base + x1.max(x0) as usize].fill(color);
        }
    }

    /// Text in the 5×7 font, `scale` canvas px per font px, clipped to `max_x`.
    pub fn text(&mut self, x: i64, y: i64, text: &str, scale: i64, color: u32, max_x: i64) {
        let mut pen = x;
        for c in text.chars() {
            if pen + font::GLYPH_WIDTH as i64 * scale > max_x {
                break;
            }
            for (col, bits) in font::glyph(c).iter().enumerate() {
                for row in 0..font::GLYPH_HEIGHT as i64 {
                    if bits >> row & 1 == 1 {
                        self.fill(pen + col as i64 * scale, y + row * scale, scale, scale, color);
                    }
                }
            }
            pen += font::ADVANCE as i64 * scale;
        }
    }

    pub fn image(&self) -> Image {
        Image { width: self.width, height: self.height, pixels: self.pixels.clone() }
    }
}

/// The chrome slot alone, in a canvas of its physical size: background, origin chip and the
/// address line (the CALayer backend shows it as one layer).
pub fn chrome_canvas(geometry: &Geometry, chrome: &Chrome) -> Canvas {
    let rect = geometry.chrome();
    let mut canvas = Canvas::new(geometry.physical(rect.width).max(1), geometry.physical(rect.height).max(1));
    draw_chrome(&mut canvas, geometry, chrome);
    canvas
}

/// The cover alone, in a canvas the physical size of the content rectangle.
pub fn cover_canvas(geometry: &Geometry, cover: &Cover) -> Canvas {
    let rect = geometry.content();
    let mut canvas = Canvas::new(geometry.physical(rect.width).max(1), geometry.physical(rect.height).max(1));
    let (w, h) = (canvas.width as i64, canvas.height as i64);
    draw_cover(&mut canvas, geometry, cover, (0, 0, w, h));
    canvas
}

fn draw_chrome(canvas: &mut Canvas, geometry: &Geometry, chrome: &Chrome) {
    let p = |v: u32| geometry.physical(v) as i64;
    let rect = geometry.chrome();
    let scale = (geometry.scale_120 as i64 / 120).max(1);
    canvas.fill(0, 0, p(rect.width), p(rect.height), CHROME_BG);
    let (cx, cy, cs) = CHIP;
    canvas.fill(p(cx), p(cy), p(cs), p(cs), origin_tag(&chrome.origin));
    let text_y = p(rect.height / 2) - 4 * scale;
    let (x, max_x) = (p(ADDRESS_X), p(rect.width) - p(8));
    let fits = ((max_x - x).max(0) / (font::ADVANCE as i64 * scale)) as usize;
    canvas.text(x, text_y, &address_text(chrome, fits), scale, CHROME_TEXT, max_x);
}

/// What the stand-in address line draws in `fits` characters, all from the shell's record
/// (I3): the secure mark from the record's secure state, then the host of the committed
/// origin. Nothing a page chose (path, query, fragment, title) is drawn. A host that does
/// not fit loses its **left** end, so the registrable domain always shows.
pub fn address_text(chrome: &Chrome, fits: usize) -> String {
    let mark = if chrome.secure { "[s] " } else { "" };
    let name = match chrome.origin.split_once("://") {
        Some((_, host)) if !host.is_empty() => host.to_owned(),
        // An opaque origin: `about:` pages by name, any other scheme by its name alone
        // (a `data:` address is the page's own text).
        _ => {
            let scheme = chrome.address.split(':').next().unwrap_or("");
            if scheme == "about" {
                chrome.address.split(['?', '#']).next().unwrap_or("").to_owned()
            } else if scheme.is_empty() {
                String::new()
            } else {
                format!("{scheme}:")
            }
        }
    };
    let room = fits.saturating_sub(mark.len());
    let chars: Vec<char> = name.chars().collect();
    let name = if chars.len() <= room {
        name
    } else {
        let keep = room.saturating_sub(3);
        format!("...{}", chars[chars.len() - keep..].iter().collect::<String>())
    };
    format!("{mark}{name}")
}

fn draw_cover(canvas: &mut Canvas, geometry: &Geometry, cover: &Cover, (ox, oy, ow, oh): (i64, i64, i64, i64)) {
    let p = |v: u32| geometry.physical(v) as i64;
    let scale = (geometry.scale_120 as i64 / 120).max(1);
    let color = if cover.kind == CoverKind::Panel { PANEL } else { COVER };
    canvas.fill(ox, oy, ow, oh, color);
    canvas.text(ox + p(16), oy + p(16), &cover.label, scale * 2, COVER_TEXT, ox + ow - p(16));
}

/// Draws `scene` at `geometry` (physical px). Frames are copied from their buffers row by
/// row, at the top-left of the content rectangle, never stretched (§8), clipped to it; a
/// popup is clipped to the content rectangle too (§9). The cover is drawn last, over the
/// whole content rectangle.
pub fn render(canvas: &mut Canvas, geometry: &Geometry, scene: &Scene) {
    let p = |v: u32| geometry.physical(v) as i64;
    let content = geometry.content();
    canvas.fill(0, 0, canvas.width as i64, canvas.height as i64, CONTENT_BG);
    draw_chrome(canvas, geometry, &scene.chrome);

    let (ox, oy, ow, oh) = (p(content.x), p(content.y), p(content.width), p(content.height));
    let blit = |canvas: &mut Canvas, frame: &crate::scene::FrameRef, dx: i64, dy: i64| {
        #[cfg(target_os = "linux")]
        {
            let buffer = &frame.buffer;
            let w = frame.content.0.min(buffer.width()) as i64;
            let h = frame.content.1.min(buffer.height()) as i64;
            let x0 = (ox + dx).max(ox);
            let x1 = (ox + dx + w).min(ox + ow).min(canvas.width as i64);
            if x1 <= x0 {
                return;
            }
            let mut row = vec![0u32; (x1 - (ox + dx)) as usize];
            for sy in 0..h {
                let y = oy + dy + sy;
                if y < oy || y >= (oy + oh).min(canvas.height as i64) {
                    continue;
                }
                if !buffer.read_row(sy as u32, &mut row) {
                    return;
                }
                let skip = (x0 - (ox + dx)) as usize;
                let base = y as usize * canvas.width as usize;
                canvas.pixels[base + x0 as usize..base + x1 as usize].copy_from_slice(&row[skip..]);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (canvas, frame, dx, dy, ox, oy, ow, oh);
    };
    if let Some(frame) = &scene.content {
        blit(canvas, frame, 0, 0);
    }
    if let Some((frame, x, y)) = &scene.popup {
        let signed = |v: i32| (v as i64 * geometry.scale_120 as i64).div_euclid(120);
        blit(canvas, frame, signed(*x), signed(*y));
    }
    if let Some(cover) = &scene.cover {
        draw_cover(canvas, geometry, cover, (ox, oy, ow, oh));
    }
}
