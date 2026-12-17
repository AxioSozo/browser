//! Fission under an unchanged top-level document. This tests one engine.
//! Only Gecko draws the page, including its cross-site subdocument.
use super::*;

const PARENT: &str = "http://one.localhost:18080/nested.html";
const FIRST: &str = "http://two.localhost:18080/fixture.html";
const SECOND: &str = "http://motion.localhost:18080/fixture.html?p=B";

// Decode just the subframe's eight counter bits and orientation anchors.
// A changing top-level title or a preserved snapshot cannot satisfy this.
fn counter(p: &[u32; 19], marker: u32) -> Option<u8> {
    if p[..2] != [0x243754; 2]
        || p[4..8] != [0xff0000, 0x00ff00, 0x0000ff, marker]
        || p[8] != p[9]
        || p[17] != 0x808080
    {
        return None;
    }
    let mut value = 0u8;
    for (n, &color) in p[9..17].iter().enumerate() {
        match color {
            0 => (),
            0xffffff => value |= 1 << n,
            _ => return None,
        }
    }
    Some(value)
}

// An eight-bit, 4 Hz counter cannot advance by half its range within
// the ten-second observation window. Ignore stale samples. A longer
// forward gap starts a fresh sequence with no credit for earlier frames.
fn observe(samples: &mut Vec<(u64, u8)>, frame: u64, value: u8) {
    if frame == 0 {
        return;
    }
    if let Some(&(previous, old)) = samples.last() {
        let delta = value.wrapping_sub(old);
        if frame <= previous || delta == 0 || delta >= 128 {
            return;
        }
        if delta > 8 {
            samples.clear();
        }
    }
    samples.push((frame, value));
}

#[test]
fn subframe_motion_needs_three_fresh_frames_after_a_gap() {
    let mut samples = Vec::new();
    for (frame, value) in [(0, 0), (1, 1), (2, 2), (3, 11)] {
        observe(&mut samples, frame, value);
    }
    assert_eq!(samples, [(3, 11)]);
    for (frame, value) in [(3, 12), (1, 13), (4, 10), (5, 11)] {
        observe(&mut samples, frame, value);
    }
    assert_eq!(samples, [(3, 11)]);
    observe(&mut samples, 6, 12);
    observe(&mut samples, 7, 20);
    assert_eq!(samples, [(3, 11), (6, 12), (7, 20)]);
    samples.clear();
    for (frame, value) in [(1, 255), (2, 0), (3, 1)] {
        observe(&mut samples, frame, value);
    }
    assert_eq!(samples.len(), 3);
}

fn embedded(engine: &mut Engine, id: TabId, step: &str, marker: u32, skip: bool) -> String {
    let end = Instant::now() + Duration::from_secs(10);
    let mut samples = Vec::with_capacity(3);
    let mut identity = String::new();
    let mut skipped = false;
    loop {
        engine.tick();
        assert!(engine.errors().is_empty());
        let row = engine.tabs().into_iter().find(|r| r.id == id).unwrap();
        assert!(row.selected && row.engine == "gecko");
        let Content::Image(shared) = engine.content() else {
            panic!("software compositor required")
        };
        if let Some((txn, _)) = shared.latest.lock().unwrap().as_ref() {
            shared
                .painted
                .fetch_max(*txn, std::sync::atomic::Ordering::AcqRel);
        }
        let tab = engine.browser().tab(id).unwrap();
        let shown = engine.compositor().last_report().and_then(|r| {
            let (target, frame, (doc, nav)) = r.content?;
            (r.selected == Some(id)
                && !r.covered
                && r.address == PARENT
                && tab.binding.is_some_and(|b| b.target == target)
                && doc == nav
                && doc == tab.nav.host_generation())
            .then_some(frame)
        });
        let sample = *shared.sample.lock().unwrap();
        let value = sample.and_then(|p| counter(&p, marker));
        if let Some(frame) = shown
            && !row.covered
            && tab.nav.url() == PARENT
            && let Some(suffix) = row.title.strip_prefix("AXN1 ")
            && let Some((key, status)) = suffix.split_once(' ')
            && key.len() == 8
            && key.bytes().all(|c| c.is_ascii_hexdigit())
            && status == step
            && let Some(value) = value
        {
            if identity.is_empty() {
                identity = key.to_owned();
            }
            assert_eq!(identity, key);
            // Exercise a gap in observation only. The renderer and
            // compositor continue to run and acknowledge every frame.
            if skip
                && !skipped
                && let Some(&(_, old)) = samples.last()
                && (9..128).contains(&value.wrapping_sub(old))
            {
                skipped = true;
                println!("SUBFRAME_GAP previous={old} next={value}");
            }
            if !skip || skipped || samples.is_empty() {
                observe(&mut samples, frame, value);
            }
            if let [(f, a), (g, b), (h, c)] = samples.as_slice() {
                println!(
                    "SUBFRAME_MOTION marker={marker:06x} frames={f},{g},{h} counters={a},{b},{c}"
                );
                return identity;
            }
        }
        assert!(
            Instant::now() < end,
            "step={step} samples={samples:?} current={value:?} frame={shown:?} covered={} parent_state={:?} first_pixels={:?}",
            row.covered,
            row.title
                .strip_prefix("AXN1 ")
                .and_then(|v| v.split_once(' '))
                .map(|(_, s)| s),
            sample.map(|p| [p[0], p[1], p[4], p[7], p[8], p[17]])
        );
        engine.browser_mut().wait(Duration::from_millis(12));
    }
}

#[test]
#[ignore = "real pinned offline peer run on macOS, exclusive local test port"]
fn navigate_cross_site_subframe_without_replacing_parent() {
    navigate(false);
}

#[test]
#[ignore = "real pinned offline peer run on macOS, exclusive local test port"]
fn navigate_after_an_observation_gap() {
    navigate(true);
}

fn navigate(skip: bool) {
    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    let (_server, work, mut engine) = product_fixture();
    let tab = engine.open_in("gecko", PARENT, true).unwrap();
    engine.set_page_focus(true);
    let identity = embedded(&mut engine, tab, "A 1 1", 0xff00ff, skip);
    one_fetch(PARENT);
    one_fetch(FIRST);
    let t = engine.browser().tab(tab).unwrap();
    let binding = t.binding.unwrap();
    let generation = t.nav.generation();
    assert!(generation > 0);
    press(&mut engine, tab, "enter", "", 0);
    let changed = embedded(&mut engine, tab, "B 2 1", 0x00ffff, false);
    assert_eq!(changed, identity);
    assert_eq!(engine.tabs().len(), 1);
    let t = engine.browser().tab(tab).unwrap();
    assert_eq!(t.binding, Some(binding));
    assert_eq!(t.nav.generation(), generation);
    assert!(t.panel.is_none() && t.nav.failure().is_none());
    drop(engine);
    for url in [PARENT, FIRST, SECOND] {
        one_fetch(url);
    }
    let log = std::fs::read_to_string(work.join("host.log")).unwrap();
    assert_eq!(product_startup(&log), (true, 0));
    let mut children = std::collections::BTreeSet::new();
    for site in ["one", "two", "motion"] {
        let suffix = format!("] [remoteType = webIsolated=http://{site}.localhost]");
        let child = log
            .lines()
            .filter_map(|line| line.split_once("I/ChildProcessLifecycle REMOTETYPE [childID = "))
            .find_map(|(_, data)| data.strip_suffix(&suffix))
            .expect("missing isolated local site")
            .parse::<u32>()
            .unwrap();
        assert!(children.insert(child) && child > 0);
        let receipt = format!("] [childID = {child}] [type = tab]");
        assert!(
            log.lines()
                .any(|l| l.contains(" ++PROCESS ") && l.ends_with(&receipt))
        );
    }
    println!("SUBFRAME same_parent=true isolated_sites=3 unique_fetches=3 moving_frames=true");
}
