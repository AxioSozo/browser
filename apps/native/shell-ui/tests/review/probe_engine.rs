//! Review probes without GPUI: `Browser::absorb` (crates/native-shell) through the window's
//! engine glue, with the fake host.
//!
//!   cargo test --no-default-features --test review_engine

#![allow(irrefutable_let_patterns)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use axio_shell_ui::content::Content;
use axio_shell_ui::engine::{Engine, EngineConfig, Host};
use axio_shell_ui::model::layout;
use native_shell::ShellEvent;

fn fake_host() -> PathBuf {
    if let Ok(p) = std::env::var("AXIO_FAKE_HOST") {
        return p.into();
    }
    let exe = std::env::current_exe().unwrap();
    exe.parent().unwrap().parent().unwrap().join("axio-fake-host")
}

fn start(name: &str) -> (Engine, PathBuf) {
    let work = std::env::temp_dir().join(format!("axio-shell-ui-review-engine-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let e = Engine::start(&EngineConfig {
        host: Host::Fake { binary: fake_host() },
        work: work.clone(),
        content: layout::content_size(),
        scale_120: 120,
        pages: vec!["https://alice.test/".into()],
        search_template: "http://search.localhost:1/?q={query}".into(),
        loopback_port: None,
        soft: true,
        extra: Vec::new(),
    })
    .expect("engine");
    (e, work)
}

fn tick(e: &mut Engine) {
    e.tick();
    if let Content::Image(shared) = e.content()
        && let Some((txn, _)) = shared.latest.lock().unwrap().as_ref()
    {
        shared.painted.fetch_max(*txn, std::sync::atomic::Ordering::AcqRel);
    }
}

fn until(e: &mut Engine, secs: f64, what: &str, mut f: impl FnMut(&Engine) -> bool) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while !f(e) {
        tick(e);
        assert!(Instant::now() < end, "timed out: {what}: {:?}", e.events);
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// Visits of `url` in identity 1's history (the browser's own store).
fn visits(e: &mut Engine, url: &str) -> u64 {
    e.browser_mut().histories().of(1).expect("history").place(url).expect("place").map_or(0, |p| p.visits)
}

/// `absorb` takes any `Vec<ShellEvent>` and, for a `Committed`, records the tab's current
/// address whatever the event's generation says. An event the core never emitted (a
/// replay, a stale one, one for a generation that does not exist) is a visit in history.
#[test]
fn e1_absorb_records_a_visit_for_a_commit_the_core_did_not_emit() {
    let (mut e, _work) = start("absorb");
    until(&mut e, 10.0, "committed", |e| e.address().is_some_and(|a| a.text == "https://alice.test/"));
    for _ in 0..5 {
        tick(&mut e);
    }
    let tab = e.tabs()[0].id;
    let generation = e.browser().shell().tab(tab).unwrap().nav.generation();
    let before = visits(&mut e, "https://alice.test/");
    // The same commit again (a caller that keeps events, or ticks through both paths).
    e.browser_mut().absorb(vec![ShellEvent::Committed { tab, generation }]);
    let replayed = visits(&mut e, "https://alice.test/");
    // A generation the tab never had.
    e.browser_mut().absorb(vec![ShellEvent::Committed { tab, generation: generation + 40 }]);
    let invented = visits(&mut e, "https://alice.test/");
    eprintln!(
        "REVIEW {}",
        serde_json::json!({"probe": "e1_absorb", "observed": {"committed_generation": generation,
            "visits_after_real_commit": before, "after_replay": replayed, "after_invented_generation": invented}})
    );
    assert_eq!(before, 1, "one real commit, one visit");
    assert_eq!((replayed, invented), (1, 1), "history counts only commits the core confirmed, once each");
}
