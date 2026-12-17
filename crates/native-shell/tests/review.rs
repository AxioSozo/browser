//! Regression tests from the M1 item 1 security review
//! (`docs/native/reviews/m1-shell-core-security.md`): each was a probe that failed at
//! `c1aeacc00`, inverted where it asserted the bug, and the re-check's `rn1` and `rn2` at
//! `48fb75866`.

mod support;

use std::time::{Duration, Instant};

use native_engine::schema::{Presentation, RequestDetail, RequestKind};
use native_engine::Command;
use native_shell::{origin, NavCause, Panel, ShellEvent, TabId, WindowRefusal};
use serde_json::json;
use support::*;

fn open(f: &mut Fx, url: &str, visible: bool) -> TabId {
    let tab = f.shell.open_tab(slot(), url, NavCause::User, visible).unwrap();
    f.committed(tab, 1);
    tab
}

/// Shows the tab's committed document: its paint is in, and a frame of it was shown.
fn uncover(f: &mut Fx, tab: TabId) {
    f.run_for(Duration::from_millis(80));
    let gen = f.tab(tab).nav.host_generation();
    f.shell.content_frame(f.target(tab), gen);
    f.until(|s, _| (!s.tab(tab).unwrap().cover.covered()).then_some(()));
}

/// Finding 2 (`rv2`). Three commits are read in one refresh: an agent's, the address the
/// user typed (collapsed away), then the page's own with its paint. The tab shows the
/// page's document; the typed address is not pending over it, at any refresh after a
/// commit applied.
#[test]
fn a_navigation_the_host_committed_never_stays_pending_over_another_document() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = open(&mut f, "https://evil.test/", true);
    uncover(&mut f, tab);
    let target = f.target(tab);
    f.shell.navigate(tab, "https://evil.test/spin", NavCause::Agent).unwrap();
    f.shell.navigate(tab, "https://bank.test/", NavCause::User).unwrap();
    assert_eq!(f.tab(tab).nav.pending().unwrap().url, "https://bank.test/");
    f.raw(
        tab,
        &[
            json!({"event": "commit", "target": target, "gen": 4, "nav": 0, "url": "https://evil.test/login", "secure_content": true}),
            json!({"event": "first_paint", "target": target, "gen": 4}),
        ],
    );
    // The shell's thread is late by a few refreshes: the reader has all three commits.
    std::thread::sleep(Duration::from_millis(150));
    let end = Instant::now() + Duration::from_secs(5);
    let mut states = Vec::new();
    while Instant::now() < end && f.tab(tab).nav.host_generation() < 4 {
        f.seen.extend(f.shell.tick());
        let t = f.tab(tab);
        states.push((t.nav.host_generation(), t.nav.pending().map(|p| p.url.clone()), t.cover.covered()));
        f.shell.wait(Duration::from_millis(5));
    }
    f.shell.content_frame(target, 4);
    f.until(|s, _| (!s.tab(tab).unwrap().cover.covered()).then_some(()));
    f.run_for(Duration::from_millis(300));
    let t = f.tab(tab);
    eprintln!("states {states:?}; committed {} pending {:?}", t.nav.url(), t.nav.pending().map(|p| &p.url));
    // Once any commit after the typed navigation applied, nothing is pending.
    for (gen, pending, _) in &states {
        assert!(*gen <= 1 || pending.is_none(), "{states:?}");
    }
    assert_eq!(t.nav.url(), "https://evil.test/login");
    assert!(!t.cover.covered() && t.accepts_input());
    assert!(t.nav.pending().is_none(), "pending {:?} over {}", t.nav.pending().map(|p| &p.url), t.nav.url());
}

/// Finding 3 (`rv3`, inverted). The page moves its own tab to `about:blank` and asks for
/// the camera there. The shell cannot name the origin the document inherited: the request
/// is refused without UI, never shown as `null`.
#[test]
fn a_request_from_about_blank_of_unknown_creator_is_refused_without_ui() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = open(&mut f, "https://evil.test/", true);
    uncover(&mut f, tab);
    let target = f.target(tab);
    f.raw(
        tab,
        &[
            json!({"event": "commit", "target": target, "gen": 2, "nav": 0, "url": "about:blank", "secure_content": false}),
            json!({"event": "first_paint", "target": target, "gen": 2}),
            json!({"event": "permission_request", "target": target, "gen": 2, "req": 9, "kind": "camera"}),
        ],
    );
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::Refused { req: 9, .. })).then_some(()));
    assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::Prompt { .. })), "{:?}", f.seen);
    f.wait_for_command(|_, c| c["cmd"] == "answer" && c["req"] == 9 && c["allow"] == false);
    // Nothing is left shown: the next request of its kind is handled the same way.
    f.raw(tab, &[json!({"event": "permission_request", "target": target, "gen": 2, "req": 10, "kind": "camera"})]);
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::Refused { req: 10, .. })).then_some(()));
}

/// The `NewWindow` prompt for `opener`: its request id, document generation and origin.
fn window_prompt(f: &mut Fx, req: u64) -> (u64, u64, String) {
    f.until(|_, e| {
        e.iter().find_map(|e| match e {
            ShellEvent::Prompt { kind: RequestKind::NewWindow, req: r, generation, origin, .. } if *r == req => {
                Some((*r, *generation, origin.clone()))
            }
            _ => None,
        })
    })
}

/// Finding 3: a window the shell opened for evil.test's document starts on `about:blank`;
/// its request is asked under evil.test, the origin the window's prompt was shown with.
#[test]
fn a_window_opened_for_a_page_asks_under_its_openers_origin() {
    let mut f = fx(&[], Presentation::Frames);
    let opener = open(&mut f, "https://evil.test/", true);
    let target = f.target(opener);
    f.raw(
        opener,
        &[json!({"event": "new_window", "target": target, "gen": 1, "req": 7, "url": "about:blank", "user_gesture": true})],
    );
    let (req, generation, origin) = window_prompt(&mut f, 7);
    assert_eq!((generation, origin.as_str()), (1, "https://evil.test"));
    let popup = f.shell.open_window(opener, req, generation, true).unwrap();
    f.wait_for_command(|_, c| c["cmd"] == "answer" && c["req"] == 7 && c["allow"] == true);
    // Answered: the same prompt opens no second window.
    assert_eq!(f.shell.open_window(opener, req, generation, true), Err(WindowRefusal::NotShown));
    f.committed(popup, 1);
    let popup_target = f.target(popup);
    assert_eq!(f.tab(popup).nav.origin(), "null");
    f.raw(
        popup,
        &[json!({"event": "permission_request", "target": popup_target, "gen": 1, "req": 5, "kind": "camera"})],
    );
    let (kind, origin) = f.until(|_, e| {
        e.iter().find_map(|e| match e {
            ShellEvent::Prompt { req: 5, kind, origin, .. } => Some((*kind, origin.clone())),
            _ => None,
        })
    });
    assert_eq!((kind, origin.as_str()), (RequestKind::Permission, "https://evil.test"));
    let create = f.wait_for_command(|_, c| c["cmd"] == "create" && c["target"] == popup_target);
    assert_eq!(create["cause"], "restore", "a page's window is never the user's or an agent's load");
    assert_eq!(create["url"], "about:blank", "the address the request named");
}

/// Re-check new problem 1 (`rn1`, inverted). evil.test's document asks for a window, and
/// its tab commits bank.test; both are read in one tick, which shows the prompt (asked
/// under evil.test) and closes it. The window can no longer be opened: not for the
/// request, not under bank.test, and never with a guessed request or generation.
#[test]
fn a_window_never_inherits_the_origin_of_a_document_that_committed_after_its_request() {
    let mut f = fx(&[], Presentation::Frames);
    let opener = open(&mut f, "https://evil.test/", true);
    uncover(&mut f, opener);
    let target = f.target(opener);
    f.raw(
        opener,
        &[
            json!({"event": "new_window", "target": target, "gen": 1, "req": 7, "url": "about:blank", "user_gesture": true}),
            json!({"event": "commit", "target": target, "gen": 2, "nav": 0, "url": "https://bank.test/", "secure_content": true}),
            json!({"event": "first_paint", "target": target, "gen": 2}),
        ],
    );
    std::thread::sleep(Duration::from_millis(150));
    let end = Instant::now() + Duration::from_secs(5);
    let (asked_under, generation, batch) = loop {
        let batch = f.shell.tick();
        f.seen.extend(batch.iter().cloned());
        let prompt = batch.iter().find_map(|e| match e {
            ShellEvent::Prompt { kind: RequestKind::NewWindow, origin, generation, .. } => {
                Some((origin.clone(), *generation))
            }
            _ => None,
        });
        if let Some((origin, generation)) = prompt {
            break (origin, generation, batch);
        }
        assert!(Instant::now() < end, "no new-window prompt; events: {:#?}", f.seen);
        f.shell.wait(Duration::from_millis(5));
    };
    assert_eq!((asked_under.as_str(), generation), ("https://evil.test", 1));
    assert!(
        batch.iter().any(|e| matches!(e, ShellEvent::PromptClosed { kind: RequestKind::NewWindow, .. })),
        "{batch:?}"
    );
    assert_eq!(f.tab(opener).nav.url(), "https://bank.test/");
    let tabs = f.shell.tabs().count();
    // The front end acts on the prompt the moment tick() returned it.
    f.shell.answer(opener, RequestKind::NewWindow, true);
    assert_eq!(f.shell.open_window(opener, 7, 1, true), Err(WindowRefusal::NotShown));
    assert_eq!(f.shell.open_window(opener, 7, 2, true), Err(WindowRefusal::NotShown));
    assert_eq!(f.shell.tabs().count(), tabs, "no window opened");
    // The host was answered: refused, when the commit closed the prompt.
    f.wait_for_command(|_, c| c["cmd"] == "answer" && c["req"] == 7 && c["allow"] == false);
    // bank.test's own request for a window is shown under bank.test, generation 2.
    f.raw(
        opener,
        &[json!({"event": "new_window", "target": target, "gen": 2, "req": 8, "url": "about:blank", "user_gesture": true})],
    );
    let (req, generation, origin) = window_prompt(&mut f, 8);
    assert_eq!((generation, origin.as_str()), (2, "https://bank.test"));
    assert_eq!(f.shell.open_window(opener, 7, generation, true), Err(WindowRefusal::NotShown), "another request");
    assert_eq!(f.shell.open_window(opener, req, 1, true), Err(WindowRefusal::NotShown), "another document");
    assert!(f.shell.open_window(opener, req, generation, true).is_ok());
}

/// Re-check new problem 2 (`rn2`, inverted). A download whose file name is over its bound
/// is never shown under a cut name: that request is refused without UI, and its tab and
/// host go on. A dialog's message is treated the same.
#[test]
fn a_download_prompt_never_shows_a_cut_file_name() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = open(&mut f, "https://evil.test/", true);
    uncover(&mut f, tab);
    let target = f.target(tab);
    // Content-Disposition: attachment; filename="invoice.pdf<250 spaces>.exe"
    let sent = format!("invoice.pdf{}.exe", " ".repeat(250));
    f.raw(
        tab,
        &[
            json!({"event": "download_request", "target": target, "gen": 1, "req": 3, "filename": sent, "url": "https://evil.test/f"}),
            json!({"event": "dialog", "target": target, "gen": 1, "req": 4, "kind": "confirm", "message": "y".repeat(1025)}),
        ],
    );
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::Refused { req: 4, .. })).then_some(()));
    assert!(
        f.seen.iter().any(|e| matches!(e, ShellEvent::Refused { req: 3, kind: RequestKind::Download, .. })),
        "{:?}",
        f.seen
    );
    assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::Prompt { .. })), "{:?}", f.seen);
    f.wait_for_command(|_, c| c["cmd"] == "answer" && c["req"] == 3 && c["allow"] == false);
    f.wait_for_command(|_, c| c["cmd"] == "answer" && c["req"] == 4 && c["allow"] == false);
    assert_eq!(f.tab(tab).binding.map(|b| b.target), Some(target), "the tab goes on");
    assert!(f.tab(tab).panel.is_none());
    // A name within its bound is shown whole.
    let name = format!("invoice.pdf{}.exe", " ".repeat(240));
    f.raw(
        tab,
        &[json!({"event": "download_request", "target": target, "gen": 1, "req": 5, "filename": name, "url": "https://evil.test/f"})],
    );
    let shown = f.until(|_, e| {
        e.iter().find_map(|e| match e {
            ShellEvent::Prompt { req: 5, detail: RequestDetail::Download { filename, .. }, .. } => {
                Some(filename.clone())
            }
            _ => None,
        })
    });
    assert_eq!(shown, name);
}

/// Finding 5 (`rv5`, inverted). The host dies; the user loads b.test in the tab; the
/// compositor's callback for a frame of the old host's document 1 arrives after the tab
/// moved to the new host. It names the old target and is ignored: the cover lifts only on
/// a frame of the new binding.
#[test]
fn a_frame_of_the_old_host_never_lifts_the_cover_of_the_new_one() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = open(&mut f, "https://a.test/", true);
    uncover(&mut f, tab);
    let old = f.target(tab);
    f.shell.test_command(tab, Command::Test(json!({"exit": 9})));
    f.until(|s, _| s.tab(tab).unwrap().panel.is_some().then_some(()));
    // While the old host is reaped the navigation waits for it (M1 WebKit review, finding 3).
    f.shell.navigate(tab, "https://b.test/", NavCause::User).unwrap();
    f.until(|s, _| s.tab(tab).unwrap().binding.is_some().then_some(()));
    let new = f.target(tab);
    assert_ne!(old, new);
    f.shell.content_frame(old, 1);
    // A late surface fault of the old binding does not end the new host either.
    f.shell.host_fault(old, "fence_timeout");
    f.committed(tab, 2);
    f.run_for(Duration::from_millis(300));
    assert!(f.tab(tab).cover.covered(), "the cover over b.test lifted without a frame of it");
    assert!(f.tab(tab).panel.is_none() && f.shell.supervisor().hosts().len() == 1);
    f.shell.content_frame(new, 1);
    f.until(|s, _| (!s.tab(tab).unwrap().cover.covered()).then_some(()));
}

/// Finding 7 (`rv7`, inverted): addresses engines commit for ordinary pages.
#[test]
fn addresses_an_engine_commits_are_accepted() {
    for url in [r"https://a.test/?q=a\b", r"https://a.test/#c\d", "about:blank#x", "about:blank?x"] {
        assert!(origin::parse(url).is_some(), "{url}");
    }
    let mut f = fx(&[], Presentation::Frames);
    let tab = open(&mut f, "https://a.test/", true);
    let target = f.target(tab);
    // location.hash = '\\' on an ordinary page.
    f.raw(tab, &[json!({"event": "url", "target": target, "gen": 1, "url": r"https://a.test/#\"})]);
    f.until(|s, _| (s.tab(tab).unwrap().nav.url() == r"https://a.test/#\").then_some(()));
    let blank = open(&mut f, "about:blank", true);
    let target = f.target(blank);
    f.raw(blank, &[json!({"event": "url", "target": target, "gen": 1, "url": "about:blank#x"})]);
    f.until(|s, _| (s.tab(blank).unwrap().nav.url() == "about:blank#x").then_some(()));
    assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::TabFault { .. })), "{:?}", f.seen);
}

/// Finding 4 in the shell: an address over 8,192 units ends its tab only.
#[test]
fn an_overlong_address_ends_only_its_tab() {
    let mut f = fx(&[], Presentation::Frames);
    let a = open(&mut f, "https://a.test/", true);
    let b = open(&mut f, "https://b.test/", true);
    let target = f.target(a);
    let long = format!("https://a.test/?{}", "x".repeat(8192));
    f.raw(a, &[json!({"event": "url", "target": target, "gen": 1, "url": long})]);
    f.until(|s, _| (s.tab(a).unwrap().panel == Some(Panel::TabFault("url_too_long".into()))).then_some(()));
    assert_eq!(f.tab(a).nav.url(), "https://a.test/");
    f.shell.navigate(b, "https://b.test/2", NavCause::User).unwrap();
    f.committed(b, 2);
    assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::HostFailed { .. })));
}

/// Chromium host review (`m1-chromium-host-security`, re-check): a failed load is an `error`
/// commit whose `url` is the address the page chose. The shell takes it as an opaque
/// document: no origin from that address, no fault for an address it would not show as
/// committed, and a request from it is refused without UI.
#[test]
fn an_error_commit_is_opaque_whatever_address_the_page_chose() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = open(&mut f, "https://evil.test/", true);
    uncover(&mut f, tab);
    let target = f.target(tab);
    f.raw(
        tab,
        &[
            json!({"event": "commit", "target": target, "gen": 2, "nav": 0, "url": "https://bank.test/login",
                   "secure_content": true, "error": -102}),
            json!({"event": "first_paint", "target": target, "gen": 2}),
        ],
    );
    f.committed(tab, 2);
    let t = f.tab(tab);
    assert_eq!((t.nav.url(), t.nav.origin(), t.nav.secure()), ("https://bank.test/login", "null", false));
    assert_eq!((t.nav.error(), t.nav.request_origin()), (Some(-102), None));
    f.raw(tab, &[json!({"event": "permission_request", "target": target, "gen": 2, "req": 9, "kind": "camera"})]);
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::Refused { req: 9, .. })).then_some(()));
    assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::Prompt { req: 9, .. })));
    // A scheme the shell never shows as committed ends nothing when it is an error commit.
    f.raw(
        tab,
        &[json!({"event": "commit", "target": target, "gen": 3, "nav": 0, "url": "nosuch-scheme:foo",
                 "secure_content": false, "error": -302})],
    );
    f.committed(tab, 3);
    assert_eq!((f.tab(tab).nav.url(), f.tab(tab).nav.origin()), ("nosuch-scheme:foo", "null"));
    assert!(f.tab(tab).panel.is_none());
    assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::TabFault { .. })));
    // The same address without `error` is still a fault of the tab.
    f.raw(
        tab,
        &[json!({"event": "commit", "target": target, "gen": 4, "nav": 0, "url": "nosuch-scheme:foo", "secure_content": false})],
    );
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::TabFault { tab: t, reason } if *t == tab && reason == "commit_url_not_allowed")).then_some(()));
}
