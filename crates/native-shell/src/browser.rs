//! The browser model a UI toolkit drives (D7 is not decided, so no widgets): the shell core
//! ([`Shell`]), the tab strip ([`Strip`]), history ([`Histories`]), settings and the
//! address bar ([`Omnibox`]), kept in step. A front end calls [`Browser::tick`] once per
//! display refresh and draws from [`Browser::strip`], [`Browser::shell`] and
//! [`Browser::address`], applying the [`BrowserEvent`]s.
//!
//! - **What is on screen** is the selected (focused) tab of the active space, with the other
//!   side of its split if it is one ([`Strip::visible_tabs`]), and only those tabs are
//!   visible to their engines. Every strip change (select, focus, split, join, close, move,
//!   a space switch) updates visibility in the core by the difference only: a tab that
//!   stays on screen gets no command, so moving the focus between the sides sends none.
//! - **Focus** ([`Browser::visible`]) is where the address bar and its navigation go; the
//!   bar's unsent text is dropped when the focus moves.
//! - **Discard and restore** (ADR-5, contract §15.4): a hidden tab can be discarded; its
//!   target closes and it keeps its address under [`Panel::Unloaded`]. Selecting a
//!   discarded tab or a tab from session restore is the user's reload of it (cause `user`).
//! - **Session restore** reopens every tab unloaded; only the visible one loads. A tab that
//!   ended under a panel (a crash, a tab fault, a host failure, the restart limit) keeps that
//!   panel: it is never reloaded by the restore or by selecting it, only by the user's
//!   reload on its panel (§15.4: the culprit tab is not reloaded).
//! - **History** is written from [`ShellEvent::Committed`] only, from the tab's navigation
//!   record, into the tab's identity's own database (I2).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use native_engine::{Refusal, SlotKey};
use serde_json::{json, Value};

use crate::core::{DiscardRefusal, Shell, ShellEvent, Tab, TabId};
use crate::history::{Histories, Typed};
use crate::nav::NavCause;
use crate::omnibox::{self, AddressView, Interpretation, Omnibox, Suggestion};
use crate::origin;
use crate::settings::{read_bounded, write_atomic, Settings};
use crate::strip::{SpaceId, Split, Strip, StripError, StripEvent};
use crate::tab::Panel;

#[derive(Clone, Debug, PartialEq)]
pub enum BrowserEvent {
    Shell(ShellEvent),
    Strip(StripEvent),
    Discarded {
        tab: TabId,
    },
    /// History could not be written or read; the browser goes on without it.
    HistoryError(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserError {
    Strip(StripError),
    Shell(Refusal),
    Discard(DiscardRefusal),
    /// The address bar had nothing to do (blank text, no tab).
    Nothing,
    /// A suggestion the address bar would not load as it is (review finding 6).
    NotAddress,
    Session(String),
}

impl From<StripError> for BrowserError {
    fn from(e: StripError) -> Self {
        BrowserError::Strip(e)
    }
}
impl From<Refusal> for BrowserError {
    fn from(e: Refusal) -> Self {
        BrowserError::Shell(e)
    }
}

/// What [`Browser::restore_session`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Restored {
    pub tabs: Vec<TabId>,
    /// The tab that loads now (the visible one), if it may.
    pub loading: Option<TabId>,
    /// Entries left out, and why.
    pub skipped: Vec<String>,
}

/// The session file's version.
pub const SESSION_VERSION: u64 = 1;
const MAX_SESSION: u64 = 16 << 20;
const MAX_SPACES: usize = 64;
const MAX_TABS: usize = 4096;

// Until the new page has actually been presented, the old tab remains
// the session entry. Only the latest commit can become a history visit.
#[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
struct Reopening {
    original: TabId,
    candidate: TabId,
    visit: Option<(u64, i64)>,
}

pub struct Browser {
    shell: Shell,
    strip: Strip,
    histories: Histories,
    settings: Settings,
    omnibox: Omnibox,
    /// The address the user typed in a tab, until that tab's next commit.
    typed: BTreeMap<TabId, String>,
    /// The title last written to history, per tab.
    titles: BTreeMap<TabId, String>,
    hidden_since: BTreeMap<TabId, Instant>,
    /// The commit generation each tab's last history visit was recorded for: a commit is a
    /// visit once, and only while it is the tab's current one.
    recorded: BTreeMap<TabId, u64>,
    #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
    reopening: Option<Reopening>,
    events: Vec<BrowserEvent>,
}

/// What was on screen before a strip change: the focused tab and every visible tab.
struct OnScreen {
    focus: Option<TabId>,
    tabs: Vec<TabId>,
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

impl Browser {
    /// A browser over `shell` with one space of `identity`.
    pub fn new(shell: Shell, settings: Settings, histories: Histories, space: &str, identity: u32) -> Browser {
        Browser {
            shell,
            strip: Strip::new(space, identity),
            histories,
            settings,
            omnibox: Omnibox::default(),
            typed: BTreeMap::new(),
            titles: BTreeMap::new(),
            hidden_since: BTreeMap::new(),
            recorded: BTreeMap::new(),
            #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
            reopening: None,
            events: Vec::new(),
        }
    }

    pub fn shell(&self) -> &Shell {
        &self.shell
    }
    /// The core, for what the browser does not wrap (slots, the compositor, answers).
    pub fn shell_mut(&mut self) -> &mut Shell {
        &mut self.shell
    }
    pub fn strip(&self) -> &Strip {
        &self.strip
    }
    pub fn settings(&self) -> &Settings {
        &self.settings
    }
    pub fn set_settings(&mut self, settings: Settings) {
        self.settings = settings;
    }
    pub fn histories(&mut self) -> &mut Histories {
        &mut self.histories
    }
    pub fn tab(&self, tab: TabId) -> Option<&Tab> {
        self.shell.tab(tab)
    }
    /// The focused tab on screen (the address bar's).
    pub fn visible(&self) -> Option<TabId> {
        self.strip.visible()
    }

    /// Every tab on screen: the focused one, and the other side of its split.
    pub fn visible_tabs(&self) -> Vec<TabId> {
        self.strip.visible_tabs()
    }

    fn on_screen(&self) -> OnScreen {
        OnScreen { focus: self.visible(), tabs: self.visible_tabs() }
    }

    pub fn add_space(&mut self, name: &str, identity: u32) -> SpaceId {
        let id = self.strip.add_space(name, identity);
        self.flush_strip();
        id
    }

    /// Switches to `space`: its selected tab (and the other side of its split) goes on
    /// screen, and loads if it waits.
    pub fn activate_space(&mut self, space: SpaceId) -> Result<(), BrowserError> {
        let before = self.on_screen();
        self.strip.activate(space)?;
        self.after_strip(before)
    }

    /// Opens a tab of `engine` in `space` (the active one if `None`), loading `url` for the
    /// user. `select`: it goes on screen.
    pub fn open_tab(
        &mut self,
        space: Option<SpaceId>,
        engine: &str,
        url: &str,
        select: bool,
    ) -> Result<TabId, BrowserError> {
        self.insert_tab(space, engine, Some(url), select)
    }

    /// The start screen belongs to the shell. Attach a host only at first navigation.
    pub fn open_start_tab(&mut self, engine: &str, select: bool) -> Result<TabId, BrowserError> {
        self.insert_tab(None, engine, None, select)
    }

    fn insert_tab(
        &mut self,
        space: Option<SpaceId>,
        engine: &str,
        url: Option<&str>,
        select: bool,
    ) -> Result<TabId, BrowserError> {
        let space = space.unwrap_or(self.strip.active());
        let identity = self.strip.space(space).ok_or(StripError::UnknownSpace)?.identity;
        let slot = SlotKey { engine: engine.to_owned(), identity };
        let visible = select && space == self.strip.active();
        // What was on screen is hidden first, so no more tabs than the strip shows are ever
        // visible at a time.
        let before = self.on_screen();
        if visible {
            for old in before.tabs.iter().copied() {
                self.hide(old);
            }
        }
        let result = match url {
            Some(url) => self.shell.open_tab(slot, url, NavCause::User, visible),
            None => self.shell.new_start_tab(slot, visible),
        };
        let tab = match result {
            Ok(tab) => tab,
            Err(e) => {
                if visible {
                    for old in before.tabs {
                        let _ = self.shell.set_visible(old, true);
                        self.hidden_since.remove(&old);
                    }
                }
                return Err(e.into());
            }
        };
        // What the core shows now: the new tab alone if it opened visible (the old ones are
        // hidden already), else what was on screen.
        let shown = if visible { OnScreen { focus: before.focus, tabs: vec![tab] } } else { before };
        self.strip.add(tab, space, None)?;
        if select {
            self.strip.select(tab)?;
        }
        self.after_strip(shown)?;
        Ok(tab)
    }

    /// Selects `tab`: it gets the focus. If it is a side of its space's split, both sides
    /// are on screen (the other stays visible when the focus moves between them).
    pub fn select(&mut self, tab: TabId) -> Result<(), BrowserError> {
        let before = self.on_screen();
        self.strip.select(tab)?;
        self.after_strip(before)
    }

    /// Shows `left` and `right` (two tabs of one space) side by side; the space activates.
    /// Focus stays on the selected tab if it is one of them, else goes to `left`.
    pub fn split(&mut self, left: TabId, right: TabId) -> Result<(), BrowserError> {
        let before = self.on_screen();
        self.strip.split(left, right)?;
        self.after_strip(before)
    }

    /// Ends `space`'s split: the focused tab stays on screen alone, the other is hidden.
    /// `Ok(false)`: it had none.
    pub fn join(&mut self, space: SpaceId) -> Result<bool, BrowserError> {
        let before = self.on_screen();
        let joined = self.strip.join(space)?;
        self.after_strip(before)?;
        Ok(joined)
    }

    /// Moves the focus to the other side of the split on screen; both stay visible.
    pub fn focus_other(&mut self) -> Result<TabId, BrowserError> {
        let before = self.on_screen();
        let tab = self.strip.focus_other()?;
        self.after_strip(before)?;
        Ok(tab)
    }

    /// The split of `space`, on screen or not.
    pub fn split_of(&self, space: SpaceId) -> Option<Split> {
        self.strip.split_of(space)
    }

    pub fn close_tab(&mut self, tab: TabId) -> Result<(), BrowserError> {
        let mut before = self.on_screen();
        self.strip.remove(tab)?;
        self.close_unlisted(tab);
        before.focus = before.focus.filter(|t| *t != tab);
        before.tabs.retain(|t| *t != tab);
        self.after_strip(before)
    }

    fn close_unlisted(&mut self, tab: TabId) {
        self.shell.close_tab(tab);
        self.typed.remove(&tab);
        self.titles.remove(&tab);
        self.recorded.remove(&tab);
        self.hidden_since.remove(&tab);
    }

    /// Begin an isolated, unlisted replacement. Opening a document here
    /// does not yet change the strip, session, or history.
    #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
    pub fn begin_reopen(&mut self, original: TabId, slot: SlotKey, url: &str) -> Result<TabId, BrowserError> {
        if self.reopening.is_some() || self.visible() != Some(original) {
            return Err(BrowserError::Nothing);
        }
        let source = self.tab(original).ok_or(StripError::UnknownTab)?;
        if source.slot.identity != slot.identity {
            return Err(StripError::IdentityMismatch.into());
        }
        let candidate = self.shell.open_tab(slot, url, NavCause::User, false)?;
        self.reopening = Some(Reopening { original, candidate, visit: None });
        Ok(candidate)
    }

    /// Resolve once, after a failed attempt or the compositor receipt.
    #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
    pub fn end_reopen(&mut self, candidate: TabId, presented: bool) {
        let Some(p) = self.reopening.take_if(|p| p.candidate == candidate) else { return };
        if presented && self.visible() == Some(candidate) {
            if let Some((generation, when)) = p.visit {
                if self.tab(candidate).is_some_and(|t| t.nav.generation() == generation) {
                    self.record(candidate, when);
                }
            }
        }
    }

    /// Exchange the visible position of two independently bound pages. The
    /// outgoing page stays alive outside the strip until presentation or undo.
    #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
    pub fn exchange_reopen(&mut self, from: TabId, to: TabId) -> Result<(), BrowserError> {
        let space = self.strip.space_of(from).ok_or(StripError::UnknownTab)?;
        let identity = self.strip.space(space).ok_or(StripError::UnknownSpace)?.identity;
        let outgoing = self.tab(from).ok_or(StripError::UnknownTab)?;
        let incoming = self.tab(to).ok_or(StripError::UnknownTab)?;
        if outgoing.slot.identity != identity || incoming.slot.identity != identity {
            return Err(StripError::IdentityMismatch.into());
        }
        if incoming.visible || incoming.binding.is_none() || incoming.panel.is_some() {
            return Err(BrowserError::Nothing);
        }
        let before = self.on_screen();
        self.strip.replace_tab(from, to)?;
        // A bound incoming tab can be shown without another launch. Keep
        // the detached original out of the discard timer while waiting.
        let result = self.after_strip(before);
        self.hidden_since.remove(&from);
        // A user may already be on a different tab when an exchange
        // is undone. This incoming tab is now a normal background tab.
        if self.tab(to).is_some_and(|t| !t.visible) {
            self.hidden_since.insert(to, Instant::now());
        }
        result
    }

    /// Only the non-listed half of an in-progress exchange can be retired.
    #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
    pub fn retire_unlisted(&mut self, tab: TabId) -> Result<(), BrowserError> {
        if self.strip.space_of(tab).is_some() {
            return Err(StripError::Duplicate.into());
        }
        self.close_unlisted(tab);
        Ok(())
    }

    pub fn move_tab(&mut self, tab: TabId, space: SpaceId, index: usize) -> Result<usize, BrowserError> {
        let before = self.on_screen();
        let at = self.strip.move_tab(tab, space, index)?;
        self.after_strip(before)?;
        Ok(at)
    }

    pub fn pin(&mut self, tab: TabId, pinned: bool) -> Result<(), BrowserError> {
        self.strip.pin(tab, pinned)?;
        self.flush_strip();
        Ok(())
    }

    /// Discards a hidden tab (ADR-5).
    pub fn discard(&mut self, tab: TabId) -> Result<(), BrowserError> {
        self.shell.discard(tab).map_err(BrowserError::Discard)?;
        self.hidden_since.remove(&tab);
        self.events.push(BrowserEvent::Discarded { tab });
        Ok(())
    }

    fn hide(&mut self, tab: TabId) {
        let _ = self.shell.set_visible(tab, false);
        self.hidden_since.insert(tab, Instant::now());
    }

    /// After a strip change: the core's visibility follows the strip's, by the difference
    /// only. Tabs that left the screen are hidden first; tabs that came on are shown (each
    /// tried, the first refusal returned); a tab on screen before and after gets nothing.
    fn after_strip(&mut self, before: OnScreen) -> Result<(), BrowserError> {
        let now = self.on_screen();
        self.flush_strip();
        if before.focus != now.focus {
            self.omnibox.revert();
        }
        for old in before.tabs.iter().copied().filter(|t| !now.tabs.contains(t)) {
            if self.shell.tab(old).is_some() {
                self.hide(old);
            }
        }
        let mut result: Result<(), BrowserError> = Ok(());
        for new in now.tabs.iter().copied().filter(|t| !before.tabs.contains(t)) {
            self.hidden_since.remove(&new);
            // An unloaded tab loads now, as the user's (§15.4).
            if let Err(e) = self.shell.set_visible(new, true) {
                if result.is_ok() {
                    result = Err(e.into());
                }
            }
        }
        result
    }

    fn flush_strip(&mut self) {
        self.events.extend(self.strip.take_events().into_iter().map(BrowserEvent::Strip));
    }

    // ---- address bar ----

    /// What the address bar shows for the focused tab.
    pub fn address(&self) -> Option<AddressView> {
        let id = self.visible()?;
        let mut view = self.omnibox.view(self.shell.tab(id)?);
        // The shell can accept a navigation while its host slot is still
        // being reclaimed. It has no navigation id until the new host binds.
        // Show only a pending hint, with the same filtering as a bound load.
        if let Some(url) = self.shell.waiting_for_host(id) {
            view.pending = Some(omnibox::shown_pending(url));
        }
        Some(view)
    }

    /// The user typed `text` in the address bar of the focused tab.
    pub fn edit_address(&mut self, text: &str) {
        if let Some(tab) = self.visible() {
            self.omnibox.edit(tab, text);
        }
    }

    pub fn revert_address(&mut self) {
        self.omnibox.revert();
    }

    /// The user confirmed the address bar: the focused tab navigates (cause `user`). The
    /// bar shows the committed address with the navigation pending until it commits.
    pub fn submit_address(&mut self) -> Result<Interpretation, BrowserError> {
        let tab = self.visible().ok_or(BrowserError::Nothing)?;
        let what = self.omnibox.submit(tab, &self.settings.search).ok_or(BrowserError::Nothing)?;
        let url = match &what {
            Interpretation::Address(url) => url.clone(),
            Interpretation::Search { address, .. } => address.clone(),
            // Nothing loads and nothing goes to the search provider; the front end says why.
            Interpretation::Refused(_) => return Ok(what),
        };
        self.shell.navigate(tab, &url, NavCause::User)?;
        match &what {
            Interpretation::Address(url) => {
                self.typed.insert(tab, url.clone());
            }
            Interpretation::Search { .. } | Interpretation::Refused(_) => {
                self.typed.remove(&tab);
            }
        }
        Ok(what)
    }

    fn suggestion_destination(&self, suggestion: &Suggestion) -> Result<Interpretation, BrowserError> {
        use omnibox::SuggestionKind;
        Ok(match suggestion.kind {
            SuggestionKind::OpenTab(_) => return Err(BrowserError::NotAddress),
            SuggestionKind::History | SuggestionKind::Address => {
                match omnibox::interpret(&suggestion.url, &self.settings.search) {
                    Some(Interpretation::Address(url)) if url == suggestion.url => Interpretation::Address(url),
                    _ => return Err(BrowserError::NotAddress),
                }
            }
            SuggestionKind::Search => {
                match omnibox::interpret(&format!("?{}", suggestion.title), &self.settings.search) {
                    Some(found @ Interpretation::Search { .. }) => found,
                    _ => return Err(BrowserError::NotAddress),
                }
            }
        })
    }

    /// Use a single navigation for a confirmed new tab. An intermediate blank
    /// document can otherwise commit after submit and erase a pending failure.
    pub fn open_from_bar(
        &mut self,
        engine: &str,
        text: &str,
        chosen: Option<&Suggestion>,
    ) -> Result<(TabId, Interpretation), BrowserError> {
        let what = match chosen {
            Some(row) => self.suggestion_destination(row)?,
            None => omnibox::interpret(text, &self.settings.search).ok_or(BrowserError::Nothing)?,
        };
        let url = match &what {
            Interpretation::Address(url) | Interpretation::Search { address: url, .. } => url,
            Interpretation::Refused(_) => return Err(BrowserError::NotAddress),
        };
        let tab = self.open_tab(None, engine, url, true)?;
        self.omnibox.revert();
        if let Interpretation::Address(address) = &what {
            self.typed.insert(tab, address.clone());
        }
        Ok((tab, what))
    }

    /// The user picked `suggestion` in the address bar. It goes through the bar's own
    /// checks, never straight to a load: an address only if [`omnibox::interpret`] gives
    /// back exactly that address, a search recomputed from its text with the provider of
    /// the settings, an open tab only of the active space's identity.
    pub fn accept_suggestion(&mut self, suggestion: &Suggestion) -> Result<Interpretation, BrowserError> {
        use omnibox::SuggestionKind;
        if let SuggestionKind::OpenTab(id) = suggestion.kind {
            let identity = self.strip.active_space().identity;
            let t = self.shell.tab(id).ok_or(BrowserError::NotAddress)?;
            if t.slot.identity != identity {
                return Err(BrowserError::NotAddress);
            }
            let url = t.nav.url().to_owned();
            self.omnibox.revert();
            self.select(id)?;
            return Ok(Interpretation::Address(url));
        }
        let what = self.suggestion_destination(suggestion)?;
        let tab = self.visible().ok_or(BrowserError::Nothing)?;
        let url = match &what {
            Interpretation::Address(url) | Interpretation::Search { address: url, .. } => url.clone(),
            Interpretation::Refused(_) => return Err(BrowserError::NotAddress),
        };
        self.omnibox.revert();
        self.shell.navigate(tab, &url, NavCause::User)?;
        match &what {
            Interpretation::Address(url) => self.typed.insert(tab, url.clone()),
            _ => self.typed.remove(&tab),
        };
        Ok(what)
    }

    /// Suggestions for `text` in the active space's identity: open tabs of that identity
    /// and its history only (I2).
    pub fn suggestions(&mut self, text: &str) -> Vec<Suggestion> {
        let identity = self.strip.active_space().identity;
        let limit = self.settings.max_suggestions as usize;
        let history = if self.settings.suggest_history {
            match self.histories.of(identity).and_then(|h| h.suggest(text, limit)) {
                Ok(found) => found,
                Err(e) => {
                    self.events.push(BrowserEvent::HistoryError(e.to_string()));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let tabs: Vec<&Tab> = if self.settings.suggest_open_tabs {
            self.strip.tabs().filter_map(|t| self.shell.tab(t)).collect()
        } else {
            Vec::new()
        };
        omnibox::suggestions(text, identity, tabs.into_iter(), &history, &self.settings.search, limit)
    }

    // ---- history ----

    /// Clears `identity`'s history: all of it, or the visits in `[from_ms, to_ms)`.
    pub fn clear_history(&mut self, identity: u32, range: Option<(i64, i64)>) -> Result<(), String> {
        let h = self.histories.of(identity).map_err(|e| e.to_string())?;
        match range {
            None => h.clear(),
            Some((from, to)) => h.clear_range(from, to, now_ms()),
        }
        .map_err(|e| e.to_string())?;
        #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
        if let Some(p) = &mut self.reopening {
            if self.shell.tab(p.candidate).is_some_and(|t| t.slot.identity == identity)
                && p.visit.is_some_and(|(_, at)| range.is_none_or(|(from, to)| (from..to).contains(&at)))
            {
                p.visit = None;
            }
        }
        Ok(())
    }

    fn record(&mut self, tab: TabId, at_ms: i64) {
        let typed = self.typed.remove(&tab);
        let Some(t) = self.shell.tab(tab) else { return };
        let typed = if typed.as_deref() == Some(t.nav.url()) { Typed::Yes } else { Typed::No };
        let result = self.histories.of_tab(t).and_then(|h| h.record_commit(t, typed, at_ms));
        self.titles.remove(&tab);
        if let Err(e) = result {
            self.events.push(BrowserEvent::HistoryError(e.to_string()));
        }
    }

    fn sync_titles(&mut self) {
        let changed: Vec<TabId> = self
            .strip
            .tabs()
            .filter(|id| {
                #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
                if self.reopening.as_ref().is_some_and(|p| p.candidate == *id) {
                    return false;
                }
                self.shell.tab(*id).is_some_and(|t| {
                    t.binding.is_some()
                        && t.nav.generation() > 0
                        && !t.title.is_empty()
                        && self.titles.get(id) != Some(&t.title)
                })
            })
            .collect();
        for id in changed {
            let t = self.shell.tab(id).expect("listed");
            let title = t.title.clone();
            if let Err(e) = self.histories.of_tab(t).and_then(|h| h.set_title(t)) {
                self.events.push(BrowserEvent::HistoryError(e.to_string()));
            }
            self.titles.insert(id, title);
        }
    }

    // ---- the refresh ----

    /// Once per display refresh: the core's tick, history, titles and the discard timer.
    pub fn tick(&mut self) -> Vec<BrowserEvent> {
        let events = self.shell.tick();
        self.absorb(events)
    }

    /// The rest of [`Browser::tick`] for a refresh whose core tick someone else ran: a
    /// compositor ticks the core itself (`Compositor::frame`) and returns its events, which
    /// go here, so the core ticks exactly once per refresh and history still sees every
    /// commit.
    pub fn absorb(&mut self, shell_events: Vec<ShellEvent>) -> Vec<BrowserEvent> {
        for event in shell_events {
            // A visit is the tab's current confirmed commit, recorded once: a replayed event,
            // a stale one (the tab committed again since) or an invented generation is not.
            if let ShellEvent::Committed { tab, generation } = &event {
                let current = self.shell.tab(*tab).map(|t| t.nav.generation());
                if current == Some(*generation) && self.recorded.get(tab) != Some(generation) {
                    self.recorded.insert(*tab, *generation);
                    self.record_or_defer(*tab, *generation);
                }
            }
            self.events.push(BrowserEvent::Shell(event));
        }
        self.sync_titles();
        if let Some(after) = self.settings.discard_hidden_after_s {
            let after = Duration::from_secs(after.into());
            let due: Vec<TabId> =
                self.hidden_since.iter().filter(|(_, since)| since.elapsed() >= after).map(|(t, _)| *t).collect();
            for tab in due {
                match self.discard(tab) {
                    Ok(()) => {}
                    // Kept live for now (loading, a prompt, input, exempt): try again later.
                    Err(BrowserError::Discard(
                        DiscardRefusal::Loading
                        | DiscardRefusal::Prompt
                        | DiscardRefusal::Input
                        | DiscardRefusal::Exempt,
                    )) => {
                        self.hidden_since.insert(tab, Instant::now());
                    }
                    Err(_) => {
                        self.hidden_since.remove(&tab);
                    }
                }
            }
        }
        self.flush_strip();
        std::mem::take(&mut self.events)
    }

    fn record_or_defer(&mut self, tab: TabId, _generation: u64) {
        let at = now_ms();
        #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
        if let Some(p) = self.reopening.as_mut().filter(|p| p.candidate == tab) {
            p.visit = Some((_generation, at));
            return;
        }
        self.record(tab, at);
    }

    pub fn wait(&mut self, timeout: Duration) {
        self.shell.wait(timeout);
    }

    // ---- session ----

    /// The session as JSON: spaces, their tabs (engine, address, title, panel), pinned
    /// counts and selections. Addresses are those the shell would load (committed, or saved
    /// for an unloaded tab), never a pending one the engine has not committed.
    pub fn session(&self) -> Value {
        let spaces: Vec<Value> = self
            .strip
            .spaces()
            .iter()
            .map(|s| {
                let mut pinned = 0;
                let mut selected = Value::Null;
                let mut tabs = Vec::new();
                for (index, id) in s.tabs.iter().enumerate() {
                    let entry = *id;
                    #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
                    let entry = self.reopening.as_ref().filter(|p| p.candidate == entry).map_or(entry, |p| p.original);
                    let Some(t) = self.shell.tab(entry) else { continue };
                    let Some(url) = t.resume_url() else { continue };
                    if Some(*id) == s.selected {
                        selected = json!(tabs.len());
                    }
                    if index < s.pinned {
                        pinned += 1;
                    }
                    let panel = match &t.panel {
                        None | Some(Panel::Unloaded) => Value::Null,
                        Some(Panel::Crashed) => json!("crashed"),
                        Some(Panel::TabFault(r)) => json!(format!("tab_fault:{r}")),
                        Some(Panel::HostFailed(r)) => json!(format!("host_failed:{r}")),
                        Some(Panel::RestartLimit) => json!("restart_limit"),
                    };
                    tabs.push(json!({"engine": t.slot.engine, "url": url, "title": t.title, "panel": panel}));
                }
                json!({"name": s.name, "identity": s.identity, "pinned": pinned, "selected": selected, "tabs": tabs})
            })
            .collect();
        let active = self.strip.spaces().iter().position(|s| s.id == self.strip.active()).unwrap_or(0);
        json!({"version": SESSION_VERSION, "active": active, "spaces": spaces})
    }

    pub fn save_session(&self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_string(&self.session()).expect("json") + "\n";
        write_atomic(path, text.as_bytes())
    }

    /// Reopens a saved session into an empty browser. Every tab comes back unloaded; only
    /// the visible one loads, as the user's, unless it ended under a panel.
    pub fn restore_session(&mut self, path: &Path) -> Result<Restored, BrowserError> {
        let text = read_bounded(path, MAX_SESSION).map_err(|e| BrowserError::Session(e.to_string()))?;
        let value: Value = serde_json::from_str(&text).map_err(|_| BrowserError::Session("not_json".into()))?;
        self.restore_value(&value)
    }

    pub fn restore_value(&mut self, value: &Value) -> Result<Restored, BrowserError> {
        if self.strip.tabs().next().is_some() {
            return Err(BrowserError::Session("not_empty".into()));
        }
        match value.get("version").and_then(Value::as_u64) {
            Some(v) if v <= SESSION_VERSION => {}
            _ => return Err(BrowserError::Session("bad_version".into())),
        }
        let spaces = value.get("spaces").and_then(Value::as_array).ok_or(BrowserError::Session("no_spaces".into()))?;
        let mut out = Restored::default();
        let mut kept = Vec::new();
        for (si, space) in spaces.iter().take(MAX_SPACES).enumerate() {
            let name = space.get("name").and_then(Value::as_str).unwrap_or("Space");
            let Some(identity) = space.get("identity").and_then(Value::as_u64).and_then(|i| u32::try_from(i).ok())
            else {
                out.skipped.push(format!("space {si}: bad identity"));
                continue;
            };
            let saved_pinned = space.get("pinned").and_then(Value::as_u64).unwrap_or(0) as usize;
            let selected_index = space.get("selected").and_then(Value::as_u64).map(|i| i as usize);
            let mut ids = Vec::new();
            let (mut pinned, mut selected) = (0, None);
            for (ti, tab) in space.get("tabs").and_then(Value::as_array).into_iter().flatten().enumerate() {
                if out.tabs.len() >= MAX_TABS {
                    out.skipped.push(format!("space {si} tab {ti}: too many tabs"));
                    break;
                }
                let engine = tab.get("engine").and_then(Value::as_str).filter(|e| !e.is_empty() && e.len() <= 32);
                let url = tab.get("url").and_then(Value::as_str).filter(|u| restorable(u));
                let (Some(engine), Some(url)) = (engine, url) else {
                    out.skipped.push(format!("space {si} tab {ti}: bad engine or address"));
                    continue;
                };
                let title: String = tab
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(1024)
                    .collect();
                let panel = tab.get("panel").and_then(Value::as_str).map(held_panel);
                let slot = SlotKey { engine: engine.to_owned(), identity };
                match self.shell.open_unloaded(slot, url, &title, panel) {
                    Ok(id) => {
                        if ti < saved_pinned {
                            pinned += 1;
                        }
                        if Some(ti) == selected_index {
                            selected = Some(id);
                        }
                        ids.push(id);
                        out.tabs.push(id);
                    }
                    Err(e) => out.skipped.push(format!("space {si} tab {ti}: {}", e.reason())),
                }
            }
            kept.push(self.strip.restore_space(name, identity, ids, pinned, selected));
        }
        if kept.is_empty() {
            return Err(BrowserError::Session("no_spaces".into()));
        }
        let active = value.get("active").and_then(Value::as_u64).unwrap_or(0) as usize;
        self.strip.replace_spaces(kept, active);
        // Splits are not saved: the restored screen is the focused tab alone.
        if let Some(visible) = self.visible() {
            let waits = self.shell.tab(visible).is_some_and(|t| t.panel == Some(Panel::Unloaded));
            self.shell.set_visible(visible, true)?;
            if waits {
                out.loading = Some(visible);
            }
        }
        Ok(out)
    }
}

/// An address a session may hold: one the shell shows as committed.
fn restorable(url: &str) -> bool {
    origin::loadable(url)
}

/// A saved panel: the tab keeps it and loads only from its reload.
fn held_panel(text: &str) -> Panel {
    match text.split_once(':') {
        _ if text == "crashed" => Panel::Crashed,
        _ if text == "restart_limit" => Panel::RestartLimit,
        Some(("tab_fault", r)) => Panel::TabFault(r.chars().take(64).collect()),
        Some(("host_failed", r)) => Panel::HostFailed(r.chars().take(64).collect()),
        _ => Panel::HostFailed("restored".into()),
    }
}
