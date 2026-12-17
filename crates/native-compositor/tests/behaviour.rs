//! Remote layer (§17a), recovery (§16) and input routing (§11) over the fake host, headless.

mod support;

use std::time::Duration;

use native_compositor::input::{Routed, Shortcut, MOD_CONTROL, MOD_META};
use native_engine::schema::Presentation;
use native_shell::NavCause;
use native_surface::wire::{Key, KeyKind};
use serde_json::json;
use support::*;

#[test]
fn remote_layer_commit_ack_waits_for_the_compositor_to_commit_the_cover() {
    // The headless backends have no remote layer: the self-test is answered for them, the
    // scene still carries the id, and the rules are the same.
    let (mut f, _) = remote_fx(Ok(()), &["--layer", "manual"], None);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    // The shell alone sees the commit but holds commit_ack: the compositor has not yet
    // committed a transaction with the cover and the new address.
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while f.tab(tab).nav.host_generation() == 0 {
        assert!(std::time::Instant::now() < end, "no commit");
        f.shell_only(Duration::from_millis(5));
    }
    f.shell_only(Duration::from_millis(150));
    assert!(!f.commands().iter().any(|c| c["cmd"] == "commit_ack"), "commit_ack before the cover was committed");
    // One refresh: the covered transaction with the new address is committed and flushed,
    // and only then does the ack go out.
    f.step();
    let shown = f.frames.last().unwrap().clone();
    assert!(shown.report.covered && shown.report.address == "https://a.test/");
    f.until(|f| f.commands().iter().any(|c| c["cmd"] == "commit_ack").then_some(()));
    // Painted and acknowledged, but this binding has published no layer: covered.
    let mark = f.frames.len();
    f.run_for(Duration::from_millis(300));
    assert!(f.tab(tab).cover.painted() && f.tab(tab).cover.covered());
    assert!(f.frames[mark..].iter().all(|s| s.report.covered && s.report.remote.is_none()));
    // The host publishes its layer: the cover lifts over it.
    f.layer(tab, 0x5a17);
    f.until(|f| f.frames.last().is_some_and(|s| !s.report.covered && s.report.remote == Some(0x5a17)).then_some(()));
}

/// The backend's own self-test decides: macOS (CALayerHost) shows the host's layer; a
/// backend without a remote layer starts no remote-layer engine at all.
#[test]
fn the_backends_remote_layer_self_test_decides_whether_an_engine_starts() {
    let mut f = fx_with(Presentation::RemoteLayer);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    match f.c.remote_layer() {
        Ok(()) => {
            f.until(|f| f.frames.last().is_some_and(|s| !s.report.covered && s.report.remote.is_some()).then_some(()));
        }
        Err(reason) => {
            assert!(reason.starts_with("private_api_missing"), "{reason}");
            f.run_for(Duration::from_millis(300));
            assert!(f.frames.iter().all(|s| s.report.covered && s.report.remote.is_none()));
            assert!(f.tab(tab).binding.is_none() && f.shell.supervisor().hosts().is_empty());
        }
    }
    eprintln!("remote layer: {:?}", f.c.remote_layer());
}

#[test]
fn a_recovery_keeps_every_cover_as_it_was() {
    let mut f = fx();
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    // Uncovered before: uncovered after, the same document's frame back on screen.
    f.c.recover();
    f.run_for(Duration::from_millis(100));
    let last = f.frames.last().unwrap();
    assert!(!last.report.covered && last.report.content.is_some_and(|(_, _, g)| g == (1, 1)), "{last:?}");
    if f.pixels {
        assert!(!last.cover && !last.frames.is_empty(), "{last:?}");
    }
    // Covered before (a commit whose frame has not come): covered after, and the
    // recovery does not lift it.
    f.surface(tab, json!({"frames": false}));
    f.shell.navigate(tab, "https://b.test/", NavCause::User).unwrap();
    f.until(|f| (f.tab(tab).nav.host_generation() == 2).then_some(()));
    f.run_for(Duration::from_millis(100));
    let mark = f.frames.len();
    for _ in 0..3 {
        f.c.recover();
        f.run_for(Duration::from_millis(50));
    }
    assert!(f.frames[mark..].iter().all(|s| s.report.covered && s.cover));
    let target = f.target(tab);
    f.surface(tab, json!({"frames": true, "paint": {"target": target, "gen": 2, "count": 1}}));
    f.shown(tab);
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
}

fn key(code: u32, modifiers: u32) -> Key {
    Key {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        timestamp_ns: 0,
        modifiers,
        code,
        native_code: 0,
        kind: KeyKind::Down,
        text: vec![],
    }
}

#[test]
fn input_reaches_only_a_page_that_shows_its_committed_document_and_never_takes_shortcuts() {
    let mut f = fx();
    let command = if cfg!(target_os = "macos") { MOD_META } else { MOD_CONTROL };
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    // Before anything shows: dropped.
    f.step();
    assert!(matches!(f.c.key(&f.shell, key(0x07_0004, 0)), Routed::Dropped(_)));
    f.shown(tab);
    // Reserved shortcuts are the shell's, whatever the page.
    assert_eq!(f.c.key(&f.shell, key(0x07_0017, command)), Routed::Shell(Shortcut::NewTab));
    assert_eq!(f.c.key(&f.shell, key(0x07_000F, command)), Routed::Shell(Shortcut::FocusAddress));
    assert_eq!(f.c.key(&f.shell, key(0x07_002B, MOD_CONTROL)), Routed::Shell(Shortcut::NextTab));
    // A plain key reaches the page with the generation the user saw.
    match f.c.key(&f.shell, key(0x07_0004, 0)) {
        Routed::Page { document_generation, .. } => assert_eq!(document_generation, 1),
        other => panic!("{other:?}"),
    }
    // A navigation covers the page: input is dropped until its document shows.
    f.surface(tab, json!({"delay_ms": 300}));
    f.shell.navigate(tab, "https://b.test/", NavCause::User).unwrap();
    f.until(|f| (f.tab(tab).nav.host_generation() == 2).then_some(()));
    f.step();
    assert!(matches!(f.c.key(&f.shell, key(0x07_0004, 0)), Routed::Dropped(_)));
    f.shown(tab);
    match f.c.key(&f.shell, key(0x07_0004, 0)) {
        Routed::Page { document_generation, .. } => assert_eq!(document_generation, 2),
        other => panic!("{other:?}"),
    }
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
}
