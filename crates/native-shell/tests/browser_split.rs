//! Split view in the browser model over the fake host: two live tabs of the active space on
//! screen, both visible to their engines; focus moves between them without hiding either and
//! without visibility commands; a third tab, closing or moving a side and join fall back to
//! one tab; the address bar follows the focus; another space never shows the pair.
//!

#![cfg(feature = "history")]

mod support;

use std::time::{Duration, Instant};

use native_engine::schema::Presentation;
use native_shell::browser::{Browser, BrowserError, BrowserEvent};
use native_shell::history::Histories;
use native_shell::strip::{Split, StripError, StripEvent};
use native_shell::{DiscardRefusal, Settings, Shell, TabId};
use support::*;

struct Bx {
    b: Browser,
    log: std::path::PathBuf,
    seen: Vec<BrowserEvent>,
}

impl Bx {
    fn new(f: &mut Fx, extra_identity: Option<u32>) -> Bx {
        let mut shell = std::mem::replace(&mut f.shell, Shell::new(config()));
        if let Some(identity) = extra_identity {
            add_slot(&mut shell, f, identity);
        }
        Bx {
            b: Browser::new(shell, Settings::default(), Histories::in_memory(), "Home", 1),
            log: f.log.clone(),
            seen: Vec::new(),
        }
    }

    #[track_caller]
    fn until<T>(&mut self, mut done: impl FnMut(&Browser, &[BrowserEvent]) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let events = self.b.tick();
            self.seen.extend(events);
            if let Some(v) = done(&self.b, &self.seen) {
                return v;
            }
            assert!(Instant::now() < end, "timed out; events: {:#?}", self.seen);
            self.b.wait(Duration::from_millis(5));
        }
    }

    fn run_for(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end {
            let events = self.b.tick();
            self.seen.extend(events);
            self.b.wait(Duration::from_millis(5));
        }
    }

    #[track_caller]
    fn committed(&mut self, tab: TabId, generation: u64) {
        self.until(|b, _| b.tab(tab).is_some_and(|t| t.nav.generation() >= generation).then_some(()));
    }

    fn open_in(&mut self, space: Option<native_shell::SpaceId>, url: &str, select: bool) -> TabId {
        let tab = self.b.open_tab(space, "fake", url, select).unwrap();
        self.committed(tab, 1);
        tab
    }

    fn open(&mut self, url: &str, select: bool) -> TabId {
        self.open_in(None, url, select)
    }

    fn target(&self, tab: TabId) -> u64 {
        self.b.tab(tab).unwrap().binding.unwrap().target
    }

    /// What the core says is visible, of `tabs`.
    fn core_visible(&self, tabs: &[TabId]) -> Vec<bool> {
        tabs.iter().map(|t| self.b.tab(*t).unwrap().visible).collect()
    }

    /// Every visibility command the host received, as (target, visible), in order.
    fn visibility_log(&self) -> Vec<(u64, bool)> {
        commands_of(&self.log)
            .into_iter()
            .filter(|(_, c)| c["cmd"] == "visibility")
            .map(|(_, c)| (c["target"].as_u64().unwrap(), c["visible"].as_bool().unwrap()))
            .collect()
    }

    /// Ticks until the host received `want` (target, visible) as its latest visibility command
    /// for that target.
    #[track_caller]
    fn host_sees(&mut self, target: u64, visible: bool) {
        let log = self.log.clone();
        self.until(|_, _| {
            let last = commands_of(&log)
                .into_iter()
                .filter(|(_, c)| c["cmd"] == "visibility" && c["target"] == target)
                .last()
                .map(|(_, c)| c["visible"].as_bool().unwrap());
            (last == Some(visible)).then_some(())
        });
    }

    fn strip_events(&self) -> Vec<StripEvent> {
        self.seen
            .iter()
            .filter_map(|e| match e {
                BrowserEvent::Strip(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }
}

/// Home with a, c, b (b on screen), each committed while it was on screen.
fn three(f: &mut Fx) -> (Bx, TabId, TabId, TabId) {
    let mut x = Bx::new(f, None);
    let a = x.open("https://a.test/", true);
    let c = x.open("https://c.test/", true);
    let b = x.open("https://b.test/", true);
    (x, a, b, c)
}

#[test]
fn both_sides_are_visible_to_their_engines_and_focus_moves_without_commands() {
    let mut f = fx(&[], Presentation::Frames);
    let (mut x, a, b, c) = three(&mut f);
    assert_eq!(x.core_visible(&[a, b, c]), [false, true, false]);

    let ta = x.target(a);
    x.host_sees(ta, false);
    x.run_for(Duration::from_millis(150));
    let before_split = x.visibility_log().len();

    x.b.split(a, b).unwrap();
    assert_eq!((x.b.visible(), x.b.visible_tabs()), (Some(b), vec![a, b]), "the selected side keeps the focus");
    assert_eq!(x.core_visible(&[a, b, c]), [true, true, false]);
    x.host_sees(ta, true);
    // Neither side can be discarded: both are live and visible.
    assert_eq!(x.b.discard(a), Err(BrowserError::Discard(DiscardRefusal::Visible)));
    assert_eq!(x.b.discard(b), Err(BrowserError::Discard(DiscardRefusal::Visible)));

    // Minimal delta: the split sent one command (a shown), nothing for b, which stayed on.
    x.run_for(Duration::from_millis(150));
    let at_split = x.visibility_log();
    assert_eq!(&at_split[before_split..], &[(ta, true)], "{at_split:?}");

    // Focus to the other side and back: both stay visible and no command goes out.
    assert_eq!(x.b.focus_other(), Ok(a));
    assert_eq!((x.b.visible(), x.b.visible_tabs()), (Some(a), vec![a, b]));
    assert_eq!(x.core_visible(&[a, b]), [true, true]);
    x.b.select(b).unwrap();
    assert_eq!((x.b.visible(), x.b.visible_tabs()), (Some(b), vec![a, b]));
    x.b.focus_other().unwrap();
    x.run_for(Duration::from_millis(200));
    assert_eq!(x.visibility_log(), at_split, "a focus move inside the pair is no visibility change");
    assert_eq!(x.core_visible(&[a, b, c]), [true, true, false]);
    assert!(x.strip_events().contains(&StripEvent::Split { space: x.b.strip().active(), left: a, right: b }));
}

#[test]
fn a_third_tab_shows_alone_and_the_pair_comes_back_together() {
    let mut f = fx(&[], Presentation::Frames);
    let (mut x, a, b, c) = three(&mut f);
    let home = x.b.strip().active();
    x.b.split(a, b).unwrap();

    x.b.select(c).unwrap();
    assert_eq!((x.b.visible(), x.b.visible_tabs()), (Some(c), vec![c]));
    assert_eq!(x.core_visible(&[a, b, c]), [false, false, true]);
    assert_eq!(x.b.split_of(home), Some(Split { left: a, right: b }), "the pair is kept");
    assert_eq!(x.b.focus_other(), Err(BrowserError::Strip(StripError::NotSplit)));
    let (ta, tb) = (x.target(a), x.target(b));
    x.host_sees(ta, false);
    x.host_sees(tb, false);

    x.b.select(a).unwrap();
    assert_eq!((x.b.visible(), x.b.visible_tabs()), (Some(a), vec![a, b]));
    assert_eq!(x.core_visible(&[a, b, c]), [true, true, false]);
    x.host_sees(ta, true);
    x.host_sees(tb, true);
}

#[test]
fn closing_or_moving_a_side_falls_back_to_the_other_alone() {
    // The focused side closes: the other side keeps the screen and takes the focus.
    let mut f = fx(&[], Presentation::Frames);
    let (mut x, a, b, c) = three(&mut f);
    let home = x.b.strip().active();
    x.b.split(a, b).unwrap();
    x.b.close_tab(b).unwrap();
    assert_eq!((x.b.visible(), x.b.visible_tabs(), x.b.split_of(home)), (Some(a), vec![a], None));
    assert_eq!(x.core_visible(&[a, c]), [true, false]);
    assert_eq!(x.b.address().unwrap().text, "https://a.test/");

    // A side moves to another space of the identity: the other side stays, alone.
    let mut f = fx(&[], Presentation::Frames);
    let (mut x, a, b, c) = three(&mut f);
    let home = x.b.strip().active();
    let work = x.b.add_space("Work", 1);
    x.b.split(a, b).unwrap();
    x.b.move_tab(b, work, 0).unwrap();
    assert_eq!((x.b.strip().active(), x.b.visible(), x.b.visible_tabs()), (home, Some(a), vec![a]));
    assert_eq!((x.b.split_of(home), x.b.split_of(work)), (None, None));
    assert_eq!(x.core_visible(&[a, b, c]), [true, false, false]);
    let tb = x.target(b);
    x.host_sees(tb, false);
    // Back in Work, b is that space's tab on screen, alone.
    x.b.activate_space(work).unwrap();
    assert_eq!(x.b.visible_tabs(), vec![b]);
    assert_eq!(x.core_visible(&[a, b, c]), [false, true, false]);
}

#[test]
fn join_ends_the_pair_and_hides_the_unfocused_side() {
    let mut f = fx(&[], Presentation::Frames);
    let (mut x, a, b, _) = three(&mut f);
    let home = x.b.strip().active();
    x.b.split(a, b).unwrap();
    x.b.focus_other().unwrap();
    assert_eq!(x.b.join(home), Ok(true));
    assert_eq!((x.b.visible(), x.b.visible_tabs(), x.b.split_of(home)), (Some(a), vec![a], None));
    assert_eq!(x.core_visible(&[a, b]), [true, false]);
    let tb = x.target(b);
    x.host_sees(tb, false);
    assert_eq!(x.b.join(home), Ok(false));
    // b is an ordinary hidden tab again: it may be discarded, and selecting it shows it alone.
    x.b.discard(b).unwrap();
    x.b.select(b).unwrap();
    assert_eq!((x.b.visible_tabs(), x.core_visible(&[a, b])), (vec![b], vec![false, true]));
    x.committed(b, 2);
}

#[test]
fn the_address_bar_and_its_navigation_follow_the_focus() {
    let mut f = fx(&[], Presentation::Frames);
    let (mut x, a, b, _) = three(&mut f);
    x.b.split(a, b).unwrap();

    // Focus on b: the bar is b's, and its navigation goes to b only.
    assert_eq!(x.b.address().unwrap().text, "https://b.test/");
    x.b.edit_address("b.test/next");
    x.b.submit_address().unwrap();
    x.committed(b, 2);
    assert_eq!(x.b.tab(b).unwrap().nav.url(), "https://b.test/next");
    assert_eq!((x.b.tab(a).unwrap().nav.url(), x.b.tab(a).unwrap().nav.generation()), ("https://a.test/", 1));

    // Text typed for b is dropped when the focus moves; the bar shows a's record.
    x.b.edit_address("typed-for-b.test");
    x.b.focus_other().unwrap();
    let view = x.b.address().unwrap();
    assert_eq!((view.text.as_str(), view.editing), ("https://a.test/", false));
    assert_eq!(x.b.submit_address(), Err(BrowserError::Nothing), "b's text never goes to a");

    // Now a navigates; b stays where it was, and both stay on screen.
    x.b.edit_address("a.test/next");
    x.b.submit_address().unwrap();
    x.committed(a, 2);
    assert_eq!(x.b.tab(a).unwrap().nav.url(), "https://a.test/next");
    assert_eq!((x.b.tab(b).unwrap().nav.url(), x.b.tab(b).unwrap().nav.generation()), ("https://b.test/next", 2));
    assert_eq!(x.core_visible(&[a, b]), [true, true]);
}

#[test]
fn a_split_never_leaks_into_another_space() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Some(2));
    let a = x.open("https://a.test/", true);
    let b = x.open("https://b.test/", true);
    let home = x.b.strip().active();
    let work = x.b.add_space("Work", 1);
    let other = x.b.add_space("Other", 2);
    let w = x.open_in(Some(work), "https://w.test/", true);
    let o = x.open_in(Some(other), "https://o.test/", true);
    assert_eq!(x.b.tab(o).unwrap().slot.identity, 2);
    x.b.split(a, b).unwrap();
    assert_eq!(x.b.strip().active(), home, "a split activates its space");
    assert_eq!(x.core_visible(&[a, b, w, o]), [true, true, false, false]);

    // Pairs across spaces, of the same identity or another, are refused and change nothing.
    for (l, r) in [(a, w), (b, o), (w, o)] {
        assert_eq!(x.b.split(l, r), Err(BrowserError::Strip(StripError::NotSameSpace)));
    }
    assert_eq!((x.b.strip().active(), x.b.visible_tabs()), (home, vec![a, b]));
    assert_eq!(x.core_visible(&[a, b, w, o]), [true, true, false, false]);

    // Another space on screen: only its own tab, both sides hidden in the core.
    x.b.activate_space(work).unwrap();
    assert_eq!((x.b.visible(), x.b.visible_tabs()), (Some(w), vec![w]));
    assert_eq!(x.core_visible(&[a, b, w, o]), [false, false, true, false]);
    assert_eq!(x.b.focus_other(), Err(BrowserError::Strip(StripError::NotSplit)));
    let (ta, tb) = (x.target(a), x.target(b));
    x.host_sees(ta, false);
    x.host_sees(tb, false);
    // The other identity's space: the same.
    x.b.activate_space(other).unwrap();
    assert_eq!(x.b.visible_tabs(), vec![o]);
    assert_eq!(x.core_visible(&[a, b, w, o]), [false, false, false, true]);
    assert_eq!(x.b.split_of(other), None);

    // Back home: the pair comes back whole, the others hide.
    x.b.activate_space(home).unwrap();
    assert_eq!((x.b.visible(), x.b.visible_tabs()), (Some(b), vec![a, b]));
    assert_eq!(x.core_visible(&[a, b, w, o]), [true, true, false, false]);
}

#[test]
fn a_new_tab_on_screen_replaces_the_pair_with_one_command_per_change() {
    let mut f = fx(&[], Presentation::Frames);
    let (mut x, a, b, _) = three(&mut f);
    x.b.split(a, b).unwrap();
    let (ta, tb) = (x.target(a), x.target(b));
    x.host_sees(ta, true);
    x.run_for(Duration::from_millis(150));
    let before = x.visibility_log().len();
    let d = x.open("https://d.test/", true);
    assert_eq!((x.b.visible(), x.b.visible_tabs()), (Some(d), vec![d]));
    assert_eq!(x.core_visible(&[a, b, d]), [false, false, true]);
    x.host_sees(ta, false);
    x.host_sees(tb, false);
    x.run_for(Duration::from_millis(150));
    let after: Vec<(u64, bool)> = x.visibility_log().split_off(before);
    let td = x.target(d);
    // Each side hidden once, and nothing more for the new tab than its create carried.
    assert_eq!(after.iter().filter(|(t, v)| *t == ta && !*v).count(), 1, "{after:?}");
    assert_eq!(after.iter().filter(|(t, v)| *t == tb && !*v).count(), 1, "{after:?}");
    assert!(after.iter().all(|(t, _)| *t != td), "{after:?}");
}
