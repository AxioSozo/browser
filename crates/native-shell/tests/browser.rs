//! The browser model (M1 item 7) end to end over the fake host: history written only from
//! committed navigations, per identity; the address bar's I3 cases; discard; session restore
//! where only the visible tab loads and a culprit tab is never reloaded.

#![cfg(feature = "history")]

mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use native_engine::schema::Presentation;
use native_shell::browser::{Browser, BrowserEvent};
use native_shell::history::Histories;
use native_shell::omnibox::{Security, SuggestionKind};
use native_shell::{DiscardRefusal, Panel, Settings, Shell, ShellEvent, TabId};
use serde_json::{json, Value};
use support::*;

struct Bx {
    b: Browser,
    log: std::path::PathBuf,
    seen: Vec<BrowserEvent>,
}

impl Bx {
    fn new(f: &mut Fx, histories: Histories) -> Bx {
        let shell = std::mem::replace(&mut f.shell, Shell::new(config()));
        Bx::over(shell, f, histories)
    }

    fn over(shell: Shell, f: &Fx, histories: Histories) -> Bx {
        Bx { b: Browser::new(shell, Settings::default(), histories, "Home", 1), log: f.log.clone(), seen: Vec::new() }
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

    fn open(&mut self, url: &str, select: bool) -> TabId {
        let tab = self.b.open_tab(None, "fake", url, select).unwrap();
        self.committed(tab, 1);
        tab
    }

    fn raw(&mut self, tab: TabId, lines: &[Value]) {
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        self.b.shell_mut().test_command(tab, native_engine::Command::Test(json!({"raw": text.join("\n")})));
    }

    fn target(&self, tab: TabId) -> u64 {
        self.b.tab(tab).unwrap().binding.unwrap().target
    }

    fn visits(&mut self, identity: u32, url: &str) -> u64 {
        self.b.histories().of(identity).unwrap().place(url).unwrap().map_or(0, |p| p.visits)
    }

    fn creates(&self) -> Vec<(String, String)> {
        commands_of(&self.log)
            .into_iter()
            .filter(|(_, c)| c["cmd"] == "create")
            .map(|(_, c)| (c["url"].as_str().unwrap().to_owned(), c["cause"].as_str().unwrap().to_owned()))
            .collect()
    }
}

fn history_urls(b: &mut Browser, identity: u32, text: &str) -> Vec<String> {
    b.histories().of(identity).unwrap().suggest(text, 20).unwrap().into_iter().map(|s| s.url).collect()
}

#[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions))))]
#[test]
fn temporary_replacement_does_not_change_visits_or_the_saved_tab_before_display() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let old = x.open("https://a.test/", true);
    x.b.pin(old, true).unwrap();
    let mut wrong_slot = slot();
    wrong_slot.identity = 2;
    assert!(x.b.begin_reopen(old, wrong_slot, "https://b.test/").is_err());
    // The test host sends the title separately after commit. Snapshot the
    // original only once both messages have arrived, even on separate ticks.
    x.until(|b, _| b.tab(old).is_some_and(|t| t.title == "title 1").then_some(()));
    let before = x.b.session();
    let pending = x.b.begin_reopen(old, slot(), "https://b.test/").unwrap();
    assert!(x.b.begin_reopen(old, slot(), "https://c.test/").is_err());
    x.committed(pending, 1);
    assert_eq!(x.visits(1, "https://b.test/"), 0);
    x.b.exchange_reopen(old, pending).unwrap();
    assert_eq!(x.b.session(), before);
    x.b.exchange_reopen(pending, old).unwrap();
    x.b.end_reopen(pending, false);
    x.b.retire_unlisted(pending).unwrap();
    assert_eq!(x.b.session(), before);
    assert_eq!(x.visits(1, "https://b.test/"), 0);
    let new = x.b.begin_reopen(old, slot(), "https://b.test/").unwrap();
    x.committed(new, 1);
    x.b.exchange_reopen(old, new).unwrap();
    x.b.edit_address("https://c.test/final");
    x.b.submit_address().unwrap();
    x.committed(new, 2);
    assert_eq!(x.b.session(), before);
    assert_eq!(x.visits(1, "https://c.test/final"), 0);
    x.b.end_reopen(new, true);
    x.b.end_reopen(new, true);
    x.b.retire_unlisted(old).unwrap();
    let saved = x.b.session();
    let space = &saved["spaces"][0];
    assert_eq!(space["pinned"], 1);
    assert_eq!(space["selected"], 0);
    assert_eq!(space["tabs"].as_array().unwrap().len(), 1);
    assert_eq!(space["tabs"][0]["url"], "https://c.test/final");
    assert_eq!(x.visits(1, "https://b.test/"), 0);
    assert_eq!(x.visits(1, "https://c.test/final"), 1);
}

#[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions))))]
#[test]
fn clearing_history_while_waiting_for_display_does_not_recreate_a_visit() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let old = x.open("https://a.test/", true);
    let new = x.b.begin_reopen(old, slot(), "https://b.test/").unwrap();
    x.committed(new, 1);
    x.b.exchange_reopen(old, new).unwrap();
    x.b.clear_history(1, None).unwrap();
    x.b.end_reopen(new, true);
    x.b.retire_unlisted(old).unwrap();
    x.b.tick();
    assert_eq!(x.b.histories().of(1).unwrap().visit_count().unwrap(), 0);
}

#[test]
fn a_replaced_load_waiting_for_host_exit_is_only_an_address_hint() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let old = x.open("https://a.test/", true);
    x.b.close_tab(old).unwrap();
    assert_eq!(x.b.shell_mut().stop_idle_hosts(), 1);
    let tab = x.b.open_tab(None, "fake", "https://b.test/first", true).unwrap();
    let first = x.b.address().unwrap();
    assert_eq!(first.pending.as_deref(), Some("https://b.test/first"));
    assert!(first.text.is_empty() && first.covered && first.emphasis.is_none());
    assert_eq!(first.security, Security::None);
    x.b.edit_address("c.test/last");
    let editing = x.b.address().unwrap();
    assert!(editing.editing && editing.text == "c.test/last");
    assert_eq!(editing.pending, first.pending);
    x.b.submit_address().unwrap();
    let queued = x.b.address().unwrap();
    assert_eq!(queued.pending.as_deref(), Some("https://c.test/last"));
    assert!(queued.text.is_empty() && queued.covered && !queued.editing);
    assert_eq!(queued.security, Security::None);
    assert_eq!(x.visits(1, "https://c.test/last"), 0);
    x.committed(tab, 1);
    let committed = x.b.address().unwrap();
    assert_eq!(committed.text, "https://c.test/last");
    assert!(committed.pending.is_none());
    assert_eq!(x.visits(1, "https://b.test/first"), 0);
    assert_eq!(x.visits(1, "https://c.test/last"), 1);
    assert_eq!(x.creates().iter().map(|(url, _)| url.as_str()).collect::<Vec<_>>(), ["https://a.test/", "https://c.test/last"]);
}

#[test]
fn reselecting_a_discarded_tab_does_not_replace_a_queued_destination() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let original = "https://a.test/retained";
    let destination = "https://b.test/latest";
    let tab = x.open(original, true);
    x.until(|b, _| b.tab(tab).filter(|t| !t.loading && t.nav.pending().is_none()).map(|_| ()));
    let other = x.b.open_start_tab("fake", true).unwrap();
    x.b.discard(tab).unwrap();
    assert_eq!(x.b.shell_mut().stop_idle_hosts(), 1);
    x.b.select(tab).unwrap();
    assert_eq!(x.b.shell().waiting_for_host(tab), Some(original));
    x.b.edit_address(destination);
    x.b.submit_address().unwrap();
    assert_eq!(x.b.shell().waiting_for_host(tab), Some(destination));
    x.b.select(other).unwrap();
    x.b.select(tab).unwrap();
    assert_eq!(x.b.shell().waiting_for_host(tab), Some(destination));
    let view = x.b.address().unwrap();
    assert!(view.unloaded && view.covered && view.emphasis.is_none());
    assert_eq!(view.security, Security::None);
    assert_eq!(view.text, original);
    assert_eq!(view.pending.as_deref(), Some(destination));
    assert!(!x.b.tab(tab).unwrap().accepts_input());
    assert_eq!(x.visits(1, destination), 0);
    x.committed(tab, 2);
    assert_eq!(x.b.address().unwrap().text, destination);
    assert_eq!(x.visits(1, original), 1);
    assert_eq!(x.visits(1, destination), 1);
    assert_eq!(x.creates().iter().map(|(url, _)| url.as_str()).collect::<Vec<_>>(), [original, destination]);
}

#[test]
fn history_holds_only_what_the_shells_record_committed() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let tab = x.open("https://a.test/", true);
    assert_eq!(x.visits(1, "https://a.test/"), 1);

    // A typed address: pending, not in history, until its commit; then typed credit.
    x.b.edit_address("b.test/x");
    x.b.submit_address().unwrap();
    assert_eq!(x.visits(1, "https://b.test/x"), 0, "written before its commit");
    x.committed(tab, 2);
    let place = x.b.histories().of(1).unwrap().place("https://b.test/x").unwrap().unwrap();
    assert_eq!((place.visits, place.typed), (1, 1));
    x.until(|b, _| (b.tab(tab).unwrap().title == "title 2").then_some(()));
    x.run_for(Duration::from_millis(30));
    assert_eq!(x.b.histories().of(1).unwrap().place("https://b.test/x").unwrap().unwrap().title, "title 2");

    // Engine claims that are not commits of the record write nothing.
    let target = x.target(tab);
    let gen = x.b.tab(tab).unwrap().nav.host_generation();
    x.raw(
        tab,
        &[
            json!({"event": "nav_start", "target": target, "gen": gen, "nav": 0, "url": "https://claimed.test/"}),
            json!({"event": "url", "target": target, "gen": gen, "url": "https://b.test/x#frag"}),
            json!({"event": "title", "target": target, "gen": gen, "title": "renamed"}),
        ],
    );
    x.until(|b, _| (b.tab(tab).unwrap().nav.url() == "https://b.test/x#frag").then_some(()));
    // An error commit is an opaque document: not recorded.
    x.raw(tab, &[json!({"event": "commit", "target": target, "gen": gen + 1, "nav": 0, "url": "https://down.test/", "secure_content": false, "error": -105})]);
    x.committed(tab, 3);
    x.run_for(Duration::from_millis(30));
    for url in ["https://claimed.test/", "https://b.test/x#frag", "https://down.test/"] {
        assert_eq!(x.visits(1, url), 0, "{url}");
    }
    // A commit the shell refuses (not an address it shows) ends the tab and writes nothing.
    x.raw(tab, &[json!({"event": "commit", "target": target, "gen": gen + 2, "nav": 0, "url": "file:///etc/passwd", "secure_content": false})]);
    x.until(|b, _| matches!(b.tab(tab).unwrap().panel, Some(Panel::TabFault(_))).then_some(()));
    assert_eq!(x.visits(1, "file:///etc/passwd"), 0);
    assert_eq!(x.b.histories().of(1).unwrap().visit_count().unwrap(), 2);
}

#[test]
fn one_identitys_history_and_tabs_never_reach_anothers_suggestions() {
    let mut f = fx(&[], Presentation::Frames);
    let root = scratch("hist");
    let mut shell = std::mem::replace(&mut f.shell, Shell::new(config()));
    add_slot(&mut shell, &f, 2);
    let mut x = Bx::over(shell, &f, Histories::new(&root));
    let work = x.b.add_space("Work", 2);
    let a = x.open("https://secret-one.test/", true);
    let b = x.b.open_tab(Some(work), "fake", "https://two.test/", true).unwrap();
    x.committed(b, 1);
    assert_eq!(x.b.strip().active(), work);
    assert_eq!(x.b.tab(b).unwrap().slot.identity, 2);
    // From identity 2's space: nothing of identity 1, neither history nor its open tab.
    let found = x.b.suggestions("secret");
    assert!(found.iter().all(|s| matches!(s.kind, SuggestionKind::Search)), "{found:?}");
    assert!(history_urls(&mut x.b, 2, "secret").is_empty());
    // From identity 1's space: both.
    x.b.select(a).unwrap();
    let found = x.b.suggestions("secret");
    assert!(found.iter().any(|s| s.kind == SuggestionKind::OpenTab(a)));
    // The open tab stands for its history entry (no duplicates).
    assert!(!found.iter().any(|s| s.kind == SuggestionKind::History && s.url == "https://secret-one.test/"));
    assert_eq!(history_urls(&mut x.b, 1, "secret"), ["https://secret-one.test/"]);
    x.b.close_tab(a).unwrap();
    x.b.activate_space(x.b.strip().spaces()[0].id).unwrap();
    let found = x.b.suggestions("secret");
    assert!(
        found.iter().any(|s| s.kind == SuggestionKind::History && s.url == "https://secret-one.test/"),
        "{found:?}"
    );
    // Separate files: identity 2's database has no row of identity 1's at all.
    assert!(root.join("identity-1/history.sqlite").exists() && root.join("identity-2/history.sqlite").exists());
    assert_eq!(x.b.histories().of(2).unwrap().place("https://secret-one.test/").unwrap(), None);
    // A tab never moves into a space of another identity.
    assert!(x.b.move_tab(b, x.b.strip().spaces()[0].id, 0).is_err());

    // Clearing one identity's history leaves the other's.
    x.b.clear_history(1, None).unwrap();
    assert!(history_urls(&mut x.b, 1, "test").is_empty());
    assert_eq!(history_urls(&mut x.b, 2, "two"), ["https://two.test/"]);
    x.b.clear_history(2, Some((0, browser_now() + 60_000))).unwrap();
    assert!(history_urls(&mut x.b, 2, "two").is_empty());
}

fn browser_now() -> i64 {
    native_shell::browser::now_ms()
}

#[test]
fn the_address_bar_shows_the_record_only() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let tab = x.b.open_tab(None, "fake", "https://a.test/", true).unwrap();
    // Before the first commit: no address, the load as a hint, covered.
    let v = x.b.address().unwrap();
    assert_eq!(
        (v.text.as_str(), v.security, v.pending.as_deref(), v.covered),
        ("", Security::None, Some("https://a.test/"), true)
    );
    x.committed(tab, 1);
    let gen = x.b.tab(tab).unwrap().nav.host_generation();
    let target = x.target(tab);
    x.b.shell_mut().content_frame(target, gen);
    x.until(|b, _| (!b.address().unwrap().covered).then_some(()));
    let v = x.b.address().unwrap();
    assert_eq!((v.text.as_str(), v.security), ("https://a.test/", Security::Secure));
    assert_eq!(&v.text[v.emphasis.clone().unwrap()], "a.test");

    // The user's edit is shown for this tab only; submitting shows the committed address
    // again, with the typed one pending, until its commit.
    x.b.edit_address("http://b.test/");
    assert!(x.b.address().unwrap().editing);
    x.b.submit_address().unwrap();
    let v = x.b.address().unwrap();
    assert_eq!((v.text.as_str(), v.pending.as_deref(), v.editing), ("https://a.test/", Some("http://b.test/"), false));
    x.committed(tab, 2);
    let v = x.b.address().unwrap();
    // The new address comes with the cover up: never over the old page's pixels.
    assert_eq!((v.text.as_str(), v.security, v.covered), ("http://b.test/", Security::NotSecure, true));

    // An error commit: its address under no origin, never secure, no emphasis.
    let gen = x.b.tab(tab).unwrap().nav.host_generation();
    x.raw(tab, &[json!({"event": "commit", "target": target, "gen": gen + 1, "nav": 0, "url": "https://bank.test/login", "secure_content": true, "error": -105})]);
    x.committed(tab, 3);
    let v = x.b.address().unwrap();
    assert_eq!((v.text.as_str(), v.security, v.emphasis), ("https://bank.test/login", Security::Opaque, None));

    // An edit never follows a tab switch.
    x.b.edit_address("typed in a");
    let other = x.open("https://c.test/", true);
    let v = x.b.address().unwrap();
    assert_eq!((v.text.as_str(), v.editing), ("https://c.test/", false));
    x.b.select(tab).unwrap();
    assert!(!x.b.address().unwrap().editing);
    let _ = other;
}

#[test]
fn a_discarded_tab_loads_again_as_the_users_when_selected() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let a = x.open("https://a.test/", true);
    let b = x.open("https://b.test/", true);
    assert_eq!(x.b.discard(b), Err(native_shell::BrowserError::Discard(DiscardRefusal::Visible)));
    x.b.shell_mut().set_exempt(a, true);
    assert_eq!(x.b.discard(a), Err(native_shell::BrowserError::Discard(DiscardRefusal::Exempt)));
    x.b.shell_mut().set_exempt(a, false);
    let target = x.target(a);
    x.b.discard(a).unwrap();
    let t = x.b.tab(a).unwrap();
    assert_eq!((t.binding, t.panel.clone(), t.resume_url()), (None, Some(Panel::Unloaded), Some("https://a.test/")));
    let log = x.log.clone();
    x.until(|_, _| commands_of(&log).iter().any(|(_, c)| c["cmd"] == "close" && c["target"] == target).then_some(()));
    // Selected: the user's reload of it, in a new target.
    x.b.select(a).unwrap();
    let v = x.b.address().unwrap();
    assert_eq!((v.text.as_str(), v.unloaded), ("https://a.test/", false));
    x.committed(a, 2);
    assert_eq!(x.creates().last().unwrap(), &("https://a.test/".to_owned(), "user".to_owned()));
    assert_ne!(x.target(a), target);
}

fn three_tab_session(x: &mut Bx) -> (TabId, TabId, TabId) {
    let a = x.open("https://a.test/", true);
    let b = x.open("https://b.test/", true);
    let c = x.open("https://c.test/", true);
    x.b.pin(a, true).unwrap();
    x.b.select(b).unwrap();
    (a, b, c)
}

fn restore_into(f: &Fx, path: &Path) -> (Bx, native_shell::Restored) {
    let mut x = Bx::over(shell_like(f), f, Histories::in_memory());
    let before = x.creates().len();
    let restored = x.b.restore_session(path).unwrap();
    x.run_for(Duration::from_millis(50));
    let _ = before;
    (x, restored)
}

#[test]
fn session_restore_loads_only_the_visible_tab() {
    let mut f = fx(&[], Presentation::Frames);
    let path = f.dir.join("session.json");
    let mut x = Bx::new(&mut f, Histories::in_memory());
    three_tab_session(&mut x);
    x.b.save_session(&path).unwrap();
    let session: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        (session["spaces"][0]["pinned"].as_u64(), session["spaces"][0]["selected"].as_u64()),
        (Some(1), Some(1))
    );
    let created_before = x.creates().len();
    drop(x);

    let (mut y, restored) = restore_into(&f, &path);
    assert_eq!(restored.tabs.len(), 3);
    let (ra, rb, rc) = (restored.tabs[0], restored.tabs[1], restored.tabs[2]);
    assert_eq!(restored.loading, Some(rb));
    y.committed(rb, 1);
    let new: Vec<_> = y.creates().into_iter().skip(created_before).collect();
    assert_eq!(new, [("https://b.test/".to_owned(), "user".to_owned())], "only the visible tab loads");
    for t in [ra, rc] {
        let tab = y.b.tab(t).unwrap();
        assert_eq!((tab.binding, tab.panel.clone()), (None, Some(Panel::Unloaded)));
    }
    assert!(y.b.strip().active_space().is_pinned(ra));
    // The unloaded tabs show what they will load, under no security state.
    y.b.select(rc).unwrap();
    y.committed(rc, 1);
    assert_eq!(y.creates().last().unwrap(), &("https://c.test/".to_owned(), "user".to_owned()));
    assert_eq!(y.b.tab(ra).unwrap().panel, Some(Panel::Unloaded), "a hidden tab never loads by itself (I4)");
}

#[test]
fn session_restore_never_reloads_the_culprit_tab() {
    let mut f = fx(&[], Presentation::Frames);
    let path = f.dir.join("session.json");
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let (_, b, _) = three_tab_session(&mut x);
    // The visible tab's content process crashes; the session is saved with its panel.
    let (target, gen) = (x.target(b), x.b.tab(b).unwrap().nav.host_generation());
    x.raw(b, &[json!({"event": "content_crash", "target": target, "gen": gen})]);
    x.until(|b2, _| (b2.tab(b).unwrap().panel == Some(Panel::Crashed)).then_some(()));
    x.b.save_session(&path).unwrap();
    let created_before = x.creates().len();
    drop(x);

    let (mut y, restored) = restore_into(&f, &path);
    let rb = restored.tabs[1];
    assert_eq!((restored.loading, y.b.visible()), (None, Some(rb)));
    y.run_for(Duration::from_millis(100));
    assert_eq!(y.creates().len(), created_before, "nothing loads: the visible tab is the culprit");
    assert_eq!(y.b.tab(rb).unwrap().panel, Some(Panel::Crashed));
    // Selecting it again loads nothing; the user's reload on its panel does.
    y.b.select(restored.tabs[0]).unwrap();
    y.b.select(rb).unwrap();
    y.committed(restored.tabs[0], 1);
    assert_eq!(y.b.tab(rb).unwrap().panel, Some(Panel::Crashed));
    y.b.shell_mut().reload(rb, native_shell::NavCause::User).unwrap();
    y.committed(rb, 1);
    assert_eq!(y.creates().last().unwrap(), &("https://b.test/".to_owned(), "user".to_owned()));
}

#[test]
fn a_hostile_session_file_is_bounded() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let bad = json!({"version": 1, "active": 7, "spaces": [
        {"name": "s", "identity": 1, "pinned": 99, "selected": 99, "tabs": [
            {"engine": "fake", "url": "javascript:alert(1)", "title": "x"},
            {"engine": "fake", "url": "file:///etc/passwd", "title": "x"},
            {"engine": "nosuch", "url": "https://a.test/", "title": "x"},
            {"engine": "fake", "url": "https://ok.test/", "title": "t\u{0007}itle", "panel": "weird"}
        ]},
        {"name": "bad", "identity": -1, "tabs": []}
    ]});
    let r = x.b.restore_value(&bad).unwrap();
    assert_eq!(r.tabs.len(), 1);
    assert_eq!(r.skipped.len(), 4, "{:?}", r.skipped);
    let t = x.b.tab(r.tabs[0]).unwrap();
    assert_eq!((t.title.as_str(), t.panel.clone()), ("title", Some(Panel::HostFailed("restored".into()))));
    assert!(x.b.restore_value(&json!({"version": 9, "spaces": []})).is_err());
    let events = x.b.tick();
    assert!(!events.iter().any(|e| matches!(e, BrowserEvent::Shell(ShellEvent::Committed { .. }))));
}

/// §17a.1 item 1 (fix round 3, the integration lead's decision): a tab ended by the size
/// bound (`TabFault("layer_config_timeout")`) is restored holding that panel, like every
/// other tab fault: nothing loads it but the user's reload, so a page that stalls its host
/// cannot loop through restores.
#[test]
fn a_tab_ended_by_the_size_bound_is_restored_holding_its_panel() {
    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let saved = json!({"version": 1, "active": 0, "spaces": [
        {"name": "s", "identity": 1, "pinned": 0, "selected": 0, "tabs": [
            {"engine": "fake", "url": "https://alice.test/", "title": "a", "panel": "tab_fault:layer_config_timeout"}
        ]}
    ]});
    let created = x.creates().len();
    let r = x.b.restore_value(&saved).unwrap();
    assert_eq!(r.tabs.len(), 1);
    assert_eq!(r.loading, None, "the restored tab does not load");
    x.run_for(Duration::from_millis(100));
    assert_eq!(x.creates().len(), created, "nothing loads");
    assert_eq!(x.b.tab(r.tabs[0]).unwrap().panel, Some(Panel::TabFault("layer_config_timeout".into())));
}

#[test]
fn confirmed_new_tab_loads_one_destination_and_preserves_typed_credit() {
    use native_shell::omnibox::{Interpretation, Suggestion};

    let mut f = fx(&[], Presentation::Frames);
    let mut x = Bx::new(&mut f, Histories::in_memory());
    let original = x.open("https://a.test/", true);
    let switch = Suggestion { kind: SuggestionKind::OpenTab(original), url: "https://a.test/".into(), title: String::new() };
    assert!(x.b.open_from_bar("fake", "", Some(&switch)).is_err());
    assert!(x.b.open_from_bar("fake", "", None).is_err());
    assert!(x.b.open_from_bar("fake", "file:///example", None).is_err());
    assert_eq!(x.b.visible(), Some(original));
    assert_eq!(x.b.strip().active_space().tabs, vec![original]);

    let (typed, _) = x.b.open_from_bar("fake", "b.test/x", None).unwrap();
    x.committed(typed, 1);
    let place = x.b.histories().of(1).unwrap().place("https://b.test/x").unwrap().unwrap();
    assert_eq!((place.visits, place.typed), (1, 1));

    let row = Suggestion { kind: SuggestionKind::Search, title: "red fox".into(), url: "https://ignored.test/".into() };
    let (search, result) = x.b.open_from_bar("fake", "", Some(&row)).unwrap();
    let Interpretation::Search { query, address } = result else { panic!("expected search") };
    assert_eq!(query, "red fox");
    assert_ne!(address, row.url);
    x.committed(search, 1);
    assert_eq!(x.b.tab(search).unwrap().nav.url(), address);
    let urls: Vec<_> = x.creates().into_iter().map(|(url, _)| url).collect();
    assert_eq!(urls, ["https://a.test/", "https://b.test/x", address.as_str()]);
}
