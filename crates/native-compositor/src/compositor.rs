//! The compositor: one window, one selected tab, its content and its cover.
//!
//! Once per display refresh [`Compositor::frame`] runs the shell's tick, applies what every
//! host's receiver decided, builds the [`Scene`] of the selected tab, commits it to the
//! backend as one transaction, and turns the backend's presentation callbacks into the
//! receiver's `displayed`/`retired` and the shell's `content_frame`.
//!
//! **What may be on screen** (I3, contract §7.2, §16) is decided here, from state the shell
//! and the receiver own, never from a frame:
//! - the address line is the shell's navigation record of the selected tab;
//! - a content frame is in the scene only if its generation is the tab's committed host
//!   generation **and** it came from the tab's current binding (target ids are never
//!   reused, so a previous host's frame names another target);
//! - the cover is up unless the shell's cover, the receiver's cover, and the compositor's
//!   own record all say the committed document has shown itself: the shell's cover lifts on
//!   `first_paint` plus a frame of that generation the backend **reported presented**
//!   ([`Shell::content_frame`] is called only from the presentation callback), and the
//!   compositor additionally keeps it up until a content frame of the committed generation
//!   of this binding was presented;
//! - only the selected tab is in the scene: frames of hidden tabs are accepted (and
//!   retired) but never presented.
//!
//! **Remote layer** (§17a): the scene places the host's context id under the cover; after a
//! commit the transaction carrying the cover and the new address is committed (and
//! flushed) before [`Shell::cover_committed`] lets the shell send `commit_ack`.
//!
//! **Recovery** ([`Compositor::recover`]): the backend drops every layer and the next
//! transaction rebuilds the scene from the shell's and the receiver's state, so a recovery
//! shows exactly the cover state from before it and never lifts one.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use native_engine::channel::Wake;
use native_engine::schema::Presentation;
use native_engine::{HostId, SurfaceEnd};
use native_shell::{CompositorHook, Panel, Shell, ShellEvent, Tab, TabId};
use native_surface::state::{Action, Generation, Ledger, Limits, NO_DOCUMENT};
use native_surface::wire::{
    ColorSpace, Msg, Rect as WireRect, Role, TargetConfig, TextMode, CAP_IME, CAP_POPUP_SURFACES, CONFIG_FOCUSED,
    CONFIG_VISIBLE,
};

use crate::backend::Backend;
use crate::channel::{ns_since, Channel};
use crate::scene::{Chrome, Cover, CoverKind, FrameRef, Geometry, Image, Scene};
use crate::timing::Timing;

#[derive(Clone, Debug)]
pub struct Config {
    pub geometry: Geometry,
    pub limits: Limits,
    /// Capabilities the compositor supports (agreed per channel with the host's offer).
    pub capabilities: u64,
    pub frame_rate: u16,
    /// Process-wide budget (§6.2): bytes and descriptors for every channel together.
    pub process_bytes: u64,
    /// Remote-layer mode: how long after a `layer_config` the host layer is shown at a
    /// larger size (one refresh: the host's word is not a displayed frame, §17a item 3).
    pub remote_layer_hold: Duration,
    /// Remote-layer mode: how long the shown target's host may leave a TARGET_CONFIG
    /// unanswered before the shell sends it again (§17a.1 item 1). The host's own bound is
    /// 250 ms; this is four times that, for a loaded machine. A late answer costs nothing:
    /// the tab keeps the last size its host confirmed, cropped, meanwhile.
    pub layer_config_timeout: Duration,
    /// Remote-layer mode: how long the shown target's host may answer nothing at all for it
    /// (no `layer_config` applied, resends included) while a config is unanswered, before
    /// that tab alone is ended (`TabFault("layer_config_timeout")`). The host and its
    /// other tabs go on (§7.4). Longer than the heartbeat bound (6 s), so a host stuck as a
    /// whole fails on its heartbeat first; this one names a live host that leaves the size
    /// unanswered.
    pub layer_config_fault: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            geometry: Geometry { width: 800, height: 600, scale_120: 120 },
            limits: Limits::default(),
            capabilities: CAP_POPUP_SURFACES | CAP_IME,
            frame_rate: 60,
            process_bytes: native_surface::state::DEFAULT_PROCESS_BYTES,
            remote_layer_hold: Duration::from_millis(16),
            layer_config_timeout: Duration::from_secs(1),
            layer_config_fault: Duration::from_secs(8),
        }
    }
}

/// How many presented content frames [`Stats::presented`] keeps.
pub const PRESENTED_LOG: usize = 1024;

/// Counters for reports and tests.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub transactions: u64,
    pub presents: u64,
    /// Frames the receiver presented for a tab that was not selected: accepted, retired,
    /// never in a scene.
    pub hidden_presents: u64,
    /// Frames left out of a scene because their generation is not the committed one or
    /// their target is not the tab's binding (must happen only transiently).
    pub withheld: u64,
    pub uncovers: u64,
    pub retired: u64,
    pub releases: u64,
    pub channel_failures: Vec<(u64, String)>,
    /// The last content frames the backend reported presented: (transaction, target,
    /// generation, at_ns), at most [`PRESENTED_LOG`].
    pub presented: VecDeque<(u64, u64, Generation, u64)>,
    /// The last RELEASEs: (target, frame_id, the last transaction the backend had reported
    /// presented when it went out), at most [`PRESENTED_LOG`].
    pub released: VecDeque<(u64, u64, u64)>,
    pub tab_faults: Vec<(u64, String)>,
}

/// A frame the receiver presented, as the compositor tracks it until it is retired.
#[derive(Clone, Debug)]
struct Shown {
    host: HostId,
    target: u64,
    role: Role,
    frame_id: u64,
    buffer_id: u32,
    generation: Generation,
    content: (u32, u32),
    popup: (i32, i32),
    received_ns: Option<u64>,
    /// The first transaction that put it in a scene.
    shown_in: Option<u64>,
    /// The transaction that took it out of the scene (it may come back while it is still
    /// the target's latest frame).
    left_at: Option<u64>,
}

#[derive(Default)]
struct View {
    content: Option<Shown>,
    popup: Option<Shown>,
    /// The receiver's committed generation (from `Navigate`).
    committed: Option<Generation>,
    /// The generation of the last content frame of this binding the backend presented.
    presented_gen: Option<Generation>,
    secure_input: bool,
    /// The focused field (TEXT_INPUT), for the input method's window.
    text: Option<(TextMode, WireRect, bool)>,
    /// Remote-layer mode: the size the host layer was last shown at (logical px).
    remote_shown: Option<(u32, u32)>,
    /// Remote-layer mode: the generation input was opened for (`Receiver::remote_shown`).
    remote_input: Option<u64>,
}

struct TxnRecord {
    txn: u64,
    first_shown: Vec<Shown>,
}

/// State the shell's hook and the compositor share (the hook runs inside the shell's calls).
pub struct Registry {
    ledger: Arc<Ledger>,
    config: Config,
    epoch: Instant,
    wake: Arc<Wake>,
    channels: BTreeMap<HostId, Channel>,
    targets: BTreeMap<u64, HostId>,
    /// Binding IDs whose final receiver actions must run before we can
    /// forget the compositor's per-target view and input state.
    unbound: Vec<u64>,
    origins: HashMap<String, u64>,
    configs: BTreeMap<u64, TargetConfig>,
    /// Channel opens the ledger refused, for the compositor to report to the shell.
    refused: Vec<(HostId, &'static str)>,
    /// Shell-side calls the receiver refused (a shell bug or a failed channel).
    pub errors: Vec<String>,
    /// The backend's remote-layer self-test, run once when the compositor starts.
    remote: Result<(), String>,
    /// Remote-layer mode: the newest `layer_config` applied per target (its config_seq).
    layer_applied: BTreeMap<u64, u32>,
    /// The page has keyboard focus in the window (the UI's word): TARGET_CONFIG's `focused`
    /// is set only for the visible target while this holds (contract §11, §17a.1 item 3).
    page_focused: bool,
    // target, pane geometry, focused side for the current transaction
    panes: [Option<(u64, Geometry, bool)>; 2],
}

impl Registry {
    fn now(&self) -> u64 {
        ns_since(self.epoch)
    }

    fn origin_id(&mut self, origin: &str) -> u64 {
        let next = self.origins.len() as u64 + 1;
        *self.origins.entry(origin.to_owned()).or_insert(next)
    }

    fn config_for(&self, target: u64, seq: u32, visible: bool) -> TargetConfig {
        let content = self.config.geometry.content();
        let pane = self.panes.iter().flatten().find(|p| p.0 == target);
        let flags = match (visible, self.page_focused && pane.is_none_or(|p| p.2)) {
            (true, true) => CONFIG_VISIBLE | CONFIG_FOCUSED,
            (true, false) => CONFIG_VISIBLE,
            _ => 0,
        };
        TargetConfig {
            target,
            config_seq: seq,
            logical_width: pane.map_or(content.width, |p| p.1.content().width).max(1),
            logical_height: pane.map_or(content.height, |p| p.1.content().height).max(1),
            scale_120: self.config.geometry.scale_120,
            color: ColorSpace::Srgb,
            flags,
            frame_rate: self.config.frame_rate,
        }
    }

    /// Sends a new TARGET_CONFIG for `target` if size or visibility changed, or with
    /// `again` in any case (a resend of an unanswered one, under a new config_seq).
    fn configure(&mut self, target: u64, visible: bool, again: bool) {
        let Some(&host) = self.targets.get(&target) else { return };
        let previous = self.configs.get(&target).cloned();
        let seq = previous.as_ref().map_or(1, |c| c.config_seq + 1);
        let config = self.config_for(target, seq, visible);
        if let Some(previous) = previous.as_ref().filter(|_| !again) {
            let same = TargetConfig { config_seq: previous.config_seq, ..config.clone() };
            if same == *previous {
                return;
            }
        }
        let now = self.now();
        let Some(channel) = self.channels.get(&host) else { return };
        let mut s = channel.shared.lock().unwrap();
        match s.rx.note_config(&config) {
            Ok(actions) => {
                s.send(Msg::TargetConfig(config.clone()));
                s.push(actions, now);
                drop(s);
                self.configs.insert(target, config);
            }
            Err(failure) => self.errors.push(format!("note_config {target}: {}", failure.0)),
        }
    }
}

/// The shell's [`CompositorHook`]: binds, commits and paints reach the receiver in the
/// shell's own call.
pub struct Hook(pub Arc<Mutex<Registry>>);

impl CompositorHook for Hook {
    fn host_started(&mut self, end: SurfaceEnd) {
        let mut r = self.0.lock().unwrap();
        let host = end.host;
        match Channel::open(end, &r.ledger.clone(), r.config.limits, r.config.capabilities, r.epoch, r.wake.clone()) {
            Ok(channel) => {
                r.channels.insert(host, channel);
            }
            Err(reason) => r.refused.push((host, reason)),
        }
    }

    fn target_bound(&mut self, host: HostId, target: u64, identity: u32) {
        let mut r = self.0.lock().unwrap();
        // No channel: a remote-layer host (it has none), or one whose channel the ledger
        // refused (reported to the shell from `refused`).
        let Some(channel) = r.channels.get(&host) else { return };
        let result = channel.shared.lock().unwrap().rx.bind_target(target, identity, NO_DOCUMENT, 0);
        match result {
            Ok(()) => {
                r.targets.insert(target, host);
                // The first config goes out with the bind (frames before it are fatal);
                // visibility follows at the next refresh.
                r.configure(target, false, false);
            }
            Err(failure) => r.errors.push(format!("bind {target}: {}", failure.0)),
        }
    }

    fn target_unbound(&mut self, host: HostId, target: u64) {
        let mut r = self.0.lock().unwrap();
        r.targets.remove(&target);
        r.unbound.push(target);
        r.configs.remove(&target);
        r.layer_applied.remove(&target);
        let now = r.now();
        if let Some(channel) = r.channels.get(&host) {
            let mut s = channel.shared.lock().unwrap();
            let mut out = Vec::new();
            s.rx.close_target(target, &mut out);
            s.push(out, now);
        }
    }

    fn committed(&mut self, target: u64, gen: u64, origin: &str) {
        let mut r = self.0.lock().unwrap();
        let origin = r.origin_id(origin);
        let now = r.now();
        let Some(channel) = r.targets.get(&target).and_then(|h| r.channels.get(h)) else { return };
        let mut s = channel.shared.lock().unwrap();
        let mut out = Vec::new();
        let result = s.rx.commit(target, (gen, gen), origin, &mut out);
        s.push(out, now);
        drop(s);
        if let Err(failure) = result {
            r.errors.push(format!("commit {target}/{gen}: {}", failure.0));
        }
    }

    fn remote_layer(&self) -> Result<(), String> {
        self.0.lock().unwrap().remote.clone()
    }

    fn layer_config(&mut self, target: u64, config_seq: u32) -> Result<bool, &'static str> {
        let mut r = self.0.lock().unwrap();
        // Only a config this compositor sent can be answered (§17a.1 item 1).
        let Some(sent) = r.configs.get(&target).map(|c| c.config_seq) else { return Err("unknown_config") };
        if config_seq > sent {
            return Err("unknown_config");
        }
        if r.layer_applied.get(&target).is_some_and(|applied| config_seq <= *applied) {
            return Ok(false);
        }
        r.layer_applied.insert(target, config_seq);
        Ok(true)
    }

    fn painted(&mut self, target: u64, gen: u64) {
        let mut r = self.0.lock().unwrap();
        let now = r.now();
        let Some(channel) = r.targets.get(&target).and_then(|h| r.channels.get(h)) else { return };
        let mut s = channel.shared.lock().unwrap();
        let mut out = Vec::new();
        let result = s.rx.first_paint(target, (gen, gen), &mut out);
        s.push(out, now);
        drop(s);
        if let Err(failure) = result {
            r.errors.push(format!("first_paint {target}/{gen}: {}", failure.0));
        }
    }
}

pub struct Compositor {
    backend: Box<dyn Backend>,
    registry: Arc<Mutex<Registry>>,
    wake: Arc<Wake>,
    epoch: Instant,
    views: BTreeMap<u64, View>,
    retiring: Vec<Shown>,
    pub(crate) selected: Option<TabId>,
    txn: u64,
    last_scene: Vec<(HostId, u64, u64)>,
    pending: VecDeque<TxnRecord>,
    presented_upto: u64,
    timing: Timing,
    stats: Stats,
    /// Targets whose host failed (the shell was told once).
    failed_hosts: BTreeSet<HostId>,
    /// Remote-layer API self-test result.
    remote: Result<(), String>,
    last_report: Option<FrameReport>,
    inputs: BTreeMap<u64, u64>,
    /// The refresh interval (BEGIN_FRAME `interval_ns`).
    interval_ns: u32,
    shown_targets: [Option<u64>; 2],
    split: Option<([TabId; 2], u32)>,
    stacked: bool,
    other_report: Option<FrameReport>,
    /// Where the content rectangle is on screen (the UI's word), and what was last sent.
    placement: Option<(f64, f64, u32)>,
    placed: [Option<(u64, (f64, f64, u32))>; 2],
    /// Input in progress on a route (keys, buttons, a composition), ended when it changes.
    pub(crate) held: Option<crate::input::Held>,
    /// The shell ended a composition (route change, the UI took the keyboard) and no new
    /// input came since: every input-method step is dropped (`composition_ended`).
    pub(crate) composition_ended: bool,
    /// A scroll gesture began on this tab while its page was not shown (it reached no
    /// page): the page the tab shows next may take its next event.
    pub(crate) scroll_orphan: Option<TabId>,
    pub(crate) ended_inputs: u64,
    /// The shown remote-layer target's unanswered TARGET_CONFIG (see [`SizeWait`]).
    awaiting: [Option<SizeWait>; 2],
    config_resends: u64,
}

/// The shown remote-layer target left its newest TARGET_CONFIG unanswered (§17a.1 item 1).
#[derive(Clone, Copy, Debug)]
struct SizeWait {
    target: u64,
    /// The host's silence began: the first refresh that saw the target unanswered on a
    /// connected channel, or the last answer the host gave for it (any `layer_config`
    /// applied for the target restarts it). A resend or a newer size does not.
    since: Instant,
    /// The last answer applied for the target when `since` was set.
    applied: Option<u32>,
    /// When the config is sent again if still unanswered.
    resend_at: Instant,
}

/// What one refresh did (for tests and reports).
#[derive(Clone, Debug, Default)]
pub struct FrameReport {
    pub txn: u64,
    pub selected: Option<TabId>,
    pub address: String,
    pub covered: bool,
    /// The selected tab's binding when the scene was built (input goes to it only).
    pub target: Option<u64>,
    /// (target, frame_id, generation) of the content frame in the scene.
    pub content: Option<(u64, u64, Generation)>,
    /// The buffer of that frame.
    pub content_buffer: Option<u32>,
    /// (target, frame_id, generation) of the popup frame in the scene.
    pub popup: Option<(u64, u64, Generation)>,
    pub remote: Option<u32>,
    /// Remote-layer mode: the size the host layer was shown at.
    pub remote_size: Option<(u32, u32)>,
}

impl Compositor {
    /// A compositor drawing with `backend`, installed as `shell`'s hook. Install it before
    /// the first tab opens (and set the supervisor's `surface_channels`).
    pub fn new(backend: Box<dyn Backend>, config: Config, shell: &mut Shell) -> Compositor {
        let epoch = crate::epoch();
        let wake = Arc::new(Wake::default());
        let ledger = Ledger::for_process(config.process_bytes, native_surface::state::DEFAULT_RESERVED_DESCRIPTORS);
        let remote = backend.remote_layer();
        let interval_ns = 1_000_000_000 / config.frame_rate.max(1) as u32;
        let registry = Arc::new(Mutex::new(Registry {
            ledger,
            config,
            epoch,
            wake: wake.clone(),
            channels: BTreeMap::new(),
            targets: BTreeMap::new(),
            unbound: Vec::new(),
            origins: HashMap::new(),
            configs: BTreeMap::new(),
            refused: Vec::new(),
            errors: Vec::new(),
            remote: remote.clone(),
            layer_applied: BTreeMap::new(),
            page_focused: true,
            panes: [None; 2],
        }));
        shell.set_compositor(Box::new(Hook(registry.clone())));
        Compositor {
            backend,
            registry,
            wake,
            epoch,
            views: BTreeMap::new(),
            retiring: Vec::new(),
            selected: None,
            txn: 0,
            last_scene: Vec::new(),
            pending: VecDeque::new(),
            presented_upto: 0,
            timing: Timing::default(),
            stats: Stats::default(),
            failed_hosts: BTreeSet::new(),
            remote,
            last_report: None,
            inputs: BTreeMap::new(),
            interval_ns,
            shown_targets: [None; 2],
            split: None,
            stacked: false,
            other_report: None,
            placement: None,
            placed: [None; 2],
            held: None,
            composition_ended: false,
            scroll_orphan: None,
            ended_inputs: 0,
            awaiting: [None; 2],
            config_resends: 0,
        }
    }

    pub fn now_ns(&self) -> u64 {
        ns_since(self.epoch)
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub fn timing(&self) -> &Timing {
        &self.timing
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    /// Whether the remote-layer API passed its self-test. The shell learns it through its
    /// hook and starts no remote-layer engine when it did not (`private_api_missing`, §17a).
    pub fn remote_layer(&self) -> Result<(), String> {
        self.remote.clone()
    }

    pub fn errors(&self) -> Vec<String> {
        self.registry.lock().unwrap().errors.clone()
    }

    pub fn readback(&mut self) -> Option<Image> {
        self.backend.readback()
    }

    pub fn last_report(&self) -> Option<&FrameReport> {
        self.last_report.as_ref()
    }

    /// Includes identical scenes acknowledged against the same display tick.
    /// A report alone only says the scene was submitted to the backend.
    #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions))))]
    pub fn has_presented(&self, txn: u64) -> bool {
        txn != 0 && self.presented_upto >= txn
    }

    /// Only for the single-host macOS turnover test. Sample the imported
    /// surfaces and the receiver's accounting under the same channel lock.
    /// A frame for a closed tab may still be retiring, so callers must wait
    /// for a settled sample, and fail if one never arrives.
    #[cfg(all(feature = "offline-gecko-reopen", target_os = "macos", debug_assertions))]
    pub fn offline_surface_usage(&self, host: HostId, live: &BTreeSet<u64>) -> Option<(usize, usize, u64)> {
        let r = self.registry.lock().unwrap();
        if r.channels.len() != 1
            || !r.unbound.is_empty()
            || r.targets.len() != live.len()
            || live.iter().any(|id| r.targets.get(id) != Some(&host))
            || !self.views.keys().eq(live.iter())
            || self.inputs.keys().any(|id| !live.contains(id))
            || self.retiring.iter().any(|f| !live.contains(&f.target))
            || self.pending.iter().flat_map(|txn| &txn.first_shown).any(|f| !live.contains(&f.target))
        {
            return None;
        }
        let s = r.channels.get(&host)?.shared.lock().unwrap();
        if !s.rx.connected()
            || s.rx.failure().is_some()
            || s.rx.buffer_count() != s.buffers.len()
            || s.frame_received.keys().any(|(id, _)| !live.contains(id))
        {
            return None;
        }
        let mut counts = BTreeMap::new();
        for &(id, _) in s.buffers.keys() {
            *counts.entry(id).or_insert(0usize) += 1;
        }
        if !counts.keys().eq(live.iter()) {
            return None;
        }
        Some((s.buffers.len(), *counts.values().max()?, s.rx.registered_bytes()))
    }

    pub fn geometry(&self) -> Geometry {
        self.registry.lock().unwrap().config.geometry
    }

    /// The tab shown in the window (the others are hidden: no frame of theirs is shown).
    pub fn select(&mut self, shell: &mut Shell, tab: TabId) {
        if let Some(previous) = self.selected.filter(|p| *p != tab) {
            let _ = shell.set_visible(previous, false);
        }
        let _ = shell.set_visible(tab, true);
        self.split = None;
        self.selected = Some(tab);
    }

    pub fn supports_split(&self) -> bool {
        self.backend.supports_split()
    }

    /// The Browser has applied the visibility delta already. Preserve the left/right
    /// order on focus changes, including while a target is being rebound.
    pub fn show_pair(&mut self, tabs: [TabId; 2], focus: TabId, percent: u32, stacked: bool) {
        self.stacked = stacked;
        assert!(self.supports_split() && tabs[0] != tabs[1] && tabs.contains(&focus));
        self.selected = Some(focus);
        self.split = Some((tabs, percent.clamp(25, 75)));
    }

    pub fn split(&self) -> Option<([TabId; 2], u32)> {
        self.split
    }

    pub fn other_report(&self) -> Option<&FrameReport> {
        self.other_report.as_ref()
    }

    fn panes(&self) -> [Option<TabId>; 2] {
        self.split.map_or([self.selected, None], |(tabs, _)| tabs.map(Some))
    }

    pub fn stacked(&self) -> bool {
        self.split.is_some() && self.stacked
    }

    /// The divider absorbs an odd point so that both 50% viewports have
    /// identical sizes even in an odd-sized window, without fractional pixels.
    pub fn divider(&self) -> (u32, u32) {
        let c = self.geometry().content();
        let length = if self.stacked { c.height } else { c.width };
        let gap = (6 + length % 2).min(length.saturating_sub(2));
        (gap, length.saturating_sub(gap).max(2))
    }

    pub fn pane_geometry(&self, index: usize) -> Geometry {
        let mut g = self.geometry();
        if let Some((_, percent)) = self.split {
            let (_, usable) = self.divider();
            let first = (usable * percent / 100).clamp(1, usable - 1);
            let extent = if index == 0 { first } else { usable - first };
            if self.stacked {
                g.height = g.height - g.content().height + extent;
            } else {
                g.width = extent;
            }
        }
        g
    }

    pub fn pane_origin(&self, index: usize) -> (u32, u32) {
        if index == 0 || self.split.is_none() {
            return (0, 0);
        }
        let first = self.pane_geometry(0).content();
        let (gap, _) = self.divider();
        if self.stacked {
            (0, first.height + gap)
        } else {
            (first.width + gap, 0)
        }
    }

    pub fn focused_pane(&self) -> ((u32, u32), Geometry) {
        let i = usize::from(self.split.is_some_and(|(tabs, _)| Some(tabs[1]) == self.selected));
        (self.pane_origin(i), self.pane_geometry(i))
    }

    pub fn selected(&self) -> Option<TabId> {
        self.selected
    }

    /// The window was resized: every target gets a new config.
    pub fn resize(&mut self, geometry: Geometry) {
        self.registry.lock().unwrap().config.geometry = geometry;
    }

    /// The page gained or lost keyboard focus in the window (the UI decides: the address
    /// bar, the sidebar and every other control of the shell take keys away from the page).
    /// The visible target's TARGET_CONFIG says `focused` only while this holds, and keys
    /// are refused while it does not (I5: the page never gets a key meant for the UI).
    pub fn set_page_focus(&mut self, focused: bool) {
        self.registry.lock().unwrap().page_focused = focused;
        // Keys held and a composition end on the page when the UI takes the keyboard.
        if !focused {
            self.end_held(true);
        }
    }

    pub fn page_focused(&self) -> bool {
        self.registry.lock().unwrap().page_focused
    }

    /// The application became active or inactive: secure keyboard entry follows it
    /// (contract §11; it is never left on for an inactive app).
    pub fn set_app_active(&mut self, active: bool) {
        let r = self.registry.lock().unwrap();
        let now = r.now();
        for channel in r.channels.values() {
            let mut s = channel.shared.lock().unwrap();
            let mut out = Vec::new();
            s.rx.set_app_active(active, &mut out);
            s.push(out, now);
        }
    }

    /// Whether secure keyboard entry belongs on for what the window shows now: the shown
    /// target's focused field is a password field, it is focused and the app is active
    /// (the receiver's rule, contract §11). The UI turns the platform's secure entry on and
    /// off from this after every refresh.
    pub fn secure_input_shown(&self) -> bool {
        let Some(report) = self.last_report.as_ref() else { return false };
        report.target.is_some_and(|t| self.secure_input(t)) && !report.covered && report.selected == self.selected
    }

    /// The shown target's focused field (mode, caret rectangle in content logical px, a
    /// composition active), for the input method.
    pub fn text_input_shown(&self) -> Option<(TextMode, WireRect, bool)> {
        let report = self.last_report.as_ref()?;
        self.views.get(&report.target?)?.text
    }

    /// A size answer of the selected remote-layer target is being shown: within two holds
    /// of the host's `layer_config` (a UI that sleeps keeps refreshing while this holds, so
    /// the larger size appears one hold after the answer). Waiting for an answer is not
    /// refreshing: the answer wakes the UI (control channel), and [`Compositor::deadline`]
    /// says when to look again if none comes.
    pub fn resizing(&self, shell: &Shell) -> bool {
        let hold = self.registry.lock().unwrap().config.remote_layer_hold;
        self.panes().into_iter().flatten().filter_map(|t| shell.tab(t)).any(|tab| {
            shell.presentation(tab.id) == Some(Presentation::RemoteLayer)
                && tab.layer.is_some()
                && tab.layer_size.is_some_and(|size| size.at.elapsed() < hold * 2)
        })
    }

    /// When the UI must refresh even if nothing wakes it: the shown target's size answer
    /// is due (§17a.1 item 1), or `None`.
    pub fn deadline(&self) -> Option<Instant> {
        let fault = self.registry.lock().unwrap().config.layer_config_fault;
        self.awaiting.iter().flatten().map(|w| w.resend_at.min(w.since + fault)).min()
    }

    /// TARGET_CONFIGs sent again because the shown target's host left one unanswered
    /// (tests, reports).
    pub fn config_resends(&self) -> u64 {
        self.config_resends
    }

    /// The shown remote-layer target's unanswered config: watched from the first refresh
    /// that sees it unanswered on a connected channel. The tab keeps the last size its host
    /// confirmed, cropped, while it waits. Every `layer_config_timeout` the config is sent
    /// again (a new config_seq; a slow host answers both: an answer newer than the last one
    /// applied is applied, any other dropped); after `layer_config_fault` in which the host
    /// answered nothing at all for the target that tab alone is ended (returned, for the
    /// caller to fault). The bound is on the host's silence, not on the newest size: any
    /// answer applied for the target restarts it. The host and its other tabs are not touched: a host stuck as a
    /// whole stops its heartbeat and fails on that (§7.4).
    fn watch_size_answer(&mut self, shell: &Shell, side: usize) -> Option<(u64, &'static str)> {
        let selected_target = self.shown_targets[side];
        let remote = self.panes()[side]
            .and_then(|t| shell.tab(t))
            .is_some_and(|t| shell.presentation(t.id) == Some(Presentation::RemoteLayer) && t.layer.is_some());
        let mut r = self.registry.lock().unwrap();
        let unanswered = selected_target.filter(|_| remote).filter(|target| {
            let Some(sent) = r.configs.get(target).map(|c| c.config_seq) else { return false };
            let connected = r
                .targets
                .get(target)
                .and_then(|h| r.channels.get(h))
                .is_some_and(|c| c.shared.lock().unwrap().rx.connected());
            connected && r.layer_applied.get(target) != Some(&sent)
        });
        let now = Instant::now();
        let (timeout, fault) = (r.config.layer_config_timeout, r.config.layer_config_fault);
        let applied = unanswered.and_then(|t| r.layer_applied.get(&t).copied());
        self.awaiting[side] = match (unanswered, self.awaiting[side]) {
            // The host answered something since: it is not silent, whatever size is newest
            // (a window edge dragged steadily changes the size every refresh).
            (Some(t), Some(w)) if w.target == t && w.applied == applied => Some(w),
            (Some(target), _) => Some(SizeWait { target, since: now, resend_at: now + timeout, applied }),
            (None, _) => None,
        };
        let wait = self.awaiting[side].as_mut()?;
        if now >= wait.since + fault {
            let target = wait.target;
            self.awaiting[side] = None;
            return Some((target, "layer_config_timeout"));
        }
        if now >= wait.resend_at {
            wait.resend_at = now + timeout;
            r.configure(wait.target, true, true);
            self.config_resends += 1;
        }
        None
    }

    /// Remote-layer mode (§17a.1 item 2): where the content rectangle's top-left is on
    /// screen (global logical coordinates of the window system, AppKit: y up from the
    /// primary display's bottom) and its display. Sent to the selected remote-layer
    /// target's host when it changes.
    pub fn place(&mut self, x: f64, y: f64, display: u32) {
        self.placement = Some((x, y, display));
    }

    /// A compositor recovery (the window or the render context was lost): every layer is
    /// dropped and rebuilt from state. Covers come back exactly as they were (§16).
    pub fn recover(&mut self) {
        self.backend.reset();
        let txn = self.txn;
        let scene: Vec<_> = std::mem::take(&mut self.last_scene);
        for (host, target, frame_id) in scene {
            self.mark_left(host, target, frame_id, txn);
        }
    }

    /// The notifier the surface channels ring when a host sends something (a UI sleeps on
    /// it on another thread instead of polling).
    pub fn waker(&self) -> Arc<Wake> {
        self.wake.clone()
    }

    /// Frames waiting for their dma-buf fences (Linux; always 0 elsewhere). A signalled fence
    /// rings no `Wake`: it is seen at the next `frame`, so a UI that sleeps must keep
    /// refreshing while this is not 0 (the receiver's fence deadline, §7.5).
    pub fn pending_fences(&self) -> usize {
        #[cfg(target_os = "linux")]
        {
            let r = self.registry.lock().unwrap();
            r.channels.values().map(|c| c.shared.lock().unwrap().fences.len()).sum()
        }
        #[cfg(not(target_os = "linux"))]
        {
            0
        }
    }

    /// Waits until a host sends something or `timeout` passes.
    pub fn wait(&self, timeout: Duration) {
        let seen = self.wake.count();
        self.wake.wait(seen, timeout);
    }

    fn mark_left(&mut self, host: HostId, target: u64, frame_id: u64, txn: u64) {
        let views = self.views.get_mut(&target).into_iter().flat_map(|v| [v.content.as_mut(), v.popup.as_mut()]);
        for shown in views.flatten().chain(self.retiring.iter_mut()) {
            if shown.host == host && shown.target == target && shown.frame_id == frame_id {
                shown.left_at = Some(txn);
            }
        }
    }

    /// One display refresh. Returns the shell's events of this refresh.
    pub fn frame(&mut self, shell: &mut Shell) -> Vec<ShellEvent> {
        let events = shell.tick();
        let now = self.now_ns();

        // Channels the ledger refused: their host cannot show anything.
        let refused = std::mem::take(&mut self.registry.lock().unwrap().refused);
        for (host, reason) in refused {
            shell.surface_failed(host, reason, None);
        }

        // Visibility and size: every bound target gets the config of this refresh.
        let panes = self.panes();
        self.shown_targets = panes.map(|id| id.and_then(|t| shell.tab(t)).and_then(|t| t.binding).map(|b| b.target));
        let configs =
            [0, 1].map(|i| self.shown_targets[i].map(|t| (t, self.pane_geometry(i), panes[i] == self.selected)));
        {
            let mut r = self.registry.lock().unwrap();
            r.panes = configs;
            let targets: Vec<u64> = r.targets.keys().copied().collect();
            for target in targets {
                r.configure(target, self.shown_targets.contains(&Some(target)), false);
            }
        }
        let size_faults = [0, 1].map(|i| self.watch_size_answer(shell, i));

        // Hosts the supervisor no longer holds (exited and reaped): their channels close
        // whether or not the host ever connected (§3.1).
        let alive: BTreeSet<HostId> = shell.supervisor().hosts().into_iter().collect();

        // Apply what every receiver decided, channel by channel, in order.
        let mut failures = Vec::new();
        let mut tab_faults = Vec::new();
        let unbound;
        {
            let registry = self.registry.clone();
            let mut r = registry.lock().unwrap();
            // A fault later in this refresh can unbind another target. Its
            // final actions will only be drained on the following refresh.
            unbound = std::mem::take(&mut r.unbound);
            let hosts: Vec<HostId> = r.channels.keys().copied().collect();
            for host in hosts {
                let channel = &r.channels[&host];
                let mut s = channel.shared.lock().unwrap();
                let mut out = Vec::new();
                let _ = s.rx.tick(now, &mut out);
                s.push(out, now);
                #[cfg(target_os = "linux")]
                {
                    let mut signalled = Vec::new();
                    for (target, frame_id, fd) in &s.fences {
                        if native_surface::fd::fence_signalled(fd).unwrap_or(false) {
                            signalled.push((*target, *frame_id));
                        }
                    }
                    for (target, frame_id) in signalled {
                        s.fences.retain(|(t, f, _)| !(*t == target && *f == frame_id));
                        let mut out = Vec::new();
                        s.rx.fence_signalled(target, frame_id, &mut out);
                        s.push(out, now);
                    }
                }
                let queue = std::mem::take(&mut s.queue);
                for txn in queue {
                    self.apply(host, &mut s, txn.actions, &mut tab_faults);
                }
                let exited = !alive.contains(&host);
                if exited && s.rx.failure().is_none() {
                    s.rx.transport_failed("host_exited");
                }
                if let Some(failure) = s.rx.failure() {
                    if !self.failed_hosts.contains(&host) {
                        self.failed_hosts.insert(host);
                        let mut out = Vec::new();
                        s.rx.teardown(&mut out);
                        s.forget_dropped(&out);
                        self.apply(host, &mut s, out, &mut tab_faults);
                        // The shell already knows a host it reaped.
                        if !exited {
                            failures.push((host, failure.0, s.rx.failed_target()));
                        }
                    }
                }
            }
        }
        for (host, reason, target) in failures {
            self.stats.channel_failures.push((host.0, reason.to_owned()));
            shell.surface_failed(host, reason, target);
        }
        for (target, reason) in tab_faults {
            self.stats.tab_faults.push((target, reason.to_owned()));
            shell.host_fault(target, reason);
        }
        for (target, reason) in size_faults.into_iter().flatten() {
            self.stats.tab_faults.push((target, reason.to_owned()));
            shell.target_fault(target, reason);
        }

        for (i, pane) in panes.into_iter().enumerate() {
            let at =
                self.placement.filter(|_| pane.and_then(|t| shell.presentation(t)) == Some(Presentation::RemoteLayer));
            let placement = self.shown_targets[i].zip(at).map(|(target, (x, y, d))| {
                let (dx, dy) = self.pane_origin(i);
                (target, (x + f64::from(dx), y - f64::from(dy), d))
            });
            if placement != self.placed[i] {
                self.placed[i] = placement;
                if let Some((target, (x, y, display))) = placement {
                    shell.place(target, x, y, display);
                }
            }
        }

        let report = self.compose(shell);

        // Presentation callbacks: displayed frames, the shell's content_frame, timing.
        for presented in self.backend.poll() {
            self.presented_upto = self.presented_upto.max(presented.txn);
            while self.pending.front().is_some_and(|p| p.txn <= presented.txn) {
                let record = self.pending.pop_front().unwrap();
                for shown in record.first_shown {
                    self.displayed(shell, &shown, presented.at_ns);
                }
            }
        }
        self.retire();
        {
            let r = self.registry.lock().unwrap();
            for channel in r.channels.values() {
                channel.shared.lock().unwrap().flush();
            }
        }
        self.drop_ended_channels(shell);
        self.last_report = Some(report);
        // Input that began on a route the window no longer shows ends there (§17a.1 item 3).
        if self.held.as_ref().is_some_and(|h| Some(h.route) != self.route(shell)) {
            self.end_held(false);
        }
        // IDs are never rebound. Remove only after ending held input, which
        // can still allocate a sequence number on the old route. Pending
        // presentations and retiring buffers keep their own Shown records.
        for target in unbound {
            self.inputs.remove(&target);
            if let Some(view) = self.views.remove(&target) {
                self.retiring.extend([view.content, view.popup].into_iter().flatten());
            }
        }
        events
    }

    fn drop_ended_channels(&mut self, shell: &Shell) {
        let mut r = self.registry.lock().unwrap();
        let ended: Vec<HostId> = r
            .channels
            .iter()
            .filter(|(host, channel)| {
                let s = channel.shared.lock().unwrap();
                s.ended
                    && s.buffers.is_empty()
                    && !r.targets.values().any(|h| h == *host)
                    && !shell.tabs().any(|t| t.binding.is_some_and(|b| b.host == **host))
            })
            .map(|(host, _)| *host)
            .collect();
        for host in ended {
            r.channels.remove(&host);
            self.failed_hosts.remove(&host);
        }
    }

    fn apply(
        &mut self,
        host: HostId,
        s: &mut crate::channel::Shared,
        actions: Vec<Action>,
        tab_faults: &mut Vec<(u64, &'static str)>,
    ) {
        let mut work: VecDeque<Action> = actions.into();
        while let Some(action) = work.pop_front() {
            match action {
                Action::Present {
                    target, role, frame_id, buffer_id, generation, content_size, popup_position, ..
                } => {
                    self.stats.presents += 1;
                    if !self.shown_targets.contains(&Some(target)) {
                        self.stats.hidden_presents += 1;
                    }
                    let shown = Shown {
                        host,
                        target,
                        role,
                        frame_id,
                        buffer_id,
                        generation,
                        content: content_size,
                        popup: popup_position,
                        received_ns: s.frame_received.remove(&(target, frame_id)),
                        shown_in: None,
                        left_at: None,
                    };
                    let view = self.views.entry(target).or_default();
                    let slot = if role == Role::Popup { &mut view.popup } else { &mut view.content };
                    if let Some(old) = slot.replace(shown) {
                        self.retiring.push(old);
                    }
                }
                Action::Remove { target, role, frame_id } => {
                    if let Some(view) = self.views.get_mut(&target) {
                        let slot = if role == Role::Popup { &mut view.popup } else { &mut view.content };
                        if let Some(old) = slot.take_if(|shown| shown.frame_id == frame_id) {
                            self.retiring.push(old);
                        }
                    }
                }
                Action::Release { target, frame_id, buffer_id } => {
                    self.stats.releases += 1;
                    if self.stats.released.len() == PRESENTED_LOG {
                        self.stats.released.pop_front();
                    }
                    self.stats.released.push_back((target, frame_id, self.presented_upto));
                    s.frame_received.remove(&(target, frame_id));
                    s.release(target, frame_id, buffer_id);
                }
                Action::RequestRepaint { target } => {
                    let interval = self.interval_ns;
                    if let Ok(Some(tick)) = s.rx.begin_frame(target, self.now_ns(), interval) {
                        s.send(Msg::BeginFrame(tick));
                    }
                }
                Action::Navigate { target, generation, .. } => {
                    let view = self.views.entry(target).or_default();
                    view.committed = Some(generation);
                    view.text = None;
                    view.remote_input = None;
                }
                Action::Uncover { .. } => {}
                Action::AwaitFence { target, frame_id, buffer_id, .. } => {
                    #[cfg(target_os = "linux")]
                    {
                        let fence =
                            s.buffers.get(&(target, buffer_id)).and_then(|b| b.buffer.pending_writes().ok().flatten());
                        match fence {
                            Some(fd) => s.fences.push((target, frame_id, fd)),
                            None => {
                                let mut out = Vec::new();
                                s.rx.fence_signalled(target, frame_id, &mut out);
                                s.forget_dropped(&out);
                                work.extend(out);
                            }
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = (target, frame_id, buffer_id);
                }
                // Removed from the map when the receiver decided it (`Shared::forget_dropped`,
                // from `push` or the callers that apply at once), in order with the receive
                // thread's registrations.
                Action::DropBuffer { .. } => {}
                Action::SecureInput { target, enabled } => {
                    self.views.entry(target).or_default().secure_input = enabled;
                }
                Action::TextInput { target, mode, caret, composing } => {
                    self.views.entry(target).or_default().text = Some((mode, caret, composing));
                }
                Action::EndTarget { target, reason } => tab_faults.push((target, reason)),
                Action::SendConnected { .. }
                | Action::SetCursor { .. }
                | Action::ResetCursor { .. }
                | Action::InputVerdict { .. } => {}
            }
            // Frames that never reached a scene retire at once (nothing read them).
            let now_ready: Vec<Shown> = {
                let (ready, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.retiring)
                    .into_iter()
                    .partition(|r| r.shown_in.is_none() && r.host == host);
                self.retiring = keep;
                ready
            };
            for old in now_ready {
                let mut out = Vec::new();
                s.rx.retired(old.target, old.frame_id, &mut out);
                s.forget_dropped(&out);
                self.stats.retired += 1;
                work.extend(out);
            }
        }
    }

    /// Whether the compositor may put `shown` of `tab` in the scene: the committed host
    /// generation of the tab, from the tab's current binding.
    fn admissible(tab: &Tab, shown: &Shown) -> bool {
        admits(tab.binding.map(|b| b.target), tab.nav.host_generation(), shown)
    }

    fn pane_scene(
        &mut self,
        shell: &Shell,
        side: usize,
        in_scene: &mut Vec<(HostId, u64, u64)>,
        acks: &mut Vec<u64>,
    ) -> (Scene, FrameReport) {
        let txn = self.txn;
        let selected = self.panes()[side];
        let mut scene = Scene::default();
        let mut report = FrameReport { txn, selected: selected, ..FrameReport::default() };
        let tab = selected.and_then(|id| shell.tab(id)).cloned();
        if let Some(tab) = &tab {
            let presentation = shell.presentation(tab.id).unwrap_or(Presentation::Frames);
            scene.chrome = Chrome {
                address: tab.nav.url().to_owned(),
                origin: tab.nav.origin().to_owned(),
                // The record's secure state (it goes down on the host's `security` event).
                secure: tab.nav.secure(),
            };
            report.address = scene.chrome.address.clone();
            let target = tab.binding.map(|b| b.target);
            report.target = target;
            let committed = tab.nav.host_generation();
            let mut covered = tab.cover.covered() || tab.panel.is_some() || target.is_none();
            match presentation {
                Presentation::Frames => {
                    let rx_covered = target.and_then(|t| self.receiver_covered(t)).unwrap_or(true);
                    let view = target.and_then(|t| self.views.get(&t));
                    let presented = view
                        .and_then(|v| v.presented_gen)
                        .is_some_and(|g| committed != 0 && g == (committed, committed));
                    covered |= rx_covered || !presented;
                    if let Some(view) = view {
                        if let Some(content) = view.content.as_ref() {
                            if Self::admissible(tab, content) && tab.panel.is_none() {
                                if let Some(frame) = self.frame_ref(content) {
                                    in_scene.push((content.host, content.target, content.frame_id));
                                    report.content = Some((content.target, content.frame_id, content.generation));
                                    report.content_buffer = Some(content.buffer_id);
                                    scene.content = Some(frame);
                                }
                            } else {
                                self.stats.withheld += 1;
                            }
                        }
                        if let (Some(popup), Some(_)) = (view.popup.as_ref(), scene.content.as_ref()) {
                            if Self::admissible(tab, popup) {
                                if let Some(frame) = self.frame_ref(popup) {
                                    in_scene.push((popup.host, popup.target, popup.frame_id));
                                    report.popup = Some((popup.target, popup.frame_id, popup.generation));
                                    scene.popup = Some((frame, popup.popup.0, popup.popup.1));
                                }
                            }
                        }
                    }
                }
                Presentation::RemoteLayer => {
                    // The layer the shell holds is this binding's (cleared on unbind, one per
                    // target); without it there is nothing of this host to show.
                    covered |= tab.layer.is_none();
                    if self.remote.is_err() {
                        covered = true;
                    } else if let (Some(layer), Some(target), None) = (&tab.layer, target, &tab.panel) {
                        let size = self.remote_size(target, tab, layer, side);
                        scene.remote = Some(layer.context_id);
                        scene.remote_size = Some(size);
                        report.remote = scene.remote;
                        report.remote_size = scene.remote_size;
                    }
                }
            }
            if covered {
                let (kind, label) = match &tab.panel {
                    Some(panel) => (CoverKind::Panel, panel_label(panel)),
                    None if presentation == Presentation::RemoteLayer && self.remote.is_err() => {
                        (CoverKind::Panel, "private_api_missing".to_owned())
                    }
                    None => (CoverKind::Placeholder, tab.nav.origin().to_owned()),
                };
                scene.cover = Some(Cover { kind, label });
            }
            report.covered = covered;
            if presentation == Presentation::RemoteLayer && covered {
                if let Some(target) = target {
                    acks.push(target);
                }
            }
        }
        (scene, report)
    }

    fn open_remote(&mut self, shell: &Shell, scene: &Scene, report: &FrameReport) {
        // Remote layer, uncovered and with the render server now: input to the committed
        // document opens (§17a.1 item 3; frames mode opens it at a displayed frame).
        if let (Some(tab), Some(_), false) =
            (report.selected.and_then(|id| shell.tab(id)), scene.remote, report.covered)
        {
            let committed = tab.nav.host_generation();
            if let Some(target) = report.target.filter(|_| committed != 0) {
                let opened = self.views.get(&target).and_then(|v| v.remote_input);
                if opened != Some(committed) {
                    let result = self.with_channel(target, |s| s.rx.remote_shown(target, (committed, committed)));
                    if let Some(Ok(true)) = result {
                        self.views.entry(target).or_default().remote_input = Some(committed);
                    }
                }
            }
        }
    }

    fn compose(&mut self, shell: &mut Shell) -> FrameReport {
        self.txn += 1;
        let txn = self.txn;
        let mut in_scene = Vec::new();
        let mut acks = Vec::new();
        let (left, first) = self.pane_scene(shell, 0, &mut in_scene, &mut acks);
        let second = self.split.map(|_| self.pane_scene(shell, 1, &mut in_scene, &mut acks));
        for t in shell.tabs() {
            if !self.panes().contains(&Some(t.id)) && shell.presentation(t.id) == Some(Presentation::RemoteLayer) {
                if let Some(binding) = t.binding {
                    acks.push(binding.target);
                }
            }
        }
        let report = if let Some((right, second)) = second {
            self.backend.commit_split(
                txn,
                (self.pane_geometry(0), &left),
                (self.pane_geometry(1), &right),
                self.pane_origin(1),
            );
            self.open_remote(shell, &left, &first);
            self.open_remote(shell, &right, &second);
            let (focused, other) = if first.selected == self.selected { (first, second) } else { (second, first) };
            self.other_report = Some(other);
            focused
        } else {
            self.backend.commit(txn, &self.geometry(), &left);
            self.open_remote(shell, &left, &first);
            self.other_report = None;
            first
        };
        self.stats.transactions += 1;
        // The cover and the address are with the render server: commit_ack may go out.
        for target in acks {
            shell.cover_committed(target);
        }

        // Bookkeeping: what entered and what left the scene.
        let previous = std::mem::replace(&mut self.last_scene, in_scene.clone());
        for (host, target, frame_id) in previous {
            if !in_scene.contains(&(host, target, frame_id)) {
                self.mark_left(host, target, frame_id, txn);
            }
        }
        let mut first_shown = Vec::new();
        for (host, target, frame_id) in &in_scene {
            if let Some(view) = self.views.get_mut(target) {
                for shown in [view.content.as_mut(), view.popup.as_mut()].into_iter().flatten() {
                    if shown.host == *host && shown.frame_id == *frame_id {
                        shown.left_at = None;
                        if shown.shown_in.is_none() {
                            shown.shown_in = Some(txn);
                            first_shown.push(shown.clone());
                        }
                    }
                }
            }
        }
        if !first_shown.is_empty() {
            self.pending.push_back(TxnRecord { txn, first_shown });
        }
        if let Some(tab) = self.selected.and_then(|id| shell.tab(id)) {
            let covered_before = self.last_report.as_ref().is_some_and(|r| r.selected == Some(tab.id) && r.covered);
            if covered_before && !report.covered {
                self.stats.uncovers += 1;
            }
        }
        report
    }

    /// The size the selected remote-layer target's host layer is shown at (§17a.1 item 1):
    /// the size the host confirmed, clipped to the content rectangle. A smaller size shows
    /// at once; a larger one only one hold after the host confirmed it, so the part the
    /// tree has not covered on screen yet shows the background, never stale pixels.
    fn remote_size(&mut self, target: u64, tab: &Tab, layer: &native_shell::Layer, side: usize) -> (u32, u32) {
        let content = self.pane_geometry(side).content();
        let hold = self.registry.lock().unwrap().config.remote_layer_hold;
        let (confirmed, at) = match tab.layer_size {
            Some(size) => ((size.width.round() as u32, size.height.round() as u32), Some(size.at)),
            None => ((layer.width.round() as u32, layer.height.round() as u32), None),
        };
        let view = self.views.entry(target).or_default();
        let settled = at.is_none_or(|at| at.elapsed() >= hold);
        let size = match view.remote_shown {
            Some(previous) if !settled => (previous.0.min(confirmed.0), previous.1.min(confirmed.1)),
            _ => confirmed,
        };
        let size = (size.0.min(content.width).max(1), size.1.min(content.height).max(1));
        view.remote_shown = Some(size);
        size
    }

    fn receiver_covered(&self, target: u64) -> Option<bool> {
        let r = self.registry.lock().unwrap();
        let host = r.targets.get(&target)?;
        let channel = r.channels.get(host)?;
        let covered = channel.shared.lock().unwrap().rx.covered(target);
        covered
    }

    fn frame_ref(&self, shown: &Shown) -> Option<FrameRef> {
        let r = self.registry.lock().unwrap();
        let channel = r.channels.get(&shown.host)?;
        let buffer = channel.shared.lock().unwrap().buffers.get(&(shown.target, shown.buffer_id)).cloned()?;
        Some(FrameRef {
            channel: shown.host.0,
            target: shown.target,
            frame_id: shown.frame_id,
            buffer_id: shown.buffer_id,
            buffer,
            content: shown.content,
        })
    }

    /// The backend presented the first transaction that showed `shown`.
    fn displayed(&mut self, shell: &mut Shell, shown: &Shown, at_ns: u64) {
        if let Some(received) = shown.received_ns {
            self.timing.record(received, at_ns);
        }
        {
            let r = self.registry.lock().unwrap();
            if let Some(channel) = r.channels.get(&shown.host) {
                let mut s = channel.shared.lock().unwrap();
                let mut out = Vec::new();
                s.rx.displayed(shown.target, shown.role, shown.frame_id, &mut out);
                s.push(out, at_ns);
            }
        }
        if shown.role != Role::Content {
            return;
        }
        let Some(view) = self.views.get_mut(&shown.target) else { return };
        if view.committed == Some(shown.generation) && shown.generation != NO_DOCUMENT {
            view.presented_gen = Some(shown.generation);
            if self.stats.presented.len() == PRESENTED_LOG {
                self.stats.presented.pop_front();
            }
            self.stats.presented.push_back((shown.shown_in.unwrap_or(0), shown.target, shown.generation, at_ns));
            shell.content_frame(shown.target, shown.generation.0);
        }
    }

    /// Frames that left every scene in a presented transaction, and that the backend no
    /// longer reads, go back to the receiver (which then RELEASEs them).
    fn retire(&mut self) {
        let upto = self.presented_upto;
        let (ready, keep): (Vec<Shown>, Vec<Shown>) = std::mem::take(&mut self.retiring).into_iter().partition(|r| {
            r.shown_in.is_none()
                || (r.left_at.is_some_and(|t| t <= upto) && !self.backend.in_use(r.host.0, r.target, r.buffer_id))
        });
        self.retiring = keep;
        if ready.is_empty() {
            return;
        }
        let r = self.registry.lock().unwrap();
        let now = ns_since(self.epoch);
        for shown in ready {
            if let Some(channel) = r.channels.get(&shown.host) {
                let mut s = channel.shared.lock().unwrap();
                let mut out = Vec::new();
                s.rx.retired(shown.target, shown.frame_id, &mut out);
                s.push(out, now);
            }
            self.stats.retired += 1;
        }
    }

    /// Records an input sequence number for `target` and returns the next one.
    pub(crate) fn next_input(&mut self, target: u64) -> u64 {
        let seq = self.inputs.entry(target).or_insert(0);
        *seq += 1;
        *seq
    }

    /// Runs `f` with `target`'s receiver and channel (input routing).
    pub(crate) fn with_channel<T>(&self, target: u64, f: impl FnOnce(&mut crate::channel::Shared) -> T) -> Option<T> {
        let r = self.registry.lock().unwrap();
        let host = r.targets.get(&target)?;
        let channel = r.channels.get(host)?;
        let mut s = channel.shared.lock().unwrap();
        Some(f(&mut s))
    }

    /// TEST ONLY: applies `actions` as if `target`'s receiver had decided them, to show
    /// that the compositor's own rules hold when the receiver's do not (a receiver bug).
    /// A frame that is presented this way and that the receiver never accepted is retired
    /// without a RELEASE (the receiver does not know it).
    #[doc(hidden)]
    pub fn inject(&mut self, target: u64, actions: Vec<Action>) {
        let registry = self.registry.clone();
        let r = registry.lock().unwrap();
        let Some(&host) = r.targets.get(&target) else { return };
        let Some(channel) = r.channels.get(&host) else { return };
        let mut s = channel.shared.lock().unwrap();
        let mut faults = Vec::new();
        self.apply(host, &mut s, actions, &mut faults);
    }

    /// Whether the view of `target` turned secure keyboard entry on (password field).
    pub fn secure_input(&self, target: u64) -> bool {
        self.views.get(&target).is_some_and(|v| v.secure_input)
    }
}

/// The frame rule itself: `shown` is of the committed host generation `committed`
/// (never `NO_DOCUMENT`) and came from the binding `binding`.
fn admits(binding: Option<u64>, committed: u64, shown: &Shown) -> bool {
    binding == Some(shown.target) && committed != 0 && shown.generation == (committed, committed)
}

fn panel_label(panel: &Panel) -> String {
    match panel {
        Panel::Crashed => "This tab crashed".into(),
        Panel::TabFault(reason) => format!("Tab ended: {reason}"),
        Panel::HostFailed(reason) => format!("Engine stopped: {reason}"),
        Panel::RestartLimit => "Engine stopped (restart limit)".into(),
        Panel::Unloaded => "Not loaded".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(target: u64, generation: Generation) -> Shown {
        Shown {
            host: HostId(1),
            target,
            role: Role::Content,
            frame_id: 1,
            buffer_id: 1,
            generation,
            content: (1, 1),
            popup: (0, 0),
            received_ns: None,
            shown_in: None,
            left_at: None,
        }
    }

    #[test]
    fn closing_a_binding_retires_its_view_and_input_sequence_only() {
        let mut shell = Shell::new(Default::default());
        let config = Config::default();
        let backend = crate::headless::SoftHeadless::new(&config.geometry);
        let mut c = Compositor::new(Box::new(backend), config, &mut shell);
        let mut hook = Hook(c.registry.clone());
        // A kept tab still needs its previous sequence and document after
        // every other target has been closed, including remote layers.
        c.views.entry(1).or_default().committed = Some((2, 2));
        assert_eq!(c.next_input(1), 1);
        for id in 2..=133 {
            c.views.entry(id).or_default().remote_input = Some(3);
            assert_eq!(c.next_input(id), 1);
            hook.target_unbound(HostId(2), id);
        }
        // Closing the tab must not skip the display fence on a frame
        // already removed from its view by the receiver.
        let mut pending = shown(2, (3, 3));
        pending.shown_in = Some(1);
        pending.left_at = Some(2);
        c.retiring.push(pending);
        c.frame(&mut shell);
        assert_eq!(c.views.len(), 1);
        assert_eq!(c.inputs.len(), 1);
        assert_eq!(c.retiring.len(), 1);
        assert_eq!(c.stats.retired, 0);
        assert_eq!(c.views[&1].committed, Some((2, 2)));
        assert_eq!(c.next_input(1), 2);
        hook.target_unbound(HostId(1), 1);
        c.frame(&mut shell);
        assert!(c.views.is_empty() && c.inputs.is_empty());
        assert!(c.retiring.is_empty());
        assert_eq!(c.stats.retired, 1);
    }

    /// The frame rule by itself: the committed generation, of the current binding, never
    /// a target without a document.
    #[test]
    fn a_frame_is_admitted_only_for_the_committed_generation_of_the_current_binding() {
        assert!(admits(Some(5), 2, &shown(5, (2, 2))));
        assert!(!admits(Some(5), 2, &shown(5, (1, 1))), "another generation");
        assert!(!admits(Some(5), 2, &shown(5, (3, 3))), "a generation not committed yet");
        assert!(!admits(Some(6), 2, &shown(5, (2, 2))), "another binding (a previous host)");
        assert!(!admits(None, 2, &shown(5, (2, 2))), "no binding");
        assert!(!admits(Some(5), 0, &shown(5, (0, 0))), "no document");
    }
}
