//! The shell core: tabs, their navigation records and covers, over the engine supervisor.
//! No UI toolkit: a front end calls [`Shell::tick`] once per display refresh and draws
//! from [`Shell::tab`].
//!
//! - **Targets** are global and never reused: a tab that moves to a new host gets a new
//!   target id, so a late message of the old binding can never reach it. The compositor's
//!   calls ([`Shell::content_frame`], [`Shell::host_fault`]) name the target for the same
//!   reason.
//! - **Classes** (contract §7.4): cross-document commits apply at most once per target per
//!   refresh (`CommitQueue`, which settles the navigations of the commits it collapsed);
//!   latest-state values are coalesced and paced, never fatal (`Paced`), except one that
//!   turns secure text entry on, which applies at once; requests wait for their document's
//!   commit (`Requests`) and are asked under the origin the shell knows, or refused
//!   without UI; console lines go to a ring.
//! - **Faults.** A fault a page could cause ends only its tab (`commit_url_not_allowed`,
//!   `origin_changed_without_commit`, `url_too_long`). A fault only a wrong host sends ends
//!   the host (`generation_not_increasing`, `unknown_navigation`), naming the tab.
//! - **Restart** (§15): when a failed host is reaped and its slot may restart, the
//!   reference `restore_plan` decides: only a failure that names exactly one tab reloads
//!   the other visible tabs, as `restore`, and only on a host that declared
//!   `restore_full`; the named tab keeps its panel; hidden tabs load when selected.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use native_engine::schema::{
    Class, ConsoleLevel, Event, NoticeKind, Presentation, RequestDetail, RequestKind, TextMode,
};
use native_engine::{Command, HostId, HostSpec, Refusal, SlotKey, Supervisor, SupervisorConfig, SupervisorEvent};
use native_surface::latest::{Answer, Offer, Paced, Requests};
use native_surface::restart::{restore_plan, Cause, Decision, FailureKind, Start, TabAtFailure, TabPlan};

use crate::commits::{CommitIds, CommitQueue};
use crate::hook::CompositorHook;
use crate::lifecycle::{Life, LifeRule, ShellHold};
use crate::nav::{Apply, NavCause, NavRecord};
use crate::origin;
use crate::tab::{Cover, Panel};

#[derive(Clone, Debug)]
pub struct ShellConfig {
    pub supervisor: SupervisorConfig,
    /// Latest-state values applied at once per second (over it they are deferred to the
    /// next refresh, never refused).
    pub latest_per_second: u32,
    pub latest_burst: u32,
    /// Console lines kept per tab.
    pub console_lines: usize,
    /// Remote-layer mode: how long after `first_paint` the cover lifts (one refresh).
    pub remote_layer_hold: Duration,
    /// When hidden tabs are frozen (contract §21.9).
    pub lifecycle: LifeRule,
    /// A ready host with no tab bound to it this long is asked to quit by the shell itself
    /// (the same rule for every engine; M1 T3: zero engine processes while idle). `None`:
    /// only [`Shell::stop_idle_hosts`] stops one.
    pub idle_stop: Option<Duration>,
}

impl Default for ShellConfig {
    fn default() -> Self {
        ShellConfig {
            supervisor: SupervisorConfig::default(),
            latest_per_second: 600,
            latest_burst: 64,
            console_lines: 256,
            remote_layer_hold: Duration::from_millis(16),
            lifecycle: LifeRule::default(),
            idle_stop: Some(Duration::from_secs(10)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TabId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding {
    pub host: HostId,
    pub target: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    pub context_id: u32,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
}

/// Remote-layer mode (§17a.1 item 1): the size the host's published tree has, as its last
/// `layer_config` said, and when that arrived (the compositor shows a larger size only one
/// hold after it: the host's word is not a displayed frame, §17a item 3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerSize {
    pub config_seq: u32,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub at: Instant,
}

/// A tab as the shell knows it. Read-only outside the shell.
#[derive(Clone, Debug)]
pub struct Tab {
    pub id: TabId,
    pub slot: SlotKey,
    pub binding: Option<Binding>,
    pub nav: NavRecord,
    pub cover: Cover,
    pub panel: Option<Panel>,
    pub visible: bool,
    /// The tab's content process does not respond (content_hang).
    pub hung: bool,
    /// The host does not respond (the supervisor's watchdog).
    pub quiet: bool,
    pub title: String,
    pub favicon: Option<Vec<u8>>,
    pub favicon_revision: u64,
    /// (back, forward) from this target. Older signed hosts cannot report bounds.
    pub history_bounds: Option<(bool, bool)>,
    /// Effective page scale reported by the host for this document.
    pub zoom_percent: Option<u16>,
    pub loading: bool,
    pub progress: f64,
    pub text_mode: TextMode,
    /// Secure keyboard entry: on from a password field's text_input at once.
    pub secure_entry: bool,
    pub notices: BTreeMap<NoticeKind, u64>,
    pub console: VecDeque<(ConsoleLevel, String)>,
    pub layer: Option<Layer>,
    /// Remote-layer mode: the tree's size after the newest TARGET_CONFIG the host applied.
    pub layer_size: Option<LayerSize>,
    /// Remote-layer mode: the cover state last sent to the host.
    cover_sent: Option<bool>,
    crash_held: Option<u64>,
    /// The address an unloaded tab loads when the user selects it (discarded, from session
    /// restore). Not an address the bar shows as committed.
    resume: Option<String>,
    /// The front end exempts this tab from discarding (media, capture, agent control, a
    /// transfer: ADR-5's exemptions the core cannot see). Also never frozen.
    pub exempt: bool,
    /// Running, background or frozen, and why (contract §21.9).
    pub life: Life,
}

impl Tab {
    /// Input reaches the page only when it shows its own committed document.
    pub fn accepts_input(&self) -> bool {
        self.binding.is_some() && !self.cover.covered() && self.panel.is_none() && !self.hung && !self.quiet
    }

    /// What a load of this tab without a host loads: the address saved for an unloaded tab,
    /// else the committed one.
    pub fn resume_url(&self) -> Option<&str> {
        self.resume.as_deref().filter(|url| origin::loadable(url)).or(self.nav.resumable())
    }
}

/// Why [`Shell::discard`] kept a tab live (ADR-5's exemptions the core can see).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscardRefusal {
    UnknownTab,
    /// The tab is on screen.
    Visible,
    /// Not live: no host, or a panel.
    NotLive,
    /// A navigation is in progress, or nothing committed yet.
    Loading,
    /// A prompt of the tab is shown or held.
    Prompt,
    /// A text field has focus: the user may have typed something not saved.
    Input,
    /// The front end exempted it (media, capture, agent control, a transfer).
    Exempt,
    /// Nothing it could load again as the user's: its document is an error page of a
    /// navigation the page chose, with no committed address before it.
    NotResumable,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ShellEvent {
    /// A host is ready. `tree`: what bounds its process tree (the supervisor's words: a
    /// cgroup and how it is confined, or the fallback and why); the front end can show it.
    HostReady {
        slot: SlotKey,
        tree: String,
    },
    /// A host was reaped (after a failure, or stopped on request). `left`: what of its
    /// process tree could not be ended; `None` means zero processes are left.
    HostEnded {
        slot: SlotKey,
        left: Option<String>,
    },
    Committed {
        tab: TabId,
        generation: u64,
    },
    PageMenu {
        tab: TabId,
        target: u64,
        generation: u64,
        link: String,
        selection: bool,
        editable: bool,
    },
    Uncovered {
        tab: TabId,
    },
    /// Show a prompt for the committed document of `tab` (host generation `generation`),
    /// whose origin is `origin`. A `NewWindow` prompt is allowed with
    /// [`Shell::open_window`], which needs `req` and `generation`.
    Prompt {
        tab: TabId,
        kind: RequestKind,
        req: u64,
        generation: u64,
        origin: String,
        detail: RequestDetail,
    },
    PromptClosed {
        tab: TabId,
        kind: RequestKind,
    },
    /// A request was refused without UI: one of its kind was pending, its document is not
    /// the committed one, or the channel refused it over its tab's request share (§21.8).
    /// The front end can say that something was blocked.
    Refused {
        tab: TabId,
        kind: RequestKind,
        req: u64,
    },
    TabFault {
        tab: TabId,
        reason: String,
    },
    Crashed {
        tab: TabId,
    },
    HostFailed {
        slot: SlotKey,
        reason: String,
        kind: FailureKind,
        tab: Option<TabId>,
    },
    /// The restart plan ran: these tabs load in a new host.
    Restored {
        slot: SlotKey,
        loading: Vec<TabId>,
    },
}

/// A commit read from a host, waiting for its refresh.
#[derive(Clone, Debug)]
struct CommitEvent {
    host: HostId,
    gen: u64,
    nav: u64,
    url: String,
    secure_content: bool,
    error: Option<i32>,
}

impl CommitIds for CommitEvent {
    fn gen(&self) -> u64 {
        self.gen
    }
    fn nav(&self) -> u64 {
        self.nav
    }
}

struct SlotFailure {
    tabs: Vec<(TabId, TabAtFailure)>,
}

pub struct Shell {
    config: ShellConfig,
    sup: Supervisor,
    epoch: Instant,
    tabs: BTreeMap<TabId, Tab>,
    next_tab: u64,
    next_target: u64,
    targets: BTreeMap<u64, TabId>,
    presentation: BTreeMap<SlotKey, Presentation>,
    restore_full: BTreeMap<SlotKey, bool>,
    failures: BTreeMap<SlotKey, SlotFailure>,
    commits: CommitQueue<CommitEvent>,
    paced: Paced<native_engine::schema::LatestKind, Event>,
    requests: Requests<RequestKind, (u64, RequestDetail)>,
    shown: BTreeMap<(u64, RequestKind), Shown>,
    out: Vec<ShellEvent>,
    hook: Option<Box<dyn CompositorHook>>,
    /// Remote-layer mode with a compositor: `commit_ack` waits for the cover (target → gen).
    acks: BTreeMap<u64, u64>,
    /// Loads waiting for their slot's old host to be reaped (`Refusal::Reaping`): started on
    /// its `Stopped` or `Reaped`, not refused (M1 WebKit review, finding 3).
    waiting: BTreeMap<TabId, (String, NavCause)>,
    /// Answered commands that start a navigation: (host, command id) → (target, nav). A
    /// `completed` with `ok: false` ends that navigation (M1 WebKit review, shell gap).
    started: BTreeMap<(HostId, u64), (u64, u64)>,
    /// Ready hosts with no tab bound: since when ([`ShellConfig::idle_stop`]).
    idle_since: BTreeMap<HostId, Instant>,
}

/// At most this many unanswered navigation commands are remembered (the supervisor keeps
/// as many outstanding per host; older answers end the host anyway).
const STARTED: usize = 1024;

/// A prompt on screen: what it was shown with.
struct Shown {
    req: u64,
    generation: u64,
    origin: String,
    detail: RequestDetail,
}

/// Why [`Shell::open_window`] opened nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowRefusal {
    /// No `NewWindow` prompt with that request id and document generation is shown for
    /// the opener: it was answered, or its document was replaced (a commit closes it).
    NotShown,
    /// The window's tab could not start; the prompt stays shown.
    Start(Refusal),
}

fn start_of(cause: NavCause) -> Start {
    match cause {
        NavCause::User => Start::User,
        NavCause::Agent => Start::Agent,
        NavCause::Page | NavCause::Restore => Start::Automatic,
    }
}

fn wire_cause(cause: NavCause) -> Cause {
    match cause {
        NavCause::User => Cause::User,
        NavCause::Agent => Cause::Agent,
        // The shell never sends a page's cause: it only starts user, agent and restore loads.
        NavCause::Restore | NavCause::Page => Cause::Restore,
    }
}

impl Shell {
    pub fn new(config: ShellConfig) -> Shell {
        Shell {
            sup: Supervisor::new(config.supervisor.clone()),
            paced: Paced::new(config.latest_per_second, config.latest_burst),
            config,
            epoch: Instant::now(),
            tabs: BTreeMap::new(),
            next_tab: 1,
            next_target: 1,
            targets: BTreeMap::new(),
            presentation: BTreeMap::new(),
            restore_full: BTreeMap::new(),
            failures: BTreeMap::new(),
            commits: CommitQueue::default(),
            requests: Requests::default(),
            shown: BTreeMap::new(),
            out: Vec::new(),
            hook: None,
            acks: BTreeMap::new(),
            waiting: BTreeMap::new(),
            started: BTreeMap::new(),
            idle_since: BTreeMap::new(),
        }
    }

    /// Installs the compositor (M1 item 2). From now on targets are bound on it before
    /// their host hears of them, commits and paints reach it in the same call, and in
    /// remote-layer mode `commit_ack` waits for [`Shell::cover_committed`]. Set it before
    /// the first tab opens; hosts started earlier have no surface channel for it.
    pub fn set_compositor(&mut self, hook: Box<dyn CompositorHook>) {
        self.hook = Some(hook);
    }

    /// The compositor committed a transaction with the cover over `target` up and the
    /// address line showing its committed address (remote-layer mode, contract §17a item
    /// 2): the host may now show the document it holds.
    pub fn cover_committed(&mut self, target: u64) {
        let Some(gen) = self.acks.remove(&target) else { return };
        let Some(&tab) = self.targets.get(&target) else { return };
        let Some(t) = self.tabs.get_mut(&tab) else { return };
        if let Some(binding) = t.binding.filter(|b| b.target == target) {
            if t.nav.host_generation() == gen {
                t.cover.acked(Instant::now());
                self.sup.send(binding.host, Command::CommitAck { target, gen });
            }
        }
    }

    /// The compositor found a fault in what `host` sent on its surface channel (or the
    /// channel broke). `target`: the tab the fault names, if exactly one (contract §15.3).
    pub fn surface_failed(&mut self, host: HostId, reason: &str, target: Option<u64>) {
        let target = target.filter(|t| {
            self.targets
                .get(t)
                .and_then(|tab| self.tabs.get(tab))
                .and_then(|t| t.binding)
                .is_some_and(|b| b.host == host)
        });
        let events = self.sup.fail_host(host, reason, target);
        for event in events {
            self.supervisor_event(event);
        }
    }

    /// A host for `slot`; a new host's surface channel goes to the compositor.
    /// A remote-layer slot gets no host while the compositor's remote-layer self-test
    /// failed (§17a: the engine is not started, `private_api_missing`).
    fn ensure_host(&mut self, slot: &SlotKey, by: Start) -> Result<HostId, Refusal> {
        if self.presentation.get(slot) == Some(&Presentation::RemoteLayer)
            && self.hook.as_ref().is_some_and(|hook| hook.remote_layer().is_err())
        {
            return Err(Refusal::PrivateApiMissing);
        }
        let host = self.sup.ensure_host(slot, by)?;
        if let Some(hook) = self.hook.as_mut() {
            if let Some(end) = self.sup.take_surface(host) {
                hook.host_started(end);
            }
        }
        Ok(host)
    }

    pub fn configure_slot(&mut self, slot: SlotKey, spec: HostSpec) {
        self.presentation.insert(slot.clone(), spec.presentation);
        self.sup.configure_slot(slot, spec);
    }

    pub fn supervisor(&self) -> &Supervisor {
        &self.sup
    }

    pub fn tab(&self, tab: TabId) -> Option<&Tab> {
        self.tabs.get(&tab)
    }

    pub fn tabs(&self) -> impl Iterator<Item = &Tab> {
        self.tabs.values()
    }

    /// A new tab loading `url` for the user or an agent.
    pub fn open_tab(&mut self, slot: SlotKey, url: &str, cause: NavCause, visible: bool) -> Result<TabId, Refusal> {
        self.new_tab(slot, url, cause, visible, None)
    }

    /// Allows the `NewWindow` prompt `req` of `opener`'s document `generation`: a new tab
    /// loads the address the request named, in the opener's engine and identity, and the
    /// host is answered `allow`. It fails unless that prompt is still shown, so the window
    /// never belongs to a document that committed after the request. Its first document, if
    /// `about:blank`, asks for permissions under the origin the prompt was shown with (I5).
    /// To refuse the window, call [`Shell::answer`] with `allow: false`.
    pub fn open_window(
        &mut self,
        opener: TabId,
        req: u64,
        generation: u64,
        visible: bool,
    ) -> Result<TabId, WindowRefusal> {
        let Some(t) = self.tabs.get(&opener) else { return Err(WindowRefusal::NotShown) };
        let Some(binding) = t.binding else { return Err(WindowRefusal::NotShown) };
        let key = (binding.target, RequestKind::NewWindow);
        let (url, origin) = match self.shown.get(&key) {
            Some(Shown { req: r, generation: g, origin, detail: RequestDetail::NewWindow { url, .. } })
                if *r == req && *g == generation && t.nav.host_generation() == generation =>
            {
                (url.clone(), origin.clone())
            }
            _ => return Err(WindowRefusal::NotShown),
        };
        let slot = t.slot.clone();
        let tab =
            self.new_tab(slot, &url, NavCause::Page, visible, Some(Some(origin))).map_err(WindowRefusal::Start)?;
        self.shown.remove(&key);
        self.requests.answered(binding.target, RequestKind::NewWindow);
        self.sup.send(binding.host, Command::Answer { target: binding.target, req, allow: true });
        Ok(tab)
    }

    /// Reserve a native start tab. No engine document competes with the first address.
    pub(crate) fn new_start_tab(&mut self, slot: SlotKey, visible: bool) -> Result<TabId, Refusal> {
        if !self.presentation.contains_key(&slot) {
            return Err(Refusal::UnknownSlot);
        }
        let id = TabId(self.next_tab);
        self.next_tab += 1;
        let presentation = self.presentation[&slot];
        self.tabs.insert(
            id,
            Tab {
                id,
                slot,
                binding: None,
                nav: NavRecord::default(),
                cover: Cover::new(presentation, self.config.remote_layer_hold),
                panel: None,
                visible,
                hung: false,
                quiet: false,
                title: String::new(),
                favicon: None,
                favicon_revision: 0,
                history_bounds: None,
                zoom_percent: None,
                loading: false,
                progress: 0.0,
                text_mode: TextMode::None,
                secure_entry: false,
                notices: BTreeMap::new(),
                console: VecDeque::new(),
                layer: None,
                layer_size: None,
                cover_sent: None,
                crash_held: None,
                resume: None,
                exempt: false,
                life: Life::default(),
            },
        );
        Ok(id)
    }

    fn new_tab(
        &mut self,
        slot: SlotKey,
        url: &str,
        cause: NavCause,
        visible: bool,
        creator: Option<Option<String>>,
    ) -> Result<TabId, Refusal> {
        let id = self.new_start_tab(slot, visible)?;
        if let Some(origin) = creator {
            self.tabs.get_mut(&id).expect("inserted").nav.inherit_from(origin.as_deref());
        }
        match self.load(id, url, cause) {
            Ok(()) => Ok(id),
            // The tab exists, under its panel, with no engine (§17a).
            Err(Refusal::PrivateApiMissing) => Ok(id),
            Err(refusal) => {
                self.tabs.remove(&id);
                Err(refusal)
            }
        }
    }

    /// Navigates `tab` to `url`. A tab without a host (failed, unloaded) gets one, if the
    /// slot's strikes allow a start for this cause.
    pub fn navigate(&mut self, tab: TabId, url: &str, cause: NavCause) -> Result<(), Refusal> {
        self.hold_for(tab, cause);
        self.load(tab, url, cause)
    }

    /// An agent's navigation or reload takes the agent's hold (§21.9): the tab runs until
    /// [`Shell::set_agent_hold`] releases it.
    fn hold_for(&mut self, tab: TabId, cause: NavCause) {
        if cause == NavCause::Agent {
            self.set_agent_hold(tab, true);
        }
    }

    /// An agent holds `tab` (it navigates it, reads it, drives it): the tab is not frozen
    /// while held, and runs again at once if it was. Released, it may be frozen after the
    /// usual grace when hidden.
    pub fn set_agent_hold(&mut self, tab: TabId, hold: bool) {
        let Some(t) = self.tabs.get_mut(&tab) else { return };
        t.life.agent_hold = hold;
        self.step_life(tab, Instant::now());
    }

    /// The lifecycle rule for one tab: sends `freeze` when it changes its mind.
    fn step_life(&mut self, tab: TabId, now: Instant) {
        let Some(t) = self.tabs.get(&tab) else { return };
        let Some(binding) = t.binding else { return };
        if t.panel.is_some() {
            return;
        }
        let hold = ShellHold {
            visible: t.visible,
            exempt: t.exempt,
            prompt: self.shown.keys().any(|(target, _)| *target == binding.target),
            navigating: t.nav.generation() == 0 || t.nav.pending().is_some() || self.waiting.contains_key(&tab),
        };
        let rule = self.config.lifecycle;
        let t = self.tabs.get_mut(&tab).expect("listed");
        if let Some(frozen) = t.life.step(hold, &rule, now) {
            self.sup.send(binding.host, Command::Freeze { target: binding.target, frozen });
        }
    }

    /// Reloads the committed address. The user's reload clears the slot's strikes.
    pub fn reload(&mut self, tab: TabId, cause: NavCause) -> Result<(), Refusal> {
        self.hold_for(tab, cause);
        let Some(t) = self.tabs.get(&tab) else { return Err(Refusal::UnknownSlot) };
        if cause == NavCause::User && t.panel.is_none() && t.binding.is_some() {
            if let Some(url) = t.nav.first_page_retry().map(str::to_owned) {
                // There is no history entry yet. Only the user's explicit
                // reload may re-issue the original navigation on this tab.
                return self.load(tab, &url, cause);
            }
        }
        let url = match t.resume_url() {
            Some(url) => url.to_owned(),
            None => t.nav.pending().map_or_else(|| "about:blank".to_owned(), |p| p.url.clone()),
        };
        if let (Some(binding), None) = (t.binding, &t.panel) {
            let t = self.tabs.get_mut(&tab).expect("checked");
            let nav = t.nav.begin(&url, cause);
            if cause == NavCause::User {
                self.sup.user_reloaded(&t.slot);
            }
            let id =
                self.sup.send(binding.host, Command::Reload { target: binding.target, nav, cause: wire_cause(cause) });
            self.note_started(binding.host, id, binding.target, nav);
            return Ok(());
        }
        self.load(tab, &url, cause)
    }

    /// One step back or forward in the engine's own session history of a loaded tab (the
    /// user's Back and Forward). The engine starts the load itself, as for a link the user
    /// clicked: it commits as the page's navigation, through the same rules. Returns whether
    /// it was sent: a tab with no live document (discarded, failed, unknown) has no history
    /// to move in, and nothing is started for it. At either end of the history the engine
    /// does nothing.
    pub fn history(&mut self, tab: TabId, back: bool) -> bool {
        let Some(t) = self.tabs.get(&tab) else { return false };
        let (Some(binding), None) = (t.binding, &t.panel) else { return false };
        self.sup.send(binding.host, Command::History { target: binding.target, back });
        true
    }

    /// Browser UI command. Pin to the document already being shown, even if a
    /// subsequent navigation commits before the host receives the message.
    pub fn page_zoom(&mut self, tab: TabId, op: native_engine::supervisor::PageZoom) {
        let Some(t) = self.tabs.get(&tab) else { return };
        let Some(b) = t.binding else { return };
        let generation = t.nav.host_generation();
        if generation != 0 && t.visible && !t.cover.covered() && t.panel.is_none() && t.nav.pending().is_none()
            && (matches!(t.slot.engine.as_str(), "chromium" | "webkit")
                || (t.slot.engine == "gecko" && t.zoom_percent.is_some()))
        {
            self.sup.send(b.host, Command::PageZoom { target: b.target, gen: generation, op });
        }
    }

    pub fn page_edit(&mut self, tab: TabId, target: u64, generation: u64, select_all: bool) {
        let Some(t) = self.tabs.get(&tab) else { return };
        let Some(b) = t.binding else { return };
        if t.visible && !t.cover.covered() && b.target == target && t.nav.host_generation() == generation
            && matches!(t.slot.engine.as_str(), "chromium" | "webkit")
        {
            self.sup.send(b.host, Command::PageEdit { target, gen: generation, select_all });
        }
    }

    fn load(&mut self, tab: TabId, url: &str, cause: NavCause) -> Result<(), Refusal> {
        let Some(t) = self.tabs.get(&tab) else { return Err(Refusal::UnknownSlot) };
        let slot = t.slot.clone();
        if let Some(binding) = t.binding {
            if t.panel.is_none() || t.panel == Some(Panel::Crashed) {
                let t = self.tabs.get_mut(&tab).expect("checked");
                t.panel = None;
                let nav = t.nav.begin(url, cause);
                if cause == NavCause::User {
                    self.sup.user_reloaded(&slot);
                }
                let id = self.sup.send(
                    binding.host,
                    Command::Navigate { target: binding.target, url: url.to_owned(), nav, cause: wire_cause(cause) },
                );
                self.note_started(binding.host, id, binding.target, nav);
                return Ok(());
            }
            // A tab fault ended the binding's target: the tab moves to a new target.
            self.unbind(tab, true);
        }
        let host = match self.ensure_host(&slot, start_of(cause)) {
            Ok(host) => host,
            Err(Refusal::Reaping) => {
                // The slot's old host is on its way out (its last tab closed and
                // `stop_idle_hosts`, or it failed): the load waits for the reap, 30-40 ms on
                // macOS, and starts then. Refusing it would end a tab the user just opened.
                self.waiting.insert(tab, (url.to_owned(), cause));
                self.tabs.get_mut(&tab).expect("checked").loading = true;
                return Ok(());
            }
            Err(refusal) => {
                if let Some(t) = self.tabs.get_mut(&tab) {
                    if refusal == Refusal::RestartLimit && t.panel.is_some() {
                        t.panel = Some(Panel::RestartLimit);
                    }
                    if refusal == Refusal::PrivateApiMissing {
                        t.panel = Some(Panel::HostFailed(refusal.reason()));
                    }
                }
                return Err(refusal);
            }
        };
        self.waiting.remove(&tab);
        self.bind(tab, host, url, cause);
        Ok(())
    }

    /// The load of `tab` waits for its slot's old host to be reaped.
    pub fn waiting_for_host(&self, tab: TabId) -> Option<&str> {
        self.waiting.get(&tab).map(|(url, _)| url.as_str())
    }

    /// Starts the loads that waited for `slot`'s old host. A start refused now ends in a
    /// panel, as a failed host would.
    fn start_waiting(&mut self, slot: &SlotKey) {
        let ids: Vec<TabId> =
            self.waiting.keys().copied().filter(|id| self.tabs.get(id).is_some_and(|t| &t.slot == slot)).collect();
        for id in ids {
            let Some((url, cause)) = self.waiting.remove(&id) else { continue };
            if self.tabs.get(&id).is_none_or(|t| t.binding.is_some()) {
                continue;
            }
            match self.load(id, &url, cause) {
                Ok(()) => {}
                Err(refusal) => {
                    self.waiting.remove(&id);
                    let t = self.tabs.get_mut(&id).expect("listed");
                    t.loading = false;
                    t.panel = Some(match refusal {
                        Refusal::RestartLimit => Panel::RestartLimit,
                        other => Panel::HostFailed(other.reason()),
                    });
                }
            }
        }
    }

    fn note_started(&mut self, host: HostId, id: Option<u64>, target: u64, nav: u64) {
        let Some(id) = id else { return };
        if self.started.len() >= STARTED {
            self.started.pop_first();
        }
        self.started.insert((host, id), (target, nav));
    }

    fn bind(&mut self, tab: TabId, host: HostId, url: &str, cause: NavCause) {
        let target = self.next_target;
        self.next_target += 1;
        self.targets.insert(target, tab);
        self.sup.target_opened(host, target);
        // Requests of generation 0 are refused before this (no document yet).
        self.requests.bind(target, 0);
        let presentation = self.presentation[&self.tabs[&tab].slot];
        let t = self.tabs.get_mut(&tab).expect("bound tab");
        t.binding = Some(Binding { host, target });
        t.life.reset();
        t.resume = None;
        t.nav.reset_for_new_host();
        t.cover.bind(presentation, target);
        t.cover_sent = None;
        t.layer = None;
        t.layer_size = None;
        t.panel = None;
        t.hung = false;
        t.quiet = false;
        t.crash_held = None;
        let nav = t.nav.begin(url, cause);
        let visible = t.visible;
        let identity = t.slot.identity;
        if let Some(hook) = self.hook.as_mut() {
            hook.target_bound(host, target, identity);
        }
        let id = self
            .sup
            .send(host, Command::Create { target, url: url.to_owned(), nav, cause: wire_cause(cause), visible });
        self.note_started(host, id, target, nav);
    }

    /// Forgets the tab's target. `host_alive`: the host is told (close, refusals).
    fn unbind(&mut self, tab: TabId, host_alive: bool) {
        let Some(binding) = self.tabs.get_mut(&tab).and_then(|t| t.binding.take()) else { return };
        let target = binding.target;
        if host_alive {
            self.sup.send(binding.host, Command::Close { target });
            self.sup.target_closed(binding.host, target);
        }
        self.acks.remove(&target);
        if let Some(hook) = self.hook.as_mut() {
            hook.target_unbound(binding.host, target);
        }
        self.targets.remove(&target);
        self.paced.close(target);
        self.commits.close(target);
        let answers = self.requests.close(target);
        self.answers(tab, binding, answers, host_alive);
        if let Some(t) = self.tabs.get_mut(&tab) {
            t.secure_entry = false;
            t.text_mode = TextMode::None;
            t.hung = false;
            t.quiet = false;
            t.cover.unbind();
            t.cover_sent = None;
            // The layer id is the binding's: the next host publishes its own (§17a).
            t.layer = None;
            t.layer_size = None;
            t.life.reset();
        }
    }

    pub fn close_tab(&mut self, tab: TabId) {
        self.waiting.remove(&tab);
        self.unbind(tab, true);
        self.tabs.remove(&tab);
        for failure in self.failures.values_mut() {
            failure.tabs.retain(|(id, _)| *id != tab);
        }
    }

    /// Asks every host that has no tab bound to it to quit (its last tab closed): no strike,
    /// and the next tab of its slot starts a new host. Returns how many were asked. A front
    /// end calls it when it wants zero engine processes while idle (M1 T3); the supervisor
    /// reaps them (`stop_grace`, then a kill).
    pub fn stop_idle_hosts(&mut self) -> usize {
        let idle = self.idle_hosts();
        for host in &idle {
            self.idle_since.remove(host);
            self.sup.stop_host(*host);
        }
        idle.len()
    }

    fn idle_hosts(&self) -> Vec<HostId> {
        let busy: Vec<HostId> = self.tabs.values().filter_map(|t| t.binding.map(|b| b.host)).collect();
        self.sup.hosts().into_iter().filter(|host| !busy.contains(host) && self.sup.is_ready(*host)).collect()
    }

    /// The shell's own idle rule ([`ShellConfig::idle_stop`]), once per refresh.
    fn stop_hosts_idle_too_long(&mut self, now: Instant) {
        let Some(after) = self.config.idle_stop else { return };
        let idle = self.idle_hosts();
        self.idle_since.retain(|host, _| idle.contains(host));
        for host in idle {
            let since = *self.idle_since.entry(host).or_insert(now);
            if now.duration_since(since) >= after {
                self.idle_since.remove(&host);
                self.sup.stop_host(host);
            }
        }
    }

    /// The user selected (or hid) a tab. An unloaded tab loads as the user's.
    pub fn set_visible(&mut self, tab: TabId, visible: bool) -> Result<(), Refusal> {
        let Some(t) = self.tabs.get_mut(&tab) else { return Err(Refusal::UnknownSlot) };
        t.visible = visible;
        if let Some(binding) = t.binding {
            // Shown: thawed first (the host also runs a target before it shows it).
            self.step_life(tab, Instant::now());
            self.sup.send(binding.host, Command::Visibility { target: binding.target, visible });
            return Ok(());
        }
        // A selected, discarded tab can still be waiting for its old
        // host to exit. In that interval a new navigation may already
        // have replaced the saved address. Selection must not replace it.
        if visible && t.panel == Some(Panel::Unloaded) && !self.waiting.contains_key(&tab) {
            // Selecting a waiting tab is the user's reload of it (§15.4): discarded, from
            // session restore, or hidden when its host failed.
            let url = t.resume_url().unwrap_or("about:blank").to_owned();
            return self.load(tab, &url, NavCause::User);
        }
        Ok(())
    }

    /// A tab that is not loaded: from session restore. It loads `url` (as the user's) when
    /// the user selects it ([`Shell::set_visible`]), never before (I4). `panel`: `None` for
    /// [`Panel::Unloaded`]; a tab that ended under a panel keeps that panel instead, and
    /// loads only from the panel's reload ([`Shell::reload`]), never by selection.
    pub fn open_unloaded(
        &mut self,
        slot: SlotKey,
        url: &str,
        title: &str,
        panel: Option<Panel>,
    ) -> Result<TabId, Refusal> {
        let Some(&presentation) = self.presentation.get(&slot) else { return Err(Refusal::UnknownSlot) };
        let id = TabId(self.next_tab);
        self.next_tab += 1;
        self.tabs.insert(
            id,
            Tab {
                id,
                slot,
                binding: None,
                nav: NavRecord::default(),
                cover: Cover::new(presentation, self.config.remote_layer_hold),
                panel: Some(panel.unwrap_or(Panel::Unloaded)),
                visible: false,
                hung: false,
                quiet: false,
                title: title.to_owned(),
                favicon: None,
                favicon_revision: 0,
                history_bounds: None,
                zoom_percent: None,
                loading: false,
                progress: 0.0,
                text_mode: TextMode::None,
                secure_entry: false,
                notices: BTreeMap::new(),
                console: VecDeque::new(),
                layer: None,
                layer_size: None,
                cover_sent: None,
                crash_held: None,
                resume: Some(url.to_owned()),
                exempt: false,
                life: Life::default(),
            },
        );
        Ok(id)
    }

    /// Discards a hidden tab (ADR-5): its target closes in its host, the tab keeps its
    /// committed address and title under [`Panel::Unloaded`], and selecting it loads that
    /// address again as the user's (§15.4). The host may then have no tab left
    /// ([`Shell::stop_idle_hosts`] ends it: zero processes, T3).
    pub fn discard(&mut self, tab: TabId) -> Result<(), DiscardRefusal> {
        let Some(t) = self.tabs.get(&tab) else { return Err(DiscardRefusal::UnknownTab) };
        let Some(binding) = t.binding else { return Err(DiscardRefusal::NotLive) };
        if t.visible {
            return Err(DiscardRefusal::Visible);
        }
        if t.panel.is_some() {
            return Err(DiscardRefusal::NotLive);
        }
        // The shell's own navigation, the page's (a form submission, a redirect chain) or
        // any load the engine reports: discarding would lose it (review finding 5).
        if t.nav.generation() == 0
            || t.nav.pending().is_some()
            || t.nav.page_pending().is_some()
            || t.loading
            || self.waiting.contains_key(&tab)
        {
            return Err(DiscardRefusal::Loading);
        }
        if self.shown.keys().any(|(target, _)| *target == binding.target) {
            return Err(DiscardRefusal::Prompt);
        }
        if t.text_mode != TextMode::None {
            return Err(DiscardRefusal::Input);
        }
        if t.exempt {
            return Err(DiscardRefusal::Exempt);
        }
        // Only an address the shell may load as the user's (review finding 2): never a
        // page-chosen address of an error document.
        let Some(resume) = t.nav.resumable().map(str::to_owned) else {
            return Err(DiscardRefusal::NotResumable);
        };
        self.unbind(tab, true);
        let t = self.tabs.get_mut(&tab).expect("checked");
        t.resume = Some(resume);
        t.panel = Some(Panel::Unloaded);
        t.loading = false;
        Ok(())
    }

    /// Marks `tab` exempt from discarding, or not.
    pub fn set_exempt(&mut self, tab: TabId, exempt: bool) {
        if let Some(t) = self.tabs.get_mut(&tab) {
            t.exempt = exempt;
        }
    }

    /// The user (or the shell's policy) answered the prompt shown for `kind`.
    pub fn answer(&mut self, tab: TabId, kind: RequestKind, allow: bool) {
        let Some(binding) = self.tabs.get(&tab).and_then(|t| t.binding) else { return };
        if let Some(Shown { req, .. }) = self.shown.remove(&(binding.target, kind)) {
            self.requests.answered(binding.target, kind);
            self.sup.send(binding.host, Command::Answer { target: binding.target, req, allow });
        }
    }

    /// The compositor showed a content frame of host generation `gen` of `target` (frames
    /// mode; M1 item 2 calls this). `target` names the binding the frame came from: a
    /// frame of a target the tab no longer has (its previous host) is ignored.
    pub fn content_frame(&mut self, target: u64, gen: u64) {
        let Some(&tab) = self.targets.get(&target) else { return };
        if let Some(t) = self.tabs.get_mut(&tab) {
            t.cover.content_frame(target, gen);
        }
    }

    /// A fault the shell found in what `target`'s host sent outside the control channel
    /// (the compositor: `fence_timeout`, `frame_rate`, a bad surface message). Ends the
    /// host, naming the tab. A fault of a target that is no longer bound (a previous host's)
    /// is ignored.
    pub fn host_fault(&mut self, target: u64, reason: &str) {
        let Some(&tab) = self.targets.get(&target) else { return };
        let Some(binding) = self.tabs.get(&tab).and_then(|t| t.binding).filter(|b| b.target == target) else {
            return;
        };
        let events = self.sup.fail_host(binding.host, reason, Some(binding.target));
        for event in events {
            self.supervisor_event(event);
        }
    }

    /// A fault of one target that the shell found outside the control channel and that
    /// does not condemn its host (the compositor: the shown tab's host left a size change
    /// unanswered for seconds while its heartbeat went on, §17a.1 item 1). That tab ends and
    /// shows the reason; the host and its other tabs go on. A previous host's target is
    /// ignored.
    pub fn target_fault(&mut self, target: u64, reason: &str) {
        let Some(&tab) = self.targets.get(&target) else { return };
        if self.tabs.get(&tab).and_then(|t| t.binding).is_some_and(|b| b.target == target) {
            self.tab_fault(tab, reason);
        }
    }

    /// A test command to `tab`'s host (test hosts only: the supervisor refuses it
    /// otherwise). Anything but [`Command::Test`] is ignored.
    pub fn test_command(&mut self, tab: TabId, command: Command) {
        let Some(binding) = self.tabs.get(&tab).and_then(|t| t.binding) else { return };
        if matches!(command, Command::Test(_)) {
            self.sup.send(binding.host, command);
        }
    }

    /// The supervisor's notifier (see [`Supervisor::waker`]).
    pub fn host_waker(&self) -> std::sync::Arc<native_engine::channel::Wake> {
        self.sup.waker()
    }

    /// Waits up to `timeout` for anything from a host.
    pub fn wait(&mut self, timeout: Duration) {
        self.sup.wait(timeout);
    }

    /// Once per display refresh.
    pub fn tick(&mut self) -> Vec<ShellEvent> {
        for (target, commit, collapsed) in self.commits.refresh() {
            self.apply_commit(target, commit, &collapsed);
        }
        for event in self.sup.poll() {
            self.supervisor_event(event);
        }
        for (target, _, event) in self.paced.flush() {
            if let Some(&tab) = self.targets.get(&target) {
                self.apply_latest(tab, event);
            }
        }
        let now = Instant::now();
        let ids: Vec<TabId> = self.tabs.keys().copied().collect();
        for id in ids {
            let t = self.tabs.get_mut(&id).expect("listed");
            // Remote layer with a compositor: not before it committed the cover and the ack
            // went out (`cover_committed`).
            let ack_pending = t.binding.is_some_and(|b| self.acks.contains_key(&b.target));
            // Remote layer: nothing to show until this binding published its layer.
            let no_layer = self.presentation.get(&t.slot) == Some(&Presentation::RemoteLayer) && t.layer.is_none();
            let blocked = t.panel.is_some() || t.binding.is_none() || ack_pending;
            let blocked = blocked || no_layer;
            if t.cover.update(now, blocked) {
                self.out.push(ShellEvent::Uncovered { tab: id });
            }
            self.send_cover(id);
            self.step_life(id, now);
        }
        self.stop_hosts_idle_too_long(now);
        std::mem::take(&mut self.out)
    }

    /// The presentation of `tab`'s slot.
    pub fn presentation(&self, tab: TabId) -> Option<Presentation> {
        self.tabs.get(&tab).and_then(|t| self.presentation.get(&t.slot)).copied()
    }

    fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    /// Remote-layer mode (§17a.1 item 2): where `target`'s content rectangle is on screen.
    /// Lossy; the compositor sends it when it changes. Nothing for a frame-mode target.
    pub fn place(&mut self, target: u64, x: f64, y: f64, display: u32) {
        let Some(t) = self.targets.get(&target).and_then(|tab| self.tabs.get(tab)) else { return };
        let Some(binding) = t.binding.filter(|b| b.target == target) else { return };
        if self.presentation.get(&t.slot) != Some(&Presentation::RemoteLayer) || !x.is_finite() || !y.is_finite() {
            return;
        }
        self.sup.send(binding.host, Command::Place { target, x, y, display });
    }

    /// Remote-layer mode: the host learns every change of the shell's cover (§17a item 7).
    fn send_cover(&mut self, tab: TabId) {
        let Some(t) = self.tabs.get_mut(&tab) else { return };
        let (Some(binding), Presentation::RemoteLayer) = (t.binding, self.presentation[&t.slot]) else { return };
        let on = t.cover.covered();
        if t.cover_sent != Some(on) {
            t.cover_sent = Some(on);
            self.sup.send(binding.host, Command::Cover { target: binding.target, on });
        }
    }

    fn supervisor_event(&mut self, event: SupervisorEvent) {
        match event {
            SupervisorEvent::Ready { host, slot, hello, tree, .. } => {
                self.restore_full.insert(slot.clone(), hello.restore_full);
                eprintln!("axio-shell: host {} ({}) ready; process tree: {tree}", host.0, slot.engine);
                self.out.push(ShellEvent::HostReady { slot, tree });
            }
            SupervisorEvent::Event { host, event, .. } => self.host_event(host, event),
            SupervisorEvent::Refused { host, target, kind, req, .. } => {
                let bound = Some(Binding { host, target });
                if let Some(tab) = self.tabs.values().find(|t| t.binding == bound).map(|t| t.id) {
                    self.out.push(ShellEvent::Refused { tab, kind, req });
                }
            }
            SupervisorEvent::Responding { host, responding, .. } => {
                for t in self.tabs.values_mut().filter(|t| t.binding.is_some_and(|b| b.host == host)) {
                    t.quiet = !responding;
                }
            }
            SupervisorEvent::Failed { host, slot, reason, kind, target } => {
                self.started.retain(|(h, _), _| *h != host);
                let bound: Vec<TabId> =
                    self.tabs.values().filter(|t| t.binding.is_some_and(|b| b.host == host)).map(|t| t.id).collect();
                let mut tabs = Vec::new();
                let mut named = None;
                for id in bound {
                    let t = &self.tabs[&id];
                    let binding = t.binding.expect("bound");
                    let caused = target == Some(binding.target);
                    if caused {
                        named = Some(id);
                    }
                    tabs.push((id, TabAtFailure { target: binding.target, visible: t.visible, caused }));
                    self.unbind(id, false);
                    self.tabs.get_mut(&id).expect("bound").panel = Some(Panel::HostFailed(reason.clone()));
                }
                self.failures.insert(slot.clone(), SlotFailure { tabs });
                self.out.push(ShellEvent::HostFailed { slot, reason, kind, tab: named });
            }
            SupervisorEvent::Reaped { host, slot, decision, left, .. } => {
                self.started.retain(|(h, _), _| *h != host);
                self.host_ended(host, &slot, left);
                self.reaped(slot.clone(), decision);
                self.start_waiting(&slot);
            }
            SupervisorEvent::ReapTimeout { slot, .. } => {
                self.failures.remove(&slot);
                let ids: Vec<TabId> = self
                    .waiting
                    .keys()
                    .copied()
                    .filter(|id| self.tabs.get(id).is_some_and(|t| t.slot == slot))
                    .collect();
                for id in ids {
                    self.waiting.remove(&id);
                    let t = self.tabs.get_mut(&id).expect("listed");
                    t.loading = false;
                    t.panel = Some(Panel::HostFailed(Refusal::ReapTimeout.reason()));
                }
            }
            SupervisorEvent::Stopped { host, slot, left } => {
                self.started.retain(|(h, _), _| *h != host);
                self.host_ended(host, &slot, left);
                self.start_waiting(&slot);
            }
        }
    }

    /// A host was reaped: what was left of its tree goes to the log (when anything was) and
    /// to the front end.
    fn host_ended(&mut self, host: HostId, slot: &SlotKey, left: Option<String>) {
        if let Some(left) = &left {
            eprintln!(
                "axio-shell: host {} ({}) ended, its process tree was not ended whole: {left}",
                host.0, slot.engine
            );
        }
        self.out.push(ShellEvent::HostEnded { slot: slot.clone(), left });
    }

    fn reaped(&mut self, slot: SlotKey, decision: Decision) {
        let Some(failure) = self.failures.remove(&slot) else { return };
        // A tab with a load of its own waiting is started by that load, not restored.
        let tabs: Vec<(TabId, TabAtFailure)> = failure
            .tabs
            .into_iter()
            .filter(|(id, _)| self.tabs.get(id).is_some_and(|t| t.binding.is_none()) && !self.waiting.contains_key(id))
            .collect();
        if decision == Decision::WaitForUser {
            if self.sup.slot(&slot).is_some_and(|s| s.strikes >= self.config.supervisor.restart.max_strikes) {
                for (id, _) in &tabs {
                    self.tabs.get_mut(id).expect("kept").panel = Some(Panel::RestartLimit);
                }
            }
            return;
        }
        let restore_full = self.restore_full.get(&slot).copied().unwrap_or(false);
        let at_failure: Vec<TabAtFailure> = tabs.iter().map(|(_, t)| *t).collect();
        let by_target: BTreeMap<u64, TabId> = tabs.iter().map(|(id, t)| (t.target, *id)).collect();
        let mut loads = Vec::new();
        for (target, plan) in restore_plan(&at_failure, restore_full, None) {
            let id = by_target[&target];
            match plan {
                TabPlan::Load(cause) => loads.push((id, cause)),
                TabPlan::WhenShown => self.tabs.get_mut(&id).expect("kept").panel = Some(Panel::Unloaded),
                TabPlan::Panel => {}
            }
        }
        // If no tab loads now, no host starts.
        if loads.is_empty() {
            return;
        }
        let host = match self.ensure_host(&slot, Start::Automatic) {
            Ok(host) => host,
            Err(_) => return,
        };
        let mut loading = Vec::new();
        for (id, cause) in loads {
            let url = self.tabs[&id].resume_url().unwrap_or("about:blank").to_owned();
            let cause = match cause {
                Cause::Restore => NavCause::Restore,
                Cause::User => NavCause::User,
                Cause::Agent => NavCause::Agent,
            };
            self.bind(id, host, &url, cause);
            loading.push(id);
        }
        self.out.push(ShellEvent::Restored { slot, loading });
    }

    fn host_event(&mut self, host: HostId, event: Event) {
        if let Event::Completed { id, ok, error } = event {
            // The host refused a navigation it was sent (`completed` with `ok: false`): it
            // never starts, so it is not left pending forever (M1 WebKit review).
            let Some((target, nav)) = self.started.remove(&(host, id)) else { return };
            if ok {
                return;
            }
            let Some(&tab) = self.targets.get(&target) else { return };
            let t = self.tabs.get_mut(&tab).expect("bound");
            if t.binding != Some(Binding { host, target }) {
                return;
            }
            let result = if t.slot.engine == "gecko" && error.as_deref() == Some("no_parent_channel") {
                t.nav.apply_missing_channel(nav)
            } else {
                t.nav.apply_refused(nav)
            };
            if result == Apply::Applied {
                t.loading = false;
            }
            return;
        }
        let Some(target) = event.target() else { return };
        let Some(&tab) = self.targets.get(&target) else { return };
        if self.tabs[&tab].binding.map(|b| b.host) != Some(host) {
            return;
        }
        let committed = self.tabs[&tab].nav.host_generation();
        match event {
            Event::Commit { gen, nav, url, secure_content, error, .. } => {
                let commit = CommitEvent { host, gen, nav, url, secure_content, error };
                if let Some(commit) = self.commits.offer(target, commit) {
                    self.apply_commit(target, commit, &[]);
                }
            }
            Event::Layer { context_id, width, height, scale, .. } => {
                // §17a: a target gets one id, once. A second one is a protocol violation of
                // the host (`duplicate_layer`), never a swap of the tree under the cover.
                if self.tabs[&tab].layer.is_some() {
                    for event in self.sup.fail_host(host, "duplicate_layer", Some(target)) {
                        self.supervisor_event(event);
                    }
                    return;
                }
                self.tabs.get_mut(&tab).expect("bound").layer = Some(Layer { context_id, width, height, scale });
            }
            Event::LayerConfig { config_seq, width, height, scale, .. } => {
                if self.presentation[&self.tabs[&tab].slot] != Presentation::RemoteLayer {
                    for event in self.sup.fail_host(host, "layer_config_in_frames", Some(target)) {
                        self.supervisor_event(event);
                    }
                    return;
                }
                let verdict = match self.hook.as_mut() {
                    Some(hook) => hook.layer_config(target, config_seq),
                    None => Ok(true),
                };
                match verdict {
                    Ok(true) => {
                        let at = Instant::now();
                        self.tabs.get_mut(&tab).expect("bound").layer_size =
                            Some(LayerSize { config_seq, width, height, scale, at });
                    }
                    Ok(false) => {}
                    Err(reason) => {
                        for event in self.sup.fail_host(host, reason, Some(target)) {
                            self.supervisor_event(event);
                        }
                    }
                }
            }
            Event::FirstPaint { gen, .. } => {
                let t = self.tabs.get_mut(&tab).expect("bound");
                let before = t.cover.painted();
                t.cover.first_paint(gen, committed, Instant::now());
                if !before && t.cover.painted() && t.cover.generation() == gen {
                    if let Some(hook) = self.hook.as_mut() {
                        hook.painted(target, gen);
                    }
                }
            }
            Event::PageMenu { gen, link, selection, editable, .. } => {
                let t = &self.tabs[&tab];
                if gen > 0 && gen == committed && t.visible && !t.cover.covered() {
                    self.out.push(ShellEvent::PageMenu { tab, target, generation: gen, link, selection, editable });
                }
            }
            Event::Load { gen, .. } => {
                if gen == committed {
                    self.tabs.get_mut(&tab).expect("bound").loading = false;
                }
            }
            Event::ContentCrash { gen, .. } => {
                if gen == committed {
                    self.crash(tab);
                } else if gen > committed {
                    self.tabs.get_mut(&tab).expect("bound").crash_held = Some(gen);
                }
            }
            Event::ContentHang { gen, responsive, .. } => {
                if gen == committed {
                    self.tabs.get_mut(&tab).expect("bound").hung = !responsive;
                }
            }
            Event::Request { gen, req, kind, detail, .. } => {
                let binding = self.tabs[&tab].binding.expect("bound");
                // Generation 0 is no document: nothing to ask under.
                let answers = if gen == 0 {
                    vec![Answer::Refuse { target, kind, value: (req, detail) }]
                } else {
                    self.requests.offer(target, kind, gen, (req, detail))
                };
                self.answers(tab, binding, answers, true);
            }
            Event::TabFault { reason, .. } => self.tab_fault(tab, &reason),
            Event::Console { gen, level, message, .. } => {
                if gen >= committed {
                    let limit = self.config.console_lines;
                    let t = self.tabs.get_mut(&tab).expect("bound");
                    if t.console.len() == limit {
                        t.console.pop_front();
                    }
                    t.console.push_back((level, message));
                }
            }
            Event::NavFail { nav, certificate, .. } if nav != 0 || certificate => {
                self.apply_latest(tab, event);
            }
            event => {
                let Class::LatestState(kind) = event.class() else { return };
                let gen = match &event {
                    Event::ZoomState { gen, .. }
                    | Event::HistoryState { gen, .. }
                    | Event::Favicon { gen, .. }
                    | Event::Title { gen, .. }
                    | Event::Url { gen, .. }
                    | Event::Security { gen, .. }
                    | Event::Loading { gen, .. }
                    | Event::TextInput { gen, .. }
                    | Event::NavStart { gen, .. }
                    | Event::NavFail { gen, .. }
                    | Event::Notice { gen, .. }
                    | Event::Lifecycle { gen, .. } => *gen,
                    _ => return,
                };
                // Secure entry fails closed: a password field's value applies at once and
                // nothing older can follow it.
                if let Event::TextInput { mode: TextMode::Password, .. } = event {
                    if gen == committed {
                        self.paced.supersede(target, kind);
                        self.apply_latest(tab, event);
                        return;
                    }
                }
                let now = self.now_ns();
                if let Offer::Deliver(event) = self.paced.offer(target, kind, gen, committed, event, now) {
                    self.apply_latest(tab, event);
                }
            }
        }
    }

    /// `collapsed`: `(gen, nav)` of the commits this one replaced while waiting.
    fn apply_commit(&mut self, target: u64, commit: CommitEvent, collapsed: &[(u64, u64)]) {
        let Some(&tab) = self.targets.get(&target) else { return };
        let t = self.tabs.get_mut(&tab).expect("bound");
        if t.binding.map(|b| b.host) != Some(commit.host) {
            return;
        }
        let applied = match t.nav.apply_collapsed(collapsed, commit.gen) {
            Apply::Applied => match commit.error {
                None => t.nav.apply_commit(commit.gen, commit.nav, &commit.url, commit.secure_content),
                Some(code) => t.nav.apply_error_commit(commit.gen, commit.nav, &commit.url, code),
            },
            fault => fault,
        };
        match applied {
            Apply::HostFault(reason) => {
                for event in self.sup.fail_host(commit.host, reason, Some(target)) {
                    self.supervisor_event(event);
                }
            }
            Apply::TabFault(reason) => self.tab_fault(tab, reason),
            Apply::Dropped => {}
            Apply::Applied => {
                let gen = commit.gen;
                t.cover.commit(gen, Instant::now());
                t.title.clear();
                t.favicon = None;
                t.history_bounds = None;
                t.zoom_percent = None;
                t.loading = true;
                t.progress = 0.0;
                t.text_mode = TextMode::None;
                t.secure_entry = false;
                t.hung = false;
                t.notices.clear();
                t.panel = None;
                let crashed = t.crash_held.take_if(|g| *g <= gen) == Some(gen);
                let generation = t.nav.generation();
                let painted = t.cover.painted();
                let origin = t.nav.origin().to_owned();
                self.out.push(ShellEvent::Committed { tab, generation });
                if let Some(hook) = self.hook.as_mut() {
                    hook.committed(target, gen, &origin);
                    if painted {
                        hook.painted(target, gen);
                    }
                }
                // Remote-layer mode: the cover is up before the host may show the new
                // document. With a compositor, "up" is its word (`cover_committed`).
                self.send_cover(tab);
                if self.presentation[&self.tabs[&tab].slot] == Presentation::RemoteLayer {
                    if self.hook.is_some() {
                        self.acks.insert(target, gen);
                    } else {
                        self.sup.send(commit.host, Command::CommitAck { target, gen });
                    }
                }
                for (_, event) in self.paced.commit(target, gen) {
                    self.apply_latest(tab, event);
                }
                let answers = self.requests.commit(target, gen);
                let binding = Binding { host: commit.host, target };
                self.answers(tab, binding, answers, true);
                if crashed {
                    self.crash(tab);
                }
            }
        }
    }

    fn apply_latest(&mut self, tab: TabId, event: Event) {
        let Some(t) = self.tabs.get_mut(&tab) else { return };
        let result = match event {
            Event::ZoomState { percent, .. } => {
                t.zoom_percent = Some(percent);
                Apply::Applied
            }
            Event::HistoryState { back, forward, .. } => {
                t.history_bounds = Some((back, forward));
                Apply::Applied
            }
            Event::Favicon { bgra, .. } => {
                t.favicon_revision = t.favicon_revision.wrapping_add(1);
                t.favicon = Some(bgra);
                Apply::Applied
            }
            Event::Title { title, .. } => {
                t.title = title;
                Apply::Applied
            }
            Event::Url { gen, url, .. } => t.nav.apply_same_document(gen, &url),
            Event::Security { gen, secure_content, .. } => t.nav.apply_security(gen, secure_content),
            Event::Loading { loading, progress, .. } => {
                t.loading = loading;
                t.progress = progress;
                Apply::Applied
            }
            Event::TextInput { mode, .. } => {
                t.text_mode = mode;
                t.secure_entry = mode == TextMode::Password;
                Apply::Applied
            }
            Event::NavStart { gen, nav, url, .. } => t.nav.apply_nav_start(gen, nav, &url),
            Event::NavFail { gen, nav, url, certificate, cancelled, .. } => {
                t.nav.apply_failure(gen, nav, &url, certificate, cancelled)
            }
            Event::Notice { kind, count, .. } => {
                t.notices.insert(kind, count);
                Apply::Applied
            }
            // The lifecycle of an older document says nothing about this one.
            Event::Lifecycle { gen, state, awake, freezable, refused, .. } if gen >= t.nav.host_generation() => {
                t.life.report(state, awake, freezable, refused, Instant::now());
                Apply::Applied
            }
            _ => Apply::Dropped,
        };
        match result {
            Apply::TabFault(reason) => self.tab_fault(tab, reason),
            Apply::HostFault(reason) => {
                if let Some(binding) = self.tabs[&tab].binding {
                    for event in self.sup.fail_host(binding.host, reason, Some(binding.target)) {
                        self.supervisor_event(event);
                    }
                }
            }
            Apply::Applied | Apply::Dropped => {}
        }
    }

    fn answers(
        &mut self,
        tab: TabId,
        binding: Binding,
        answers: Vec<Answer<RequestKind, (u64, RequestDetail)>>,
        host_alive: bool,
    ) {
        for answer in answers {
            match answer {
                Answer::Show { target, kind, generation, value: (req, detail) } => {
                    // Asked under the origin the shell knows (I5); an about:blank document
                    // whose creator it did not record has none: refused without UI. So is a
                    // request the host could not send whole (`Unshowable`).
                    let origin = self.tabs[&tab].nav.request_origin().map(str::to_owned);
                    match origin.filter(|_| !matches!(detail, RequestDetail::Unshowable { .. })) {
                        Some(origin) => {
                            let shown = Shown { req, generation, origin: origin.clone(), detail: detail.clone() };
                            self.shown.insert((target, kind), shown);
                            self.out.push(ShellEvent::Prompt { tab, kind, req, generation, origin, detail });
                        }
                        None => {
                            self.requests.answered(target, kind);
                            if host_alive {
                                self.sup.send(binding.host, Command::Answer { target, req, allow: false });
                            }
                            self.out.push(ShellEvent::Refused { tab, kind, req });
                        }
                    }
                }
                Answer::Refuse { target, kind, value: (req, _) } => {
                    if host_alive {
                        self.sup.send(binding.host, Command::Answer { target, req, allow: false });
                    }
                    self.out.push(ShellEvent::Refused { tab, kind, req });
                }
                Answer::Close { target, kind } => {
                    if let Some(Shown { req, .. }) = self.shown.remove(&(target, kind)) {
                        if host_alive {
                            self.sup.send(binding.host, Command::Answer { target, req, allow: false });
                        }
                    }
                    self.out.push(ShellEvent::PromptClosed { tab, kind });
                }
            }
        }
    }

    /// A page-reachable fault: this tab ends, its host goes on.
    fn tab_fault(&mut self, tab: TabId, reason: &str) {
        self.unbind(tab, true);
        if let Some(t) = self.tabs.get_mut(&tab) {
            t.panel = Some(Panel::TabFault(reason.to_owned()));
        }
        self.out.push(ShellEvent::TabFault { tab, reason: reason.to_owned() });
    }

    fn crash(&mut self, tab: TabId) {
        let Some(t) = self.tabs.get_mut(&tab) else { return };
        t.panel = Some(Panel::Crashed);
        t.secure_entry = false;
        t.cover.recover();
        self.out.push(ShellEvent::Crashed { tab });
    }
}
