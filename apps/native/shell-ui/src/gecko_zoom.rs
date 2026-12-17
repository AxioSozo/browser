//! Page zoom through the shell's real event and page command paths.
//! The software compositor reads actual Gecko IOSurfaces in these tests.
use super::*;
use native_engine::supervisor::PageZoom;
use std::sync::atomic::Ordering;

const A: &str = "http://one.localhost:18080/zoom.html";
const B: &str = "http://two.localhost:18080/zoom.html";

/// One fixture observation. Both compositors sample the blink at x=20pt
/// and just outside a 90 CSS-pixel ruler at x=100pt before zooming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZoomFrame {
    pub document: u32,
    pub tick: u32,
    pub width: u32,
    pub dpr_100: u32,
    pub clicks: u32,
    pub scroll: u32,
}

impl ZoomFrame {
    // Both samplers already converted the same window points to physical
    // pixels. Scale changes the expected DPR, never the anchor indices.
    const BLINK: usize = 4;
    const RULER: usize = 6;

    pub fn from_samples(title: &str, points: &[u32], scale: u32, percent: u16) -> Option<Self> {
        Self::read(
            title,
            *points.get(Self::BLINK)?,
            *points.get(Self::RULER)?,
            scale,
            percent,
        )
    }

    fn read(title: &str, blink: u32, ruler: u32, scale: u32, percent: u16) -> Option<Self> {
        let fields: Vec<_> = title.split_ascii_whitespace().collect();
        let ["AXZ1", identity, w, dpr, clicks, y, tick] = fields.as_slice() else {
            return None;
        };
        if identity.len() != 8 || !identity.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let frame = Self {
            document: u32::from_str_radix(identity, 16).ok()?,
            tick: tick.parse().ok()?,
            width: w.parse().ok()?,
            dpr_100: dpr.parse().ok()?,
            clicks: clicks.parse().ok()?,
            scroll: y.parse().ok()?,
        };
        ([100, 125].contains(&percent)
            && [1, 2].contains(&scale)
            && frame.width == 90000 / u32::from(percent)
            && frame.dpr_100 == scale * u32::from(percent)
            && frame.tick > 0
            && blink == if frame.tick % 2 == 0 { 0 } else { 0xffffff }
            && ruler == if percent == 125 { 0x00b060 } else { 0x153348 })
        .then_some(frame)
    }
}

#[test]
fn zoom_requires_both_geometry_and_a_matching_fresh_frame() {
    let title = "AXZ1 0013aabb 720 250 1 80 9";
    let check = |t, blink, edge, scale, pct| ZoomFrame::read(t, blink, edge, scale, pct);
    let valid = check(title, 0xffffff, 0x00b060, 2, 125).unwrap();
    assert_eq!(
        (valid.document, valid.tick, valid.clicks, valid.scroll),
        (0x13aabb, 9, 1, 80)
    );
    for rejected in [
        check(title, 0, 0x00b060, 2, 125),
        check(title, 0xffffff, 0x153348, 2, 125),
        check(title, 0xffffff, 0x00b060, 1, 125),
        check(title, 0xffffff, 0x00b060, 2, 100),
        check("AXZ1 0013aabb 900 250 1 80 9", 0xffffff, 0x00b060, 2, 125),
        check("AXZ1 003azzbb 720 250 1 80 9", 0xffffff, 0x00b060, 2, 125),
        check("AXZ1 0013aabb 720 250 1 80 0", 0, 0x00b060, 2, 125),
    ] {
        assert!(rejected.is_none());
    }
}

#[test]
fn zoom_uses_the_same_window_points_on_both_mac_scales() {
    use crate::content::sample_fixture_surface;
    use native_surface::mach::{PIXEL_FORMAT_BGRA, Surface};
    for scale in [1, 2] {
        let geometry = native_compositor::scene::Geometry {
            width: 900,
            height: 640,
            scale_120: 120 * scale,
        };
        let size = geometry.physical_size();
        for percent in [100u16, 125] {
            let dpr = scale * u32::from(percent);
            let css = |v| (v * dpr / 100) as usize;
            let src = Surface::create(size.0, size.1, PIXEL_FORMAT_BGRA, false).unwrap();
            src.paint(0, size.0 as usize, size.1 as usize, 0xff153348);
            src.paint(0, css(90), css(48), 0xff00b060);
            src.paint(0, css(24), css(30), 0xffffffff);
            let view = Surface::from_port(src.make_port()).unwrap();
            let mut pixels = sample_fixture_surface(&view, size, &geometry).unwrap();
            let width = 90000 / u32::from(percent);
            let title = format!("AXZ1 0013aabb {width} {dpr} 0 0 9");
            assert!(ZoomFrame::from_samples(&title, &pixels, scale, percent).is_some());
            assert_eq!(pixels[17], 0x153348, "x=220pt is always beyond the ruler");
            pixels[6] = if percent == 125 { 0x153348 } else { 0x00b060 };
            assert!(ZoomFrame::from_samples(&title, &pixels, scale, percent).is_none());
            assert!(ZoomFrame::from_samples(&title, &pixels[..6], scale, percent).is_none());
        }
    }
}

fn event(engine: &Engine, kind: u32) -> content::ViewEvent {
    fixture_event(engine, kind, 225., 187.5)
}

// Read three distinct matching page ticks. A single correct percentage,
// a stale texture, and a transform with no layout change all fail.
fn measured(engine: &mut Engine, url: &str, percent: u16, hits: u32, y: u32) -> u32 {
    let scale = engine.scale_120 / 120;
    let allowed = [100, 125];
    assert!(allowed.contains(&percent) && [1, 2].contains(&scale));
    let end = Instant::now() + Duration::from_secs(8);
    let id = engine.browser().visible().unwrap();
    let mut previous = 0u32;
    let mut key = None;
    let mut changes = 0;
    loop {
        engine.tick();
        assert!(engine.errors().is_empty(), "engine or protocol failure");
        let row = engine.tabs().into_iter().find(|r| r.id == id).unwrap();
        assert!(row.selected && row.engine == "gecko");
        let Content::Image(shared) = engine.content() else {
            panic!("software compositor required")
        };
        if let Some((txn, _)) = shared.latest.lock().unwrap().as_ref() {
            shared.painted.fetch_max(*txn, Ordering::AcqRel);
        }
        let tab = engine.browser().tab(id).unwrap();
        let shown = engine.compositor().last_report().is_some_and(|r| {
            r.selected == Some(id)
                && !r.covered
                && r.address == url
                && r.content.is_some_and(|(target, _, (doc, nav))| {
                    tab.binding.is_some_and(|b| b.target == target)
                        && doc == nav
                        && doc == tab.nav.host_generation()
                })
        });
        let sample = *shared.sample.lock().unwrap();
        let fields: Vec<_> = row.title.split_ascii_whitespace().collect();
        if shown
            && !row.covered
            && tab.nav.url() == url
            && engine.zoom_percent() == Some(percent)
            && let Some(p) = sample
            && let Some(f) = ZoomFrame::from_samples(&row.title, &p, scale, percent)
            && f.clicks == hits
            && f.scroll == y
            && f.tick > previous
        {
            assert_eq!(*key.get_or_insert(f.document), f.document);
            previous = f.tick;
            changes += 1;
            if changes == 3 {
                return f.document;
            }
        }
        assert!(
            Instant::now() < end,
            "zoom {percent}, click {hits}, scroll {y} stalled at {changes} samples, current {:?} shown {shown}, geometry {:?}, colors {:?}",
            engine.zoom_percent(),
            fields.get(2..7),
            sample.map(|p| [p[ZoomFrame::BLINK], p[ZoomFrame::RULER]])
        );
        engine.browser_mut().wait(Duration::from_millis(12));
    }
}

fn exercise(scale: u32) {
    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    let (_server, work, mut engine) = product_fixture();
    engine.resize_for_display(900, 640, scale * 120);
    let first = engine.open_in("gecko", A, true).unwrap();
    engine.set_page_focus(true);
    let key = measured(&mut engine, A, 100, 0, 0);
    // AppKit magnification and keyboard page zoom use the same path.
    let mut pinch = event(&engine, 14);
    pinch.phase = 2;
    pinch.dx = 0.13;
    engine.view_event(pinch.clone());
    engine.zoom(PageZoom::In);
    assert_eq!(key, measured(&mut engine, A, 125, 0, 0));
    // At 100% this point would miss the page's 40x44 CSS-pixel button.
    for kind in [3, 4] {
        let click = event(&engine, kind);
        engine.view_event(click);
    }
    assert_eq!(key, measured(&mut engine, A, 125, 1, 0));
    let mut wheel = event(&engine, 6);
    wheel.x = 400.;
    wheel.y = 320.;
    wheel.dy = 100.;
    engine.view_event(wheel);
    assert_eq!(key, measured(&mut engine, A, 125, 1, 80));
    let second = engine.open_in("gecko", A, true).unwrap();
    let second_key = measured(&mut engine, A, 125, 0, 0);
    assert_ne!(second_key, key);
    // The end of a gesture on the first tab must not reach the second.
    pinch.phase = 3;
    engine.view_event(pinch);
    assert_eq!(second_key, measured(&mut engine, A, 125, 0, 0));
    engine.edit_address(B);
    engine.submit_address().unwrap();
    let other = measured(&mut engine, B, 100, 0, 0);
    assert_ne!(other, second_key);
    expect_bounds(&mut engine, second, (true, false));
    engine.history(true).unwrap();
    measured(&mut engine, A, 125, 0, 0);
    expect_bounds(&mut engine, second, (false, true));
    engine.select(first).unwrap();
    assert_eq!(key, measured(&mut engine, A, 125, 1, 80));
    engine.zoom(PageZoom::Reset);
    assert_eq!(key, measured(&mut engine, A, 100, 1, 80));
    engine.select(second).unwrap();
    measured(&mut engine, A, 100, 0, 0);
    let requests = crate::fixtures::requests();
    let counts = [A, B].map(|url| {
        requests
            .iter()
            .filter(|r| format!("http://{}{}", r.host, r.path) == url)
            .inspect(|r| assert_eq!(crate::fixtures::engine_of(&r.user_agent, &r.ch_ua), "gecko"))
            .count()
    });
    // Back may load the history entry again. No other request is expected.
    assert!([[2, 1], [3, 1]].contains(&counts));
    assert!(engine.errors().is_empty());
    drop(engine);
    let log = std::fs::read_to_string(work.join("host.log")).unwrap();
    assert_eq!(product_startup(&log), (true, 0));
    println!(
        "GECKO_ZOOM scale={scale} layout=125 click=1 scroll=80 history_fetch={} restored=100",
        counts[0] - 2
    );
}

#[test]
#[ignore = "real pinned offline peer run on macOS, exclusive local test port"]
fn zoom_at_one_x() {
    exercise(1);
}

#[test]
#[ignore = "real pinned offline peer run on macOS, exclusive local test port"]
fn zoom_at_two_x() {
    exercise(2);
}
