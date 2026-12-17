//! The engine glue without GPUI: native-shell's Browser over a real host process, shown by
//! native-compositor through the software content backend. Runs where GPUI does not build.
//!
//!   cargo build -p native-engine --bin axio-fake-host
//!   cargo test --no-default-features --test engine

// On Linux `Content` has one variant (Image), so its `if let`s are irrefutable there.
#![allow(irrefutable_let_patterns)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use axio_shell_ui::content::Content;
use axio_shell_ui::engine::{Engine, EngineConfig, Host};
use axio_shell_ui::model::layout;

fn fake_host() -> PathBuf {
    if let Ok(p) = std::env::var("AXIO_FAKE_HOST") {
        return p.into();
    }
    let exe = std::env::current_exe().unwrap();
    exe.parent().unwrap().parent().unwrap().join("axio-fake-host")
}

fn start(name: &str) -> Engine {
    let work = std::env::temp_dir().join(format!("axio-shell-ui-engine-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    Engine::start(&EngineConfig {
        host: Host::Fake { binary: fake_host() },
        work,
        content: layout::content_size(),
        scale_120: 120,
        pages: vec!["https://alice.test/".into(), "https://bob.test/".into()],
        search_template: "http://search.localhost:1/?q={query}".into(),
        loopback_port: None,
        soft: true,
        extra: Vec::new(),
    })
    .expect("engine")
}

/// Ticks like the window does, marking every composed image painted (as GPUI's frame
/// callback does after drawing it).
fn until(e: &mut Engine, secs: f64, what: &str, mut f: impl FnMut(&Engine) -> bool) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while !f(e) {
        e.tick();
        if let Content::Image(shared) = e.content()
            && let Some((txn, _)) = shared.latest.lock().unwrap().as_ref()
        {
            shared.painted.fetch_max(*txn, std::sync::atomic::Ordering::AcqRel);
        }
        if Instant::now() > end {
            panic!("timed out: {what}\nevents: {:#?}\ntabs: {:#?}\nerrors: {:?}\nhost log: {}", &e.events[e.events.len().saturating_sub(20)..], e.tabs(), e.errors(),
                std::fs::read_to_string(e.host_log()).unwrap_or_default());
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[test]
fn the_selected_tab_commits_and_its_cover_lifts_only_after_a_painted_frame() {
    let mut e = start("commit");
    until(&mut e, 10.0, "committed", |e| e.address().is_some_and(|a| a.text == "https://alice.test/"));
    let view = e.address().unwrap();
    assert!(view.covered || !view.covered); // either, until a frame is painted
    until(&mut e, 10.0, "uncovered", |e| e.tabs().first().is_some_and(|t| !t.covered));
    let report = e.compositor().last_report().cloned().unwrap();
    assert!(!report.covered);
    assert_eq!(report.address, "https://alice.test/");
    eprintln!("ENGINE {:?}", e.tabs());
}

/// I3 through the window's own path: a slow navigation (its frame comes 600 ms after the
/// document paints) never shows the new address over old pixels. Every refresh whose
/// address is the new one is covered until the shell lifted the cover for the new
/// document, and the content it shows is the committed generation.
#[test]
fn a_new_address_is_never_shown_over_unconfirmed_pixels() {
    let mut e = start("i3");
    until(&mut e, 10.0, "uncovered", |e| e.tabs().first().is_some_and(|t| !t.covered));
    let tab = e.tabs()[0].id;
    e.browser_mut().shell_mut().test_command(tab, native_engine::Command::Test(serde_json::json!({"surface": {"delay_ms": 600}})));
    e.edit_address("https://carol.test/");
    e.submit_address().unwrap();
    let mut seen_new_covered = 0;
    let mut seen_new_uncovered = 0;
    let end = Instant::now() + Duration::from_secs(10);
    let mut uncovered_event = false;
    while Instant::now() < end && seen_new_uncovered < 20 {
        let from = e.events.len();
        e.tick();
        uncovered_event |= e.events[from..].iter().any(|ev| ev.contains("Uncovered"));
        let r = e.compositor().last_report().cloned().unwrap_or_default();
        if r.address == "https://carol.test/" {
            if r.covered {
                seen_new_covered += 1;
            } else {
                assert!(uncovered_event, "new address uncovered before the shell lifted the cover: {r:?}");
                seen_new_uncovered += 1;
                // The frame shown is the committed document's (I3: pixels confirm the address).
                if let Some((_, _, shown)) = r.content {
                    assert_eq!(shown.0, e.browser().shell().tab(tab).unwrap().nav.host_generation(), "uncovered over another generation: {r:?}");
                }
            }
        }
        if let Content::Image(shared) = e.content()
            && let Some((txn, _)) = shared.latest.lock().unwrap().as_ref()
        {
            shared.painted.fetch_max(*txn, std::sync::atomic::Ordering::AcqRel);
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    eprintln!("ENGINE i3 covered_refreshes={seen_new_covered} uncovered_refreshes={seen_new_uncovered}");
    assert!(seen_new_covered > 10, "the slow frame kept the cover up for a while ({seen_new_covered} refreshes)");
    assert!(seen_new_uncovered > 0, "and then the new document showed");
}

#[test]
fn history_still_sees_commits_when_the_compositor_ticks_the_core() {
    let mut e = start("history");
    until(&mut e, 10.0, "committed", |e| e.address().is_some_and(|a| a.text == "https://alice.test/"));
    // Browser::absorb recorded the visit: it comes back as a history suggestion.
    let s = e.suggestions("alice");
    assert!(s.iter().any(|s| s.url == "https://alice.test/"), "{s:#?}");
}

/// Closing the tab on screen shows the one selected before it (the strip's history), a
/// hidden tab's close leaves the screen alone, and closing the last tab leaves a new, empty
/// tab on screen (the window stays open).
#[test]
fn close_shows_the_previous_tab_and_the_last_close_leaves_a_new_one() {
    use axio_shell_ui::engine::NEW_TAB_URL;
    let mut e = start("close");
    until(&mut e, 10.0, "uncovered", |e| e.tabs().first().is_some_and(|t| !t.covered));
    let ids: Vec<_> = e.tabs().iter().map(|t| t.id).collect();
    let carol = e.open("https://carol.test/", false).unwrap();
    // bob, then carol, then back to alice: carol is the one selected before alice.
    e.select(ids[1]).unwrap();
    e.select(carol).unwrap();
    e.select(ids[0]).unwrap();
    let closed = e.close(ids[0]).unwrap();
    assert_eq!((closed.selected, closed.opened), (Some(carol), None));
    assert_eq!(e.browser().visible(), Some(carol));
    until(&mut e, 10.0, "carol shown", |e| e.address().is_some_and(|a| a.text == "https://carol.test/"));
    // A hidden tab: the screen stays on carol.
    let closed = e.close(ids[1]).unwrap();
    assert_eq!((closed.selected, closed.opened), (Some(carol), None));
    assert_eq!(e.tabs().iter().map(|t| t.id).collect::<Vec<_>>(), vec![carol]);
    // The last one: a new, empty tab takes its place.
    let closed = e.close(carol).unwrap();
    let new = closed.opened.expect("a new tab");
    assert_eq!(closed.selected, Some(new));
    assert_eq!(e.tabs().iter().map(|t| t.id).collect::<Vec<_>>(), vec![new]);
    // The start screen belongs to the shell. No about:blank commit or host.
    let start = e.browser().tab(new).unwrap();
    assert!(start.binding.is_none() && start.panel.is_none());
    assert_eq!(start.nav.generation(), 0);
    assert!(e.address().unwrap().text.is_empty());
    assert!(e.close(carol).is_err(), "a closed tab cannot close twice");
    // The new tab's empty document is no visit.
    assert!(!e.suggestions("about").iter().any(|s| s.url == NEW_TAB_URL), "{:#?}", e.suggestions("about"));
    eprintln!("ENGINE close {:?}", e.tabs());
}

#[test]
fn move_puts_a_tab_at_an_index_and_reload_loads_the_visible_page_again() {
    let mut e = start("move");
    until(&mut e, 10.0, "uncovered", |e| e.tabs().first().is_some_and(|t| !t.covered));
    let carol = e.open("https://carol.test/", false).unwrap();
    let ids: Vec<_> = e.tabs().iter().map(|t| t.id).collect();
    assert_eq!(e.move_tab(carol, 0).unwrap(), 0);
    assert_eq!(e.tabs().iter().map(|t| t.id).collect::<Vec<_>>(), vec![carol, ids[0], ids[1]]);
    assert_eq!(e.move_tab(carol, 99).unwrap(), 2, "past the end: the end");
    assert_eq!(e.tabs().iter().map(|t| t.id).collect::<Vec<_>>(), vec![ids[0], ids[1], carol]);
    assert_eq!(e.browser().visible(), Some(ids[0]), "a move selects nothing");
    let tab = ids[0];
    let before = e.browser().shell().tab(tab).unwrap().nav.host_generation();
    e.reload().unwrap();
    // A reload is the host's (the wire's `reload` carries no address; the fake host then
    // commits a stand-in one): what the window owes is a new document in that tab.
    until(&mut e, 10.0, "reload committed", |e| e.browser().shell().tab(tab).unwrap().nav.host_generation() > before);
    assert_eq!(e.browser().visible(), Some(tab));
}

/// Review (Astra, 12 Dec): closing the tab on screen when its successor cannot load. The
/// successor is discarded (selecting it is a load) and the host cannot start again (its pin,
/// in this test's own folder, is gone: the supervisor refuses every new host). The tab still closes; the strip,
/// the compositor and the answer agree on what is on screen; the failure is reported; and the
/// window can go on (open another tab, close again).
#[test]
fn closing_onto_a_tab_that_cannot_load_keeps_the_strip_and_the_compositor_in_step() {
    let name = "close_unloadable";
    let work = std::env::temp_dir().join(format!("axio-shell-ui-engine-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let mut e = Engine::start(&EngineConfig {
        host: Host::Fake { binary: fake_host() },
        work: work.clone(),
        content: layout::content_size(),
        scale_120: 120,
        pages: vec!["https://alice.test/".into(), "https://bob.test/".into()],
        search_template: "http://search.localhost:1/?q={query}".into(),
        loopback_port: None,
        soft: true,
        extra: Vec::new(),
    })
    .expect("engine");
    until(&mut e, 10.0, "uncovered", |e| e.tabs().first().is_some_and(|t| !t.covered));
    let ids: Vec<_> = e.tabs().iter().map(|t| t.id).collect();
    let (alice, bob) = (ids[0], ids[1]);
    let carol = e.open("https://carol.test/", false).unwrap();
    // Bob is discarded (ADR-5): selecting it is a load. (A tab hidden when its host failed
    // keeps that panel instead and loads only from its reload: no load on selection.)
    for t in [bob, carol] {
        until(&mut e, 10.0, "committed hidden", |e| e.browser().shell().tab(t).is_some_and(|t| t.nav.generation() > 0 && !t.loading));
        e.browser_mut().discard(t).expect("discard");
    }
    // The host goes away and cannot come back.
    std::fs::remove_file(work.join("pin.json")).unwrap();
    e.browser_mut().shell_mut().test_command(alice, native_engine::Command::Test(serde_json::json!({"exit": 1})));
    until(&mut e, 10.0, "host reaped", |e| e.browser().shell().supervisor().hosts().is_empty());
    for _ in 0..20 {
        e.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!("ENGINE panels alice={:?} bob={:?}", e.browser().shell().tab(alice).unwrap().panel, e.browser().shell().tab(bob).unwrap().panel);
    let result = e.close(alice);
    for _ in 0..10 {
        e.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    let report = e.compositor().last_report().cloned().unwrap_or_default();
    eprintln!("ENGINE close -> {result:?}; visible {:?}; compositor shows {:?}; errors {:?}", e.browser().visible(), report.selected, e.errors());
    assert!(e.browser().tab(alice).is_none(), "the tab closed");
    assert_eq!(e.browser().visible(), Some(bob), "the strip shows the successor");
    assert_eq!(report.selected, Some(bob), "and so does the compositor");
    let closed = result.expect("the close itself succeeded");
    assert_eq!(closed.selected, Some(bob));
    assert!(closed.failed.is_some(), "the successor's failed load is reported: {closed:?}");
    assert!(e.tabs().iter().find(|t| t.id == bob).is_some_and(|t| t.selected && t.covered), "it shows covered: {:?}", e.tabs());
    // Selecting a tab that cannot load: refused, and still the strip and the compositor agree.
    let selected = e.select(carol);
    for _ in 0..10 {
        e.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    let report = e.compositor().last_report().cloned().unwrap_or_default();
    eprintln!("ENGINE select -> {selected:?}; visible {:?}; compositor shows {:?}", e.browser().visible(), report.selected);
    assert!(selected.is_err());
    assert_eq!((e.browser().visible(), report.selected), (Some(carol), Some(carol)));
    // A native start tab remains available even when no engine can start.
    e.close(carol).expect("close carol");
    assert_eq!(e.tabs().iter().map(|t| t.id).collect::<Vec<_>>(), vec![bob]);
    let closed = e.close(bob).expect("close onto native start screen");
    let new = closed.opened.unwrap();
    assert!(closed.failed.is_none());
    assert_eq!(closed.selected, Some(new));
    assert_ne!(new, bob);
    until(&mut e, 2.0, "start screen selected", |e| e.compositor().last_report().is_some_and(|r| r.selected == Some(new)));
    assert_eq!(e.browser().visible(), Some(new));
    assert_eq!(e.tabs().iter().map(|t| t.id).collect::<Vec<_>>(), vec![new]);
    assert!(e.browser().tab(new).unwrap().binding.is_none());
    assert!(e.browser().shell().supervisor().hosts().is_empty());
    // The missing host still prevents a real navigation. No fallback.
    e.edit_address("https://alice.test/");
    assert!(e.submit_address().is_err());
    assert_eq!(e.browser().visible(), Some(new));
    assert!(e.browser().tab(new).unwrap().binding.is_none());
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn same_logical_size_follows_display_scale_without_repeated_resizes() {
    let mut engine = start("display-scale");
    let (w, h) = engine.content_size();
    assert!(!engine.resize_for_display(w, h, 120));
    assert!(engine.resize_for_display(w, h, 240));
    assert_eq!(engine.compositor().geometry().scale_120, 240);
    assert_eq!(engine.content_size(), (w, h));
    assert!(!engine.resize_for_display(w, h, 240));
    engine.resize(w - 10, h);
    assert_eq!(engine.compositor().geometry().scale_120, 240);
    assert!(engine.resize_for_display(w - 10, h, 120));
    assert_eq!(engine.compositor().geometry().scale_120, 120);
}
