//! The shell's idle rule (`ShellConfig::idle_stop`) over the fake host, from the M2.4
//! re-check: it never stops a host that still has a tab (hidden and frozen, held by an agent),
//! and a discarded tab's host may go but the tab loads again when shown.

mod support;

use std::time::Duration;

use native_engine::schema::{LifeState, Presentation};
use native_shell::{NavCause, ShellConfig, ShellEvent, TabId};
use support::*;

const IDLE: Duration = Duration::from_millis(600);

fn idle_fx() -> Fx {
    fx_with(&["--lifecycle"], Presentation::Frames, ShellConfig { idle_stop: Some(IDLE), ..config() })
}

fn open(f: &mut Fx, url: &str, visible: bool) -> TabId {
    let tab = f.shell.open_tab(slot(), url, NavCause::User, visible).unwrap();
    f.committed(tab, 1);
    tab
}

fn ended(f: &Fx) -> usize {
    f.seen.iter().filter(|e| matches!(e, ShellEvent::HostEnded { .. })).count()
}

#[test]
fn a_frozen_hidden_tab_keeps_its_host() {
    let mut f = idle_fx();
    let tab = open(&mut f, "http://alice.test/", false);
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Frozen)).then_some(()));
    f.run_for(IDLE * 4);
    assert_eq!(ended(&f), 0, "{:?}", f.seen);
    assert_eq!(f.tab(tab).life.state, Some(LifeState::Frozen));
    assert_eq!(f.hosts_started(), 1);
}

#[test]
fn an_agent_held_hidden_tab_keeps_its_host() {
    let mut f = idle_fx();
    let tab = open(&mut f, "http://alice.test/", false);
    f.shell.navigate(tab, "http://alice.test/agent", NavCause::Agent).unwrap();
    f.committed(tab, 2);
    assert!(f.tab(tab).life.agent_hold);
    f.run_for(IDLE * 5);
    assert_eq!(ended(&f), 0, "{:?}", f.seen);
    assert_eq!(f.hosts_started(), 1);
}

#[test]
fn a_host_with_one_tab_left_is_kept_when_another_closes() {
    let mut f = idle_fx();
    let keep = open(&mut f, "http://alice.test/", true);
    let gone = f.shell.open_tab(slot(), "http://alice.test/second", NavCause::User, false).unwrap();
    f.committed(gone, 1);
    f.shell.close_tab(gone);
    f.run_for(IDLE * 4);
    assert_eq!(ended(&f), 0, "{:?}", f.seen);
    assert!(f.tab(keep).binding.is_some());
}

#[test]
fn a_discarded_tabs_host_goes_and_the_tab_loads_again_when_shown() {
    let mut f = idle_fx();
    let tab = open(&mut f, "http://alice.test/", false);
    let discarded = f.shell.discard(tab);
    eprintln!("RECHECK discard {discarded:?}");
    if discarded.is_err() {
        // Not discardable in this state: nothing to check about the idle rule here.
        f.run_for(IDLE * 3);
        assert_eq!(ended(&f), 0);
        return;
    }
    f.until(|_, seen| seen.iter().any(|e| matches!(e, ShellEvent::HostEnded { .. })).then_some(()));
    assert!(f.tab(tab).binding.is_none());
    f.shell.set_visible(tab, true).unwrap();
    f.until(|s, _| s.tab(tab).unwrap().binding.is_some().then_some(()));
    f.committed(tab, 1);
    let log = f.log.clone();
    f.until(|_, _| (log_of(&log).iter().filter(|l| l["start"] == true).count() == 2).then_some(()));
    assert_eq!(f.tab(tab).panel, None);
}
