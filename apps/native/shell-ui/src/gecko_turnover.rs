//! Same-site turnover with a real, independently supervised Mozilla host.
//! The software compositor verifies the pixels without a display. This is
//! complementary to the AppKit test and cannot claim window presentation.
use super::*;
use native_shell::core::Binding;
use std::collections::BTreeSet;

const PAGE: &str = "http://motion.localhost:18080/fixture.html";
const TABS: usize = 13;
#[path = "gecko_footprint.rs"]
mod footprint;

fn requests(expected: usize) {
    let count = crate::fixtures::requests()
        .iter()
        .filter(|r| format!("http://{}{}", r.host, r.path) == PAGE)
        .inspect(|r| assert_eq!(crate::fixtures::engine_of(&r.user_agent, &r.ch_ua), "gecko"))
        .count();
    assert_eq!(count, expected, "missing navigation or automatic reload");
}

fn binding(engine: &Engine, id: TabId) -> (Binding, u64) {
    let t = engine.browser().tab(id).expect("tab disappeared");
    assert_eq!(t.slot.engine, "gecko");
    assert!(t.panel.is_none() && t.nav.failure().is_none());
    let bound = t.binding.expect("tab detached");
    assert!(engine.browser().shell().supervisor().is_ready(bound.host));
    (bound, t.nav.generation())
}

fn resume(
    run: &mut Observation,
    engine: &mut Engine,
    tab: TabId,
    expected: (Binding, u64),
    before: Motion,
    state: InputState,
) -> Motion {
    engine.select(tab).expect("cannot return to original tab");
    let now = expect_motion(run, engine, tab, PAGE, state);
    assert_eq!(binding(engine, tab), expected);
    assert_eq!(now.document, before.document);
    assert!(now.frames > before.frames && now.counter > before.counter);
    assert!(now.hidden > before.hidden, "page never saw a tab switch");
    now
}

#[test]
#[ignore = "real pinned offline peer run on macOS, exclusive local test port"]
fn retain_form_during_same_site_turnover() {
    turnover(2, false);
}

/// Cross the rolling child-ID window with at most thirteen tabs. The same
/// host, first document, field marker and test server must survive throughout.
#[test]
#[ignore = "extended real Gecko rotation on macOS, exclusive local test port"]
fn retain_form_beyond_child_id_window() {
    turnover(11, true);
}

#[cfg(all(feature = "offline-gecko-reopen", debug_assertions))]
#[test]
#[ignore = "real, pinned macOS Gecko and exclusive local fixture port"]
fn track_surface_retirement_short() {
    turnover(2, true);
}

#[cfg(all(feature = "offline-gecko-reopen", debug_assertions))]
#[test]
#[ignore = "long real macOS Gecko run on the exclusive local fixture port"]
fn track_surface_retirement_long() {
    turnover(44, true);
}

fn turnover(rounds: usize, measure: bool) {
    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    let (_server, work, mut engine) = product_fixture();
    let mut run = Observation::new();
    let original = engine.open_in("gecko", PAGE, true).unwrap();
    engine.set_page_focus(true);
    let initial = expect_motion(&mut run, &mut engine, original, PAGE, InputState::Empty);
    let pinned = binding(&engine, original);
    press(&mut engine, original, "tab", "", 0);
    expect_motion(&mut run, &mut engine, original, PAGE, InputState::Focused);
    type_fixture_marker(&mut engine);
    let mut kept = expect_motion(&mut run, &mut engine, original, PAGE, InputState::Typed);
    assert_eq!(kept.document, initial.document);
    let mut documents = BTreeSet::from([kept.document]);
    let mut targets = BTreeSet::from([pinned.0.target]);
    if measure {
        footprint::record(&mut engine, &run, 0, 1);
    }
    for round in 1..=rounds {
        let mut pages = Vec::new();
        for _ in 1..TABS {
            let tab = engine.open_in("gecko", PAGE, true).unwrap();
            let m = expect_motion(&mut run, &mut engine, tab, PAGE, InputState::Empty);
            let attached = binding(&engine, tab);
            assert_eq!(attached.0.host, pinned.0.host);
            assert!(targets.insert(attached.0.target));
            assert!(documents.insert(m.document));
            pages.push((tab, attached, m));
            requests(documents.len());
        }
        assert_eq!(engine.tabs().len(), TABS);
        if measure {
            footprint::record(&mut engine, &run, round, TABS);
        }
        kept = resume(
            &mut run,
            &mut engine,
            original,
            pinned,
            kept,
            InputState::Restored,
        );
        for &(tab, attached, previous) in &pages {
            resume(
                &mut run,
                &mut engine,
                tab,
                attached,
                previous,
                InputState::Empty,
            );
        }
        kept = resume(
            &mut run,
            &mut engine,
            original,
            pinned,
            kept,
            InputState::Restored,
        );
        for (tab, _, _) in pages {
            let closed = engine.close(tab).expect("close existing background tab");
            assert!(closed.failed.is_none() && closed.opened.is_none());
            assert_eq!(closed.selected, Some(original));
        }
        if measure {
            footprint::record(&mut engine, &run, round, 1);
        }
        let after = expect_motion(&mut run, &mut engine, original, PAGE, InputState::Restored);
        assert_eq!(binding(&engine, original), pinned);
        assert_eq!((after.document, after.hidden), (kept.document, kept.hidden));
        assert!(after.frames > kept.frames && after.counter > kept.counter);
        kept = after;
        assert_eq!(engine.tabs().len(), 1);
        requests(documents.len());
        println!(
            "TURNOVER round={round} tabs={TABS} distinct={} marker=true reloads=0",
            documents.len()
        );
    }
    assert_eq!(documents.len(), 1 + rounds * (TABS - 1));
    assert!(engine.errors().is_empty());
    drop(engine);
    let log = std::fs::read_to_string(work.join("host.log")).unwrap();
    assert_eq!(product_startup(&log), (true, 0));
    assert_eq!(
        log.lines().filter(|l| l.starts_with("AXP1 busy ")).count(),
        0
    );
    assert!(
        log.lines()
            .any(|l| l.starts_with("AXP1 complete ") && l.ends_with("host_clean=true"))
    );
    requests(documents.len());
}

/// A hidden link must not take focus, replace the foreground page, or
/// auto-load a rejected document when another renderer slot becomes free.
#[test]
#[ignore = "real pinned offline peer run on macOS, exclusive local test port"]
fn retain_active_input_when_hidden_site_is_refused() {
    use crate::fixtures::delayed;

    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    let (_server, _work, mut engine) = product_fixture();
    let mut run = Observation::new();
    let first = engine.open_in("gecko", PAGE, true).unwrap();
    engine.set_page_focus(true);
    let initial = expect_motion(&mut run, &mut engine, first, PAGE, InputState::Empty);
    let original = binding(&engine, first);
    press(&mut engine, first, "tab", "", 0);
    expect_motion(&mut run, &mut engine, first, PAGE, InputState::Focused);
    type_fixture_marker(&mut engine);
    let mut active = expect_motion(&mut run, &mut engine, first, PAGE, InputState::Typed);
    assert_eq!(initial.document, active.document);

    let mut others = Vec::new();
    let mut pending = None;
    for label in ["one", "two", "three", "four", "five", "wait"] {
        let url = format!("http://{label}.localhost:18080/fixture.html");
        // The last tab can adopt a prelaunch just as it is refused. Hold
        // the HTTP response through a full foreground observation, so the
        // initial web process has time to settle before the site switch.
        // Still require a direct refusal independently in the process log.
        let last = url == delayed::URL;
        let mut held = last.then(delayed::hold);
        let tab = engine.open_in("gecko", &url, false).unwrap();
        let start = Instant::now();
        loop {
            let arrived = held.is_some()
                && crate::fixtures::requests()
                    .iter()
                    .any(|r| format!("http://{}{}", r.host, r.path) == url);
            let frame = expect_motion(&mut run, &mut engine, first, PAGE, InputState::Typed);
            assert_eq!(binding(&engine, first), original);
            assert_eq!(
                (frame.document, frame.hidden),
                (active.document, active.hidden)
            );
            assert!(frame.counter > active.counter && frame.frames > active.frames);
            active = frame;
            assert_eq!(engine.browser().visible(), Some(first));
            let t = engine.browser().tab(tab).unwrap();
            assert!(!t.visible && t.panel.is_none());
            let peer = t.binding.expect("background target lost");
            assert_eq!(peer.host, original.0.host);
            if let Some((release, done)) = &held {
                assert!(t.cover.covered() && t.nav.generation() == 0);
                assert_eq!(t.nav.pending().map(|p| p.url.as_str()), Some(url.as_str()));
                assert!(t.nav.first_page_retry().is_none());
                if !arrived {
                    assert!(
                        start.elapsed() < Duration::from_secs(8),
                        "missing held request"
                    );
                    continue;
                }
                one_fetch(&url);
                release.send(()).expect("pending background response");
                done.recv_timeout(Duration::from_secs(2))
                    .expect("fixture response sent");
                held = None;
                continue;
            }
            if last && t.nav.first_page_retry() == Some(&url) {
                assert!(t.nav.url().is_empty() && !t.nav.secure() && t.nav.generation() == 0);
                assert!(t.cover.covered());
                pending = Some((tab, peer, url));
                break;
            }
            if !last && t.nav.url() == url && t.nav.generation() > 0 {
                one_fetch(&url);
                others.push((tab, binding(&engine, tab), url));
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "background step {label} generation={} retry={} loading={}",
                t.nav.generation(),
                t.nav.first_page_retry().is_some(),
                t.loading
            );
        }
    }
    let (tab, target, url) = pending.unwrap();
    one_fetch(&url);
    let (last, _, _) = others.pop().unwrap();
    assert!(engine.close(last).unwrap().failed.is_none());
    let before = expect_motion(&mut run, &mut engine, first, PAGE, InputState::Typed);
    assert_eq!(
        (before.document, before.hidden),
        (active.document, active.hidden)
    );
    engine.select(tab).unwrap();
    engine.tick();
    let waiting = engine.browser().tab(tab).unwrap();
    assert_eq!(waiting.binding, Some(target));
    assert_eq!(waiting.nav.first_page_retry(), Some(url.as_str()));
    assert_eq!(waiting.nav.generation(), 0);
    one_fetch(&url);
    engine.reload().unwrap();
    expect_motion(&mut run, &mut engine, tab, &url, InputState::Empty);
    assert_eq!(binding(&engine, tab).0, target);
    let hits = crate::fixtures::requests();
    let retry: Vec<_> = hits
        .iter()
        .filter(|r| format!("http://{}{}", r.host, r.path) == url)
        .collect();
    assert_eq!(retry.len(), 2);
    assert!(
        retry
            .iter()
            .all(|r| crate::fixtures::engine_of(&r.user_agent, &r.ch_ua) == "gecko")
    );
    for (other, info, page) in others {
        engine.select(other).unwrap();
        expect_motion(&mut run, &mut engine, other, &page, InputState::Empty);
        assert_eq!(binding(&engine, other), info);
        one_fetch(&page);
    }
    resume(
        &mut run,
        &mut engine,
        first,
        original,
        before,
        InputState::Restored,
    );
    one_fetch(PAGE);
    assert!(engine.errors().is_empty());
    println!(
        "BACKGROUND visible_marker=true focus_intact=true background_sites=6 held=1 refused=1 explicit_retry=1"
    );
}
