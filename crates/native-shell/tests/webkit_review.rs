//! Regression tests from the M1 WebKit security review
//! (`docs/native/reviews/m1-webkit-mac-security.md`), over the fake host: an open right
//! after `stop_idle_hosts` (finding 3) and a navigation the host refuses (the shell gap).
//! The WebKit helper's own findings are in `native-compositor/tests/webkit.rs`.

mod support;

use std::time::{Duration, Instant};

use native_engine::schema::Presentation;
use native_engine::Command;
use native_shell::nav::FailureKind;
use native_shell::{NavCause, TabId};
use serde_json::json;
use support::*;

fn host_pid(f: &Fx, tab: TabId) -> i32 {
    let host = f.tab(tab).binding.unwrap().host;
    f.shell.supervisor().host_pid(host).unwrap()
}

/// Finding 3. The last tab closes, `stop_idle_hosts` asks its host to quit, and the user
/// opens a tab at once: the open is accepted, waits for the reap and loads in a new host.
/// At `aae773f74` it was refused (`Err(Reaping)`) and the tab removed, 4 of 4 times.
#[test]
fn an_open_right_after_stop_idle_hosts_waits_for_the_reap() {
    let mut f = fx(&[], Presentation::Frames);
    let mut tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.committed(tab, 1);
    for round in 0..4 {
        let old = host_pid(&f, tab);
        f.shell.close_tab(tab);
        assert_eq!(f.shell.stop_idle_hosts(), 1);
        let url = format!("https://a.test/again{round}");
        let t0 = Instant::now();
        tab = f.shell.open_tab(slot(), &url, NavCause::User, true).expect("an open while the old host is reaped");
        assert_eq!(f.shell.waiting_for_host(tab), Some(url.as_str()), "round {round}");
        assert!(f.tab(tab).binding.is_none() && f.tab(tab).panel.is_none());
        f.committed(tab, 1);
        let t = f.tab(tab);
        assert_eq!(t.nav.url(), url);
        assert!(t.panel.is_none() && f.shell.waiting_for_host(tab).is_none());
        assert_ne!(host_pid(&f, tab), old, "round {round}: loaded in the old host");
        eprintln!("round {round}: committed {:?} after the open", t0.elapsed());
    }
    assert_eq!(f.shell.supervisor().hosts().len(), 1);
}

/// Finding 3, the same wait for a navigation: a tab whose host failed is navigated while
/// that host is reaped. Its own load starts after the reap; the tab is not also restored.
#[test]
fn a_navigation_while_the_failed_host_is_reaped_waits_for_it() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.committed(tab, 1);
    f.shell.test_command(tab, Command::Test(json!({"exit": 9})));
    f.until(|s, _| s.tab(tab).unwrap().panel.is_some().then_some(()));
    f.shell.navigate(tab, "https://b.test/", NavCause::User).expect("a navigation while the host is reaped");
    f.until(|s, _| (s.tab(tab).unwrap().nav.url() == "https://b.test/").then_some(()));
    f.run_for(Duration::from_millis(200));
    let t = f.tab(tab);
    assert!(t.panel.is_none() && t.binding.is_some(), "{:?}", t.panel);
    let creates = f.commands().iter().filter(|(host, c)| *host == 1 && c["cmd"] == "create").count();
    assert_eq!(creates, 1, "the tab was bound twice in the new host: {:?}", f.commands());
}

/// A closed tab's waiting load never starts a host.
#[test]
fn a_tab_closed_while_it_waits_starts_nothing() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.committed(tab, 1);
    f.shell.close_tab(tab);
    f.shell.stop_idle_hosts();
    let waiting = f.shell.open_tab(slot(), "https://a.test/2", NavCause::User, true).unwrap();
    assert!(f.shell.waiting_for_host(waiting).is_some());
    f.shell.close_tab(waiting);
    f.run_for(Duration::from_millis(800));
    assert!(f.shell.supervisor().hosts().is_empty(), "a host started for a closed tab");
    assert_eq!(f.hosts_started(), 1);
}

/// The shell gap: the host answers a navigation `completed` with `ok: false`. The shell
/// ends it, shows it failed, and keeps the committed document; at `aae773f74` it stayed
/// pending forever.
#[test]
fn a_navigation_the_host_refused_does_not_stay_pending() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.committed(tab, 1);
    f.shell.navigate(tab, "https://refused.test/x", NavCause::User).unwrap();
    assert_eq!(f.tab(tab).nav.pending().map(|p| p.url.as_str()), Some("https://refused.test/x"));
    f.until(|s, _| s.tab(tab).unwrap().nav.pending().is_none().then_some(()));
    let t = f.tab(tab);
    let failure = t.nav.failure().expect("the refusal is shown");
    assert_eq!((failure.kind, failure.url.as_str()), (FailureKind::Refused, "https://refused.test/x"));
    assert_eq!(t.nav.url(), "https://a.test/");
    assert!(!t.loading && t.panel.is_none() && t.binding.is_some());
    // The next navigation works, and its commit clears the failure.
    f.shell.navigate(tab, "https://b.test/", NavCause::User).unwrap();
    f.until(|s, _| (s.tab(tab).unwrap().nav.url() == "https://b.test/").then_some(()));
    assert!(f.tab(tab).nav.failure().is_none() && f.tab(tab).nav.pending().is_none());
}

/// A refusal of an older navigation never ends a newer one.
#[test]
fn a_refusal_of_a_replaced_navigation_is_ignored() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.committed(tab, 1);
    f.shell.navigate(tab, "https://refused.test/old", NavCause::User).unwrap();
    f.shell.navigate(tab, "https://b.test/", NavCause::User).unwrap();
    f.until(|s, _| (s.tab(tab).unwrap().nav.url() == "https://b.test/").then_some(()));
    f.run_for(Duration::from_millis(100));
    let t = f.tab(tab);
    assert!(t.nav.failure().is_none(), "{:?}", t.nav.failure());
    assert!(t.panel.is_none() && t.nav.pending().is_none());
}
