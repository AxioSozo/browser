//! Headless proofs of the compositor over the fake host: every refresh renders offscreen,
//! is read back, and is checked against the shell's record (`support::check`).

mod support;

use std::time::Duration;

use native_shell::{NavCause, ShellEvent};
use serde_json::json;
use support::*;

/// The first transaction that put a presented content frame of `(target, gen)` on screen.
fn first_presented(f: &Fx, target: u64, gen: u64) -> Option<u64> {
    f.c.stats().presented.iter().find(|(_, t, g, _)| *t == target && *g == (gen, gen)).map(|(txn, ..)| *txn)
}

/// The first uncovered frame after `txn` with document `committed` on screen. Until the host
/// commits, the old document may stay uncovered under the old address (I3 allows it), and a
/// slow run can refresh it more than once.
fn first_uncovered_after(f: &Fx, txn: u64, committed: u64) -> Option<u64> {
    f.frames.iter().find(|s| s.report.txn > txn && s.committed == committed && !s.report.covered).map(|s| s.report.txn)
}

#[test]
fn the_cover_never_lifts_before_a_frame_of_the_committed_document_is_presented() {
    let mut f = fx();
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    let target = f.target(tab);
    let first = first_presented(&f, target, 1).expect("gen 1 presented");
    let lifted = first_uncovered_after(&f, 0, 1).unwrap();
    assert!(lifted > first, "uncovered in txn {lifted}, frame first presented in txn {first}");

    // The host reports first_paint at once but its frame comes 400 ms later.
    f.surface(tab, json!({"delay_ms": 400}));
    let mark = f.frames.len();
    f.shell.navigate(tab, "https://b.test/", NavCause::User).unwrap();
    f.until(|f| (f.tab(tab).nav.host_generation() == 2).then_some(()));
    f.run_for(Duration::from_millis(250));
    assert!(f.frames[mark..].iter().filter(|s| s.committed == 2).all(|s| s.report.covered));
    assert!(first_presented(&f, target, 2).is_none(), "no frame of gen 2 exists yet");
    f.shown(tab);
    let presented = first_presented(&f, target, 2).expect("gen 2 presented");
    let lifted = first_uncovered_after(&f, f.frames[mark].report.txn, 2).unwrap();
    assert!(lifted > presented, "uncovered in txn {lifted}, frame first presented in txn {presented}");

    // No frame at all: first_paint alone never lifts it.
    f.surface(tab, json!({"delay_ms": 0, "frames": false}));
    f.shell.navigate(tab, "https://c.test/", NavCause::User).unwrap();
    f.until(|f| (f.tab(tab).nav.host_generation() == 3).then_some(()));
    f.until(|f| f.tab(tab).cover.painted().then_some(()));
    f.run_for(Duration::from_millis(400));
    assert!(f.frames.last().unwrap().report.covered && f.tab(tab).cover.covered());
    let mark = f.frames.last().unwrap().report.txn;
    f.surface(tab, json!({"frames": true, "paint": {"target": target, "gen": 3, "count": 1}}));
    f.shown(tab);
    let presented = first_presented(&f, target, 3).expect("gen 3 presented");
    assert!(presented > mark && first_uncovered_after(&f, mark, 3).unwrap() > presented);
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
    eprintln!("timing {}", f.c.timing().summary().json());
}

#[test]
fn no_old_pixel_shows_under_a_new_address() {
    let mut f = fx();
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    let target = f.target(tab);
    // After each commit the host paints four more frames of the previous document, and it
    // paints each new document before sending its commit.
    f.surface(tab, json!({"stale": 4, "early": true}));
    for (i, url) in ["https://b.test/", "https://c.test/x", "https://c.test/y", "https://d.test/"].iter().enumerate() {
        f.shell.navigate(tab, url, NavCause::User).unwrap();
        let gen = i as u64 + 2;
        f.until(|f| (f.tab(tab).nav.host_generation() == gen).then_some(()));
        f.shown(tab);
        // Late frames of the old document keep arriving: they must never show.
        f.surface(tab, json!({"paint": {"target": target, "gen": gen - 1, "count": 3}}));
        f.run_for(Duration::from_millis(80));
    }
    // Every refresh was checked by `check`; the scene withheld stale frames at most
    // transiently and the image never showed one.
    let shown_frames = f.frames.iter().filter(|s| !s.frames.is_empty()).count();
    if f.pixels {
        assert!(shown_frames > 0, "the image never showed a frame");
    }
    assert!(f.c.stats().releases > 0);
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
    eprintln!("stats {:?}", f.c.stats().withheld);
    eprintln!("timing {}", f.c.timing().summary().json());
}

#[test]
fn a_frame_from_a_previous_host_is_ignored() {
    let mut f = fx();
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    let old = f.target(tab);
    // The host queues frames of its document and dies with them in flight.
    f.surface(tab, json!({"paint": {"target": old, "gen": 1, "count": 3}}));
    f.shell.test_command(tab, native_engine::Command::Test(json!({"abort": true})));
    f.until_for(5, |f| f.seen.iter().any(|e| matches!(e, ShellEvent::HostFailed { .. })).then_some(()));
    // The restart plan (or the user's reload once the host is reaped) loads the tab in a
    // new host: a new target id.
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while f.tab(tab).binding.is_none_or(|b| b.target == old) {
        assert!(std::time::Instant::now() < end, "never rebound: {:?}", f.seen);
        if f.tab(tab).binding.is_none() {
            let _ = f.shell.reload(tab, NavCause::User);
        }
        f.run_for(Duration::from_millis(20));
    }
    f.shown(tab);
    let new = f.target(tab);
    assert_ne!(new, old);
    // The shell ignores a presentation report for the old binding.
    f.shell.content_frame(old, 1);
    // Nothing of the old binding was in any scene after the rebind.
    let rebound = f.frames.iter().position(|s| s.target == Some(new)).unwrap();
    assert!(f.frames[rebound..].iter().all(|s| s.report.content.is_none_or(|(t, ..)| t == new)));
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
}

#[test]
fn hidden_tabs_present_nothing() {
    let mut f = fx();
    let a = f.open("https://a.test/", true);
    f.shown(a);
    let b = f.open("https://b.test/", false);
    let tb = f.target(b);
    let ta = f.target(a);
    // B paints while hidden (a misbehaving host): accepted, retired, never shown.
    f.surface(b, json!({"paint_hidden": true}));
    for _ in 0..5 {
        f.surface(b, json!({"paint": {"target": tb, "gen": 1, "count": 2}}));
        f.run_for(Duration::from_millis(60));
    }
    let stats = f.c.stats().clone();
    assert!(stats.hidden_presents > 0, "the hidden host's frames never reached the receiver");
    assert!(f.frames.iter().all(|s| s.report.content.is_none_or(|(t, ..)| t == ta)));
    assert!(f.tab(b).cover.covered(), "a hidden tab's cover lifted without a presented frame");
    if f.pixels && ta % 6 != tb % 6 {
        assert!(f.frames.iter().all(|s| s.frames.iter().all(|(t, _)| *t == ta % 6)));
    }
    // Selected, B shows its own document and only then lifts its cover.
    let mark = f.frames.last().unwrap().report.txn;
    f.c.select(&mut f.shell, b);
    f.shown(b);
    let presented = first_presented(&f, tb, 1).expect("b presented");
    assert!(presented > mark);
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
}

/// Presentation timing: FRAME received by the surface thread → the backend's presentation
/// callback for the transaction that first showed it, over a steady 60 Hz stream.
#[test]
fn presentation_timing() {
    let mut f = fx();
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    let target = f.target(tab);
    let before = f.c.timing().samples().len();
    f.surface(tab, json!({"paint": {"target": target, "gen": 1, "count": 240}}));
    f.until_for(10, |f| (f.c.timing().samples().len() >= before + 200).then_some(()));
    let summary = f.c.timing().summary();
    eprintln!("backend {} timing {}", f.c.backend_name(), summary.json());
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
}
