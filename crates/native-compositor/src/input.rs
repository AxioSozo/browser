//! Input routing: the shell's reserved shortcuts first, then the selected tab, and only
//! while it shows its own committed document (`Tab::accepts_input`, contract §11, I3).

use native_shell::{Shell, TabId};
use native_surface::wire::{
    Button, DeltaMode, ImeCancel, ImeCommit, ImeFinish, ImeSetComposition, Key, KeyKind, Msg, Phase, Pointer,
    PointerKind, PointerType, Wheel,
};

use crate::compositor::Compositor;

/// Modifier bits the shell checks for its shortcuts (the wire's modifier mask).
pub const MOD_SHIFT: u32 = 1 << 0;
pub const MOD_CONTROL: u32 = 1 << 1;
pub const MOD_ALT: u32 = 1 << 2;
pub const MOD_META: u32 = 1 << 3;

/// USB HID usages (page 7) of the reserved shortcuts.
const HID_T: u32 = 0x07_0017;
const HID_W: u32 = 0x07_001A;
const HID_Q: u32 = 0x07_0014;
const HID_L: u32 = 0x07_000F;
const HID_R: u32 = 0x07_0015;
const HID_TAB: u32 = 0x07_002B;
const HID_LEFT_BRACKET: u32 = 0x07_002F;
const HID_B: u32 = 0x07_0005;
const HID_COMMA: u32 = 0x07_0036;
const HID_RIGHT_BRACKET: u32 = 0x07_0030;
const HID_RIGHT: u32 = 0x07_004F;
const HID_LEFT: u32 = 0x07_0050;

/// A shortcut the shell keeps for itself: no page ever sees these keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    NewTab,
    CloseTab,
    Quit,
    FocusAddress,
    Reload,
    NextTab,
    PreviousTab,
    /// Cmd-[ on macOS, Alt-Left elsewhere.
    Back,
    /// Cmd-] on macOS, Alt-Right elsewhere.
    Forward,
    /// Cmd/Ctrl-B: hide or show the sidebar.
    ToggleSidebar,
    /// Cmd/Ctrl-, (comma): Settings.
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Routed {
    /// The shell's own; the caller acts on it.
    Shell(Shortcut),
    /// Sent to the host with the generation the user saw.
    Page { target: u64, input_seq: u64, document_generation: u64 },
    /// Dropped: no tab, a cover, a panel, a hung or quiet tab, or a frame of the committed
    /// document not yet displayed.
    Dropped(&'static str),
}

/// What the window showed when an input event arrived: the tab, its target and the
/// committed document. Input queued by the UI and routed later goes only where it was
/// aimed; if anything of this changed meanwhile (a tab switch, a commit, a new host) it is
/// dropped (`route_changed`), never delivered to another tab or document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub tab: TabId,
    pub target: u64,
    pub generation: u64,
}

/// Input that began on one route and has not ended (contract §17a.1 item 3): keys down
/// (their auto-repeat included), buttons down, a composition, a scroll gesture and its
/// momentum. When the route changes (a tab switch, a commit, a cover, a new host) or the page
/// loses keyboard focus it is ended on the route it began on, never continued on another.
#[derive(Clone, Debug)]
pub(crate) struct Held {
    pub(crate) route: Route,
    /// Keys whose down the page got (by `code`), in order.
    keys: Vec<Key>,
    /// Buttons whose down the page got, and the last position it got (implicit capture).
    buttons: Vec<Button>,
    at: (i32, i32),
    composing: bool,
    /// A trackpad scroll the page got the start of, and where its last event was.
    scroll: Scroll,
    wheel_at: (i32, i32),
}

/// Where a phased scroll (trackpad, Magic Mouse) is: its fingers on the surface, lifted
/// (momentum may follow), or its momentum running. A wheel event without phases (a mouse
/// wheel's notch) is an input of its own and holds nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scroll {
    None,
    Gesture,
    Lifted,
    Momentum,
}

impl Scroll {
    /// What a wheel event delivered to the page makes of it.
    fn after(self, w: &Wheel) -> Scroll {
        match (w.phase, w.momentum_phase) {
            (Phase::MayBegin | Phase::Began | Phase::Changed | Phase::Stationary, _) => Scroll::Gesture,
            (Phase::Ended, _) => Scroll::Lifted,
            (Phase::Cancelled, _) => Scroll::None,
            (Phase::None, Phase::Ended | Phase::Cancelled) => Scroll::None,
            (Phase::None, Phase::None) => self,
            (Phase::None, _) => Scroll::Momentum,
        }
    }

    /// Whether `w` continues a scroll (as opposed to starting one, or being a notch), and
    /// so needs this one to have begun on the same page.
    fn continued_by(w: &Wheel) -> bool {
        matches!(w.phase, Phase::Changed | Phase::Stationary | Phase::Ended | Phase::Cancelled)
            || (w.phase == Phase::None && w.momentum_phase != Phase::None)
    }

    fn accepts(self, w: &Wheel) -> bool {
        if w.phase != Phase::None {
            self == Scroll::Gesture
        } else {
            matches!(self, Scroll::Lifted | Scroll::Momentum)
        }
    }
}

impl Held {
    fn new(route: Route) -> Held {
        Held {
            route,
            keys: Vec::new(),
            buttons: Vec::new(),
            at: (0, 0),
            composing: false,
            scroll: Scroll::None,
            wheel_at: (0, 0),
        }
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty() && !self.composing && self.scroll == Scroll::None
    }

    /// What `input`, delivered to the page, begins or ends.
    fn note(&mut self, input: &Input) {
        match input {
            Input::Key(k) => match k.kind {
                KeyKind::Down if !self.keys.iter().any(|h| h.code == k.code) => self.keys.push(k.clone()),
                KeyKind::Up => self.keys.retain(|h| h.code != k.code),
                _ => {}
            },
            Input::Pointer(p) => {
                self.at = (p.x_256, p.y_256);
                match p.kind {
                    PointerKind::Down if !self.buttons.contains(&p.button) => self.buttons.push(p.button),
                    PointerKind::Up => self.buttons.retain(|b| *b != p.button),
                    PointerKind::Cancel => self.buttons.clear(),
                    _ => {}
                }
            }
            Input::ImeSetComposition(m) => self.composing = !m.text.is_empty(),
            Input::ImeCommit(_) | Input::ImeFinish(_) | Input::ImeCancel(_) => self.composing = false,
            Input::Wheel(w) => {
                self.wheel_at = (w.x_256, w.y_256);
                self.scroll = self.scroll.after(w);
            }
        }
    }

    /// The events that end what is held: every key released (no modifier left down), every
    /// button released where the page last saw the pointer, the composition finished, a
    /// scroll gesture or its momentum ended where it last was. The keyboard part only with
    /// `keyboard_only` (the page lost keyboard focus, not the pointer).
    fn endings(&mut self, keyboard_only: bool) -> Vec<Input> {
        let mut out = Vec::new();
        if self.composing {
            // macOS's rule when a text view loses focus mid-composition: the marked text
            // stays as typed (NSTextView and WebKit confirm it on blur), nothing is lost.
            out.push(Input::ImeFinish(ImeFinish {
                target: 0,
                input_seq: 0,
                document_generation: 0,
                keep_selection: false,
            }));
            self.composing = false;
        }
        for k in self.keys.drain(..) {
            out.push(Input::Key(Key { kind: KeyKind::Up, modifiers: 0, text: Vec::new(), timestamp_ns: 0, ..k }));
        }
        if !keyboard_only {
            for button in self.buttons.drain(..) {
                out.push(Input::Pointer(Pointer {
                    target: 0,
                    input_seq: 0,
                    document_generation: 0,
                    timestamp_ns: 0,
                    x_256: self.at.0,
                    y_256: self.at.1,
                    modifiers: 0,
                    buttons: 0,
                    pointer_id: 0,
                    pressure: 0,
                    kind: PointerKind::Up,
                    button,
                    pointer_type: PointerType::Mouse,
                    click_count: 1,
                }));
            }
            let (phase, momentum_phase) = match std::mem::replace(&mut self.scroll, Scroll::None) {
                Scroll::Gesture => (Phase::Ended, Phase::None),
                Scroll::Momentum => (Phase::None, Phase::Ended),
                Scroll::None | Scroll::Lifted => (Phase::None, Phase::None),
            };
            if (phase, momentum_phase) != (Phase::None, Phase::None) {
                out.push(Input::Wheel(Wheel {
                    target: 0,
                    input_seq: 0,
                    document_generation: 0,
                    timestamp_ns: 0,
                    x_256: self.wheel_at.0,
                    y_256: self.wheel_at.1,
                    dx_256: 0,
                    dy_256: 0,
                    modifiers: 0,
                    delta_mode: DeltaMode::Pixel,
                    phase,
                    momentum_phase,
                    precise: true,
                }));
            }
        }
        out
    }
}

/// One page-bound input event. Pointer, wheel and drag coordinates are logical px of the
/// content rectangle in 1/256 units (the target's own coordinates, contract §11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Key(Key),
    Pointer(Pointer),
    Wheel(Wheel),
    ImeSetComposition(ImeSetComposition),
    ImeCommit(ImeCommit),
    ImeFinish(ImeFinish),
    ImeCancel(ImeCancel),
}

impl Input {
    fn stamp(&mut self, target: u64, input_seq: u64, document_generation: u64, now_ns: u64) {
        macro_rules! set {
            ($m:expr) => {{
                $m.target = target;
                $m.input_seq = input_seq;
                $m.document_generation = document_generation;
            }};
        }
        match self {
            Input::Key(m) => {
                set!(m);
                m.timestamp_ns = now_ns;
            }
            Input::Pointer(m) => {
                set!(m);
                m.timestamp_ns = now_ns;
            }
            Input::Wheel(m) => {
                set!(m);
                m.timestamp_ns = now_ns;
            }
            Input::ImeSetComposition(m) => set!(m),
            Input::ImeCommit(m) => set!(m),
            Input::ImeFinish(m) => set!(m),
            Input::ImeCancel(m) => set!(m),
        }
    }

    /// Content-relative position (1/256 px) of a positioned event.
    fn position(&self) -> Option<(i32, i32)> {
        match self {
            Input::Pointer(m) => Some((m.x_256, m.y_256)),
            Input::Wheel(m) => Some((m.x_256, m.y_256)),
            _ => None,
        }
    }

    fn keyboard(&self) -> bool {
        !matches!(self, Input::Pointer(_) | Input::Wheel(_))
    }

    fn into_msg(self) -> Msg {
        match self {
            Input::Key(m) => Msg::Key(m),
            Input::Pointer(m) => Msg::Pointer(m),
            Input::Wheel(m) => Msg::Wheel(m),
            Input::ImeSetComposition(m) => Msg::ImeSetComposition(m),
            Input::ImeCommit(m) => Msg::ImeCommit(m),
            Input::ImeFinish(m) => Msg::ImeFinish(m),
            Input::ImeCancel(m) => Msg::ImeCancel(m),
        }
    }
}

/// The platform's command modifier: Cmd on macOS, Ctrl elsewhere.
fn command(modifiers: u32) -> bool {
    if cfg!(target_os = "macos") {
        modifiers & MOD_META != 0
    } else {
        modifiers & MOD_CONTROL != 0
    }
}

pub fn shortcut(code: u32, modifiers: u32) -> Option<Shortcut> {
    if code == HID_TAB && modifiers & MOD_CONTROL != 0 {
        return Some(if modifiers & MOD_SHIFT != 0 { Shortcut::PreviousTab } else { Shortcut::NextTab });
    }
    // Back and Forward elsewhere: Alt-Left and Alt-Right, the platform's own keys.
    if !cfg!(target_os = "macos") && modifiers & (MOD_ALT | MOD_CONTROL | MOD_META | MOD_SHIFT) == MOD_ALT {
        match code {
            HID_LEFT => return Some(Shortcut::Back),
            HID_RIGHT => return Some(Shortcut::Forward),
            _ => {}
        }
    }
    if !command(modifiers) {
        return None;
    }
    match code {
        HID_LEFT_BRACKET if cfg!(target_os = "macos") => Some(Shortcut::Back),
        HID_RIGHT_BRACKET if cfg!(target_os = "macos") => Some(Shortcut::Forward),
        HID_T => Some(Shortcut::NewTab),
        HID_W => Some(Shortcut::CloseTab),
        HID_Q => Some(Shortcut::Quit),
        HID_L => Some(Shortcut::FocusAddress),
        HID_R => Some(Shortcut::Reload),
        HID_B => Some(Shortcut::ToggleSidebar),
        HID_COMMA => Some(Shortcut::Settings),
        _ => None,
    }
}

impl Compositor {
    /// The tab input goes to: the one the window shows. That is the tab and binding of the
    /// last committed transaction, not `selected`: after a switch, input goes to the new
    /// tab only from the refresh that shows it, and is dropped until then (§7.2, §16).
    fn page_target(&self, shell: &Shell) -> Result<(TabId, u64), &'static str> {
        let shown = self.last_report().ok_or("nothing_shown")?;
        if shown.selected != self.selected() {
            return Err("not_on_screen");
        }
        let tab = shown.selected.and_then(|id| shell.tab(id)).ok_or("no_tab")?;
        if !tab.accepts_input() {
            return Err("tab_not_accepting");
        }
        let binding = tab.binding.ok_or("no_binding")?;
        if shown.target != Some(binding.target) {
            return Err("not_on_screen");
        }
        Ok((tab.id, binding.target))
    }

    /// Where page input would go now, or `None`. A UI that queues input stamps each event
    /// with this when it arrives and routes it later with [`Compositor::send_input`].
    pub fn route(&self, shell: &Shell) -> Option<Route> {
        let (tab, target) = self.page_target(shell).ok()?;
        let generation = shell.tab(tab)?.nav.host_generation();
        (generation != 0).then_some(Route { tab, target, generation })
    }

    fn admit(&mut self, target: u64) -> Result<(u64, u64), &'static str> {
        let seq = self.next_input(target);
        let now = self.now_ns();
        match self.with_channel(target, |s| s.rx.note_input(target, seq, now)) {
            Some(Ok(Some(generation))) => Ok((seq, generation)),
            Some(Ok(None)) => Err("not_displayed"),
            Some(Err(_)) => Err("channel_failed"),
            None => Err("no_channel"),
        }
    }

    /// A key from the window. Reserved shortcuts never reach a page.
    pub fn key(&mut self, shell: &Shell, key: Key) -> Routed {
        if let Some(shortcut) = shortcut(key.code, key.modifiers) {
            return Routed::Shell(shortcut);
        }
        self.send_input(shell, None, Input::Key(key))
    }

    /// A pointer event in window coordinates (logical px, 1/256): only inside the content
    /// rect, translated to it.
    pub fn pointer(&mut self, shell: &Shell, mut pointer: Pointer) -> Routed {
        let (offset, g) = self.focused_pane();
        let mut content = g.content();
        content.x = offset.0;
        content.y += offset.1;
        let (x, y) = (pointer.x_256 as f64 / 256.0, pointer.y_256 as f64 / 256.0);
        if !content.contains(x, y) {
            return Routed::Dropped("outside_content");
        }
        pointer.x_256 -= (content.x * 256) as i32;
        pointer.y_256 -= (content.y * 256) as i32;
        self.send_input(shell, None, Input::Pointer(pointer))
    }

    /// Any page-bound input (positions relative to the content rectangle). With `route`
    /// (what the window showed when the event arrived) it goes there only if that is still
    /// what the window shows; without one, to what the window shows now. A key that is a
    /// reserved shortcut is the shell's and never sent; keyboard input (keys and the input
    /// method) needs the page to have keyboard focus (I5). Input that spans a route change
    /// is ended on the route it began on (§17a.1 item 3): a release whose press the page
    /// under the current route never got is dropped (`unmatched_release`), and while a
    /// button pressed in the page is down, moves and the release reach that page even
    /// outside the content rectangle, clamped to it (implicit capture). The same holds for
    /// the auto-repeat of a held key (`unmatched_repeat`) and the rest of a scroll gesture
    /// and its momentum (`unmatched_scroll`, latched to the page like a capture; a gesture
    /// whose beginning reached no page, because the tab's page was not shown yet, starts on
    /// the page that tab shows at its next event, never on another tab), and every step of
    /// a composition the shell ended, a new composition's first step included, is dropped
    /// (`composition_ended`) until the user's new input: a key or button press reaching the
    /// page, or the UI's word that the input method got a press ([`Compositor::note_new_input`]).
    pub fn send_input(&mut self, shell: &Shell, route: Option<Route>, mut input: Input) -> Routed {
        if let Input::Key(key) = &input {
            if let Some(shortcut) = shortcut(key.code, key.modifiers) {
                return Routed::Shell(shortcut);
            }
        }
        let shown = self.route(shell);
        if self.held.as_ref().is_some_and(|h| Some(h.route) != shown) {
            self.end_held(false);
        }
        if input.keyboard() && !self.page_focused() {
            return Routed::Dropped("page_not_focused");
        }
        // What the page under the current route holds (nothing if the event is for another).
        let held = self.held.as_ref().filter(|h| route.is_none_or(|r| r == h.route));
        match &input {
            Input::Key(k)
                if k.kind == KeyKind::Up && !held.is_some_and(|h| h.keys.iter().any(|d| d.code == k.code)) =>
            {
                return Routed::Dropped("unmatched_release");
            }
            Input::Pointer(p) if p.kind == PointerKind::Up && !held.is_some_and(|h| h.buttons.contains(&p.button)) => {
                return Routed::Dropped("unmatched_release");
            }
            // A key's auto-repeat is that key, held: it goes only where its press went.
            Input::Key(k)
                if k.kind == KeyKind::Repeat && !held.is_some_and(|h| h.keys.iter().any(|d| d.code == k.code)) =>
            {
                return Routed::Dropped("unmatched_repeat");
            }
            Input::Wheel(w)
                if Scroll::continued_by(w)
                    && !held.is_some_and(|h| h.scroll.accepts(w))
                    && !(self.scroll_orphan.is_some() && self.scroll_orphan == shown.map(|s| s.tab)) =>
            {
                return Routed::Dropped("unmatched_scroll");
            }
            Input::ImeSetComposition(_) | Input::ImeCommit(_) | Input::ImeFinish(_) | Input::ImeCancel(_)
                if self.composition_ended =>
            {
                return Routed::Dropped("composition_ended");
            }
            _ => {}
        }
        let captured = match &input {
            Input::Pointer(p) => p.kind != PointerKind::Down && held.is_some_and(|h| !h.buttons.is_empty()),
            Input::Wheel(w) => Scroll::continued_by(w),
            _ => false,
        };
        let content = self.focused_pane().1.content();
        let (max_x, max_y) = ((content.width as i32 * 256 - 1).max(0), (content.height as i32 * 256 - 1).max(0));
        if captured {
            match &mut input {
                Input::Pointer(p) => {
                    p.x_256 = p.x_256.clamp(0, max_x);
                    p.y_256 = p.y_256.clamp(0, max_y);
                }
                Input::Wheel(w) => {
                    w.x_256 = w.x_256.clamp(0, max_x);
                    w.y_256 = w.y_256.clamp(0, max_y);
                }
                _ => {}
            }
        } else if let Some((x, y)) = input.position() {
            if x < 0 || y < 0 || x > max_x || y > max_y {
                return Routed::Dropped("outside_content");
            }
        }
        // A gesture that begins while the tab's page is not shown yet (a navigation) reaches
        // no page: the tab's next page may take its next event (see above).
        let began = matches!(&input, Input::Wheel(w) if matches!(w.phase, Phase::Began | Phase::MayBegin));
        let orphan = self.selected.filter(|t| route.is_none_or(|r| r.tab == *t));
        let target = match self.page_target(shell) {
            Ok((_, target)) => target,
            Err(reason) => {
                if began {
                    self.scroll_orphan = orphan;
                }
                return Routed::Dropped(reason);
            }
        };
        if let Some(route) = route {
            if shown != Some(route) {
                return Routed::Dropped("route_changed");
            }
        }
        // A malformed event from the UI is refused here: sent, it would fail the host's
        // whole channel (the encoder refuses it) and end every tab of the host.
        let mut probe = input.clone();
        probe.stamp(target, 1, 1, 1);
        if native_surface::wire::validate(&probe.into_msg()).is_err() {
            return Routed::Dropped("malformed_input");
        }
        let (input_seq, document_generation) = match self.admit(target) {
            Ok(v) => v,
            Err(reason) => {
                if began {
                    self.scroll_orphan = orphan;
                }
                return Routed::Dropped(reason);
            }
        };
        // The receiver's document is the shell's committed one, or the user saw another.
        if route.is_some_and(|r| r.generation != document_generation) {
            return Routed::Dropped("route_changed");
        }
        if let Some(shown) = shown.filter(|s| s.target == target && s.generation == document_generation) {
            let held = self.held.get_or_insert_with(|| Held::new(shown));
            held.note(&input);
            if held.is_empty() {
                self.held = None;
            }
        }
        if matches!(input, Input::Wheel(_)) {
            self.scroll_orphan = None;
        }
        // New input from the user: whatever the input method sends now is not the late
        // step of a composition the shell ended.
        if match &input {
            Input::Key(k) => k.kind == KeyKind::Down,
            Input::Pointer(p) => p.kind == PointerKind::Down,
            _ => false,
        } {
            self.composition_ended = false;
        }
        input.stamp(target, input_seq, document_generation, self.now_ns());
        let msg = input.into_msg();
        self.with_channel(target, |s| s.send(msg));
        Routed::Page { target, input_seq, document_generation }
    }

    /// Ends input in progress on the route it began on (see [`Held`]); with `keyboard_only`
    /// the keys and the composition only. Sent at once, also to a target no longer shown;
    /// nothing is sent if that document is gone. Returns how many events were sent.
    pub(crate) fn end_held(&mut self, keyboard_only: bool) -> usize {
        let Some(mut held) = self.held.take() else { return 0 };
        if held.composing {
            self.composition_ended = true;
        }
        let endings = held.endings(keyboard_only);
        if !held.is_empty() {
            self.held = Some(held.clone());
        }
        let Route { target, generation, .. } = held.route;
        let mut sent = 0;
        for mut input in endings {
            let seq = self.next_input(target);
            let now = self.now_ns();
            let admitted = self.with_channel(target, |s| s.rx.note_ending_input(target, seq, now, generation));
            if !matches!(admitted, Some(Ok(true))) {
                continue;
            }
            input.stamp(target, seq, generation, now);
            let msg = input.into_msg();
            self.with_channel(target, |s| {
                s.send(msg);
                s.flush();
            });
            sent += 1;
        }
        self.ended_inputs += sent as u64;
        sent
    }

    /// The UI's word that the user pressed a key the input method took (it never reaches the
    /// page as a key): what the input method sends from now on is new input, not a late step
    /// of a composition the shell ended (`composition_ended`).
    pub fn note_new_input(&mut self) {
        self.composition_ended = false;
    }

    /// Input events sent to end input that spanned a route change (tests, reports).
    pub fn ended_inputs(&self) -> u64 {
        self.ended_inputs
    }
}
