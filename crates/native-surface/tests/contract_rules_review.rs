//! Regression tests from the security review of the contract's page-driven and restart
//! rules (`docs/native/reviews/contract-v2-rules-security.md` on branch
//! `native/review/contract-v2-rules`, probes `contract-v2-rules-security-probes/review_probes.rs`
//! at `a04770bb2`). Each probe that asserted a finding is inverted here and asserts the fix;
//! the hold model is kept as it was (it found no counterexample and still must not).

use native_surface::restart::*;
use native_surface::state::*;
use native_surface::wire::*;
use std::result::Result;

const TOKEN: [u8; 32] = [9; 32];
const HOST: u32 = 91;
const ID: u32 = 3;
const S: u64 = 1_000_000_000;
const REFRESH_NS: u64 = 8_333_333;
const SIDE: u32 = 2_048;

struct Rig {
    rx: Receiver,
    seq: u64,
    now: u64,
    frame_id: u64,
    config_seq: [u32; 3],
}

impl Rig {
    /// Targets 1 and 2, generation (1, 1), visible and focused.
    fn new() -> Rig {
        let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(S);
        let connect = Msg::Connect(Connect {
            token: TOKEN,
            host_pid: HOST,
            version_major: VERSION_MAJOR,
            version_minor: 0,
            capabilities: CAPS_MASK,
        });
        let mut out = Vec::new();
        rx.on_message(&decode(encode(1, &connect).unwrap().as_bytes()).unwrap(), HOST, None, S, &mut out).unwrap();
        let mut rig = Rig { rx, seq: 1, now: S, frame_id: 0, config_seq: [0; 3] };
        for target in [1, 2] {
            rig.rx.bind_target(target, ID, (1, 1), 10).unwrap();
            rig.config(target, CONFIG_VISIBLE | CONFIG_FOCUSED);
        }
        rig
    }

    fn config(&mut self, target: u64, flags: u8) -> Vec<Action> {
        self.config_seq[target as usize] += 1;
        self.rx
            .note_config(&TargetConfig {
                target,
                config_seq: self.config_seq[target as usize],
                logical_width: SIDE,
                logical_height: SIDE,
                scale_120: 120,
                color: ColorSpace::Srgb,
                flags,
                frame_rate: 120,
            })
            .unwrap()
    }

    fn host(&mut self, msg: Msg, facts: Option<HandleFacts>) -> Result<Vec<Action>, Failure> {
        let envelope = decode(encode(self.seq + 1, &msg).unwrap().as_bytes()).unwrap();
        let mut out = Vec::new();
        self.rx.on_message(&envelope, HOST, facts, self.now, &mut out)?;
        self.seq += 1;
        Ok(out)
    }

    fn add(
        &mut self,
        target: u64,
        buffer_id: u32,
        role: Role,
        storage: Storage,
        side: u32,
        key: u64,
    ) -> Result<Vec<Action>, Failure> {
        let mut planes = [Plane::default(); MAX_PLANES];
        planes[0] = Plane { offset: 0, stride: side * 4 };
        let add = BufferAdd {
            target,
            total_bytes: (side * 4 * side) as u64,
            modifier: MODIFIER_LINEAR,
            buffer_id,
            width: side,
            height: side,
            fourcc: FOURCC_ARGB8888,
            role,
            storage,
            plane_count: 1,
            color: ColorSpace::Srgb,
            alpha: AlphaMode::Premultiplied,
            planes,
        };
        let mut facts = HandleFacts::new(HandleKey(2, key), add.total_bytes);
        facts.descriptors = (storage == Storage::DmaBuf) as u32;
        self.host(Msg::BufferAdd(add), Some(facts))
    }

    fn frame(&mut self, target: u64, buffer_id: u32) -> Result<Vec<Action>, Failure> {
        let tick = self.rx.begin_frame(target, self.now, REFRESH_NS as u32).unwrap().map_or(0, |b| b.sequence);
        self.frame_id += 1;
        let frame = Frame {
            target,
            frame_id: self.frame_id,
            document_generation: 1,
            navigation_generation: 1,
            begin_frame_seq: tick,
            input_seq: 0,
            paint_time_ns: self.now,
            send_time_ns: self.now,
            identity: ID,
            buffer_id,
            config_seq: 1,
            role: Role::Content,
            flags: 0,
            content_width: 64,
            content_height: 64,
            logical_width: SIDE,
            logical_height: SIDE,
            scale_120: 120,
            popup_x: 0,
            popup_y: 0,
            damage: vec![],
        };
        self.host(Msg::Frame(frame), None)
    }

    fn beat(&mut self, sequence: u64) {
        self.host(Msg::Heartbeat(Heartbeat { sequence, host_time_ns: 0 }), None).unwrap();
    }
}

fn text(target: u64, generation: u64, mode: TextMode, y: i32) -> Msg {
    Msg::TextInput(TextInput {
        target,
        document_generation: generation,
        input_seq: 0,
        // The caret's x names the document, so an applied state can be checked against it.
        caret: Rect { x: generation as i32, y, width: 1, height: 1 },
        mode,
        composing: false,
    })
}

// ---------------------------------------------------------------------------------------
// Finding 1: page-influenced kinds that are still under a fatal budget

/// Finding 1 (inverted). A page that shows a custom cursor of a new size on every frame.
/// CURSOR now carries the image size, so a host keeps its two cursor buffers at 128 × 128
/// and repaints them: no registration per change, and the changes are page-driven
/// latest-state, never fatal.
#[test]
fn a_new_custom_cursor_per_frame_never_ends_the_host() {
    let mut rig = Rig::new();
    rig.add(1, 1, Role::Cursor, Storage::Shm, 128, 1).unwrap();
    rig.add(1, 2, Role::Cursor, Storage::Shm, 128, 2).unwrap();
    let mut last = None;
    for change in 0..2_000u32 {
        rig.now += REFRESH_NS;
        rig.beat(change as u64 + 1);
        let side = 16 + (change % 100) as u16;
        let actions = rig
            .host(
                Msg::Cursor(Cursor {
                    target: 1,
                    document_generation: 1,
                    buffer_id: 1 + change % 2,
                    kind: 0,
                    hotspot_x: side / 2,
                    hotspot_y: 0,
                    width: side,
                    height: side,
                    scale_120: 120,
                }),
                None,
            )
            .unwrap_or_else(|f| panic!("change {change} ended the host: {f:?}"));
        let mut out = Vec::new();
        rig.rx.tick(rig.now, &mut out).unwrap();
        for action in actions.iter().chain(&out) {
            if let Action::SetCursor { size, .. } = action {
                last = Some(*size);
            }
        }
    }
    assert!(rig.rx.failure().is_none());
    assert_eq!(last, Some((115, 115)), "the shell shows the last image size");
}

/// Probe 2 (inverted). A SURFACE_HIDE that removes no popup costs nothing; one that does is
/// bounded by the popup frames before it. 4,000 a second for 3 s never fail.
#[test]
fn popup_hides_never_end_the_host() {
    let mut rig = Rig::new();
    for sent in 0..12_000u64 {
        rig.now += S / 4_000;
        if sent % 4_000 == 3_999 {
            rig.beat(sent / 4_000 + 1);
        }
        rig.host(Msg::SurfaceHide(SurfaceHide { target: 2, role: Role::Popup }), None)
            .unwrap_or_else(|f| panic!("hide {sent} ended the host: {f:?}"));
    }
}

// ---------------------------------------------------------------------------------------
// Finding 2: the strike limit against a patient page

/// Finding 3 (inverted). A healthy run removes one strike, not all: the review's pattern
/// (a healthy run, then two quick deaths) now ends at the user, and the best patient page
/// (one death right after each healthy run) gets at most 6 restarts an hour.
#[test]
fn a_patient_page_gets_at_most_six_restarts_an_hour() {
    let mut slot = HostSlot::new(RestartLimits::default());
    let mut now = 0u64;
    slot.started(now, Start::User);
    let mut stopped = false;
    'day: for _ in 0..200 {
        for run in [600 * S, 5 * S, 5 * S] {
            now += run;
            if slot.failed(now, FailureKind::PageCausable, true) == Decision::WaitForUser {
                stopped = true;
                break 'day;
            }
            slot.started(now, Start::Automatic);
        }
    }
    assert!(stopped, "the review's pattern was restarted for ever");

    let mut slot = HostSlot::new(RestartLimits::default());
    let (mut now, mut restarts) = (0u64, 0u32);
    slot.started(now, Start::User);
    let day = 24 * 3_600 * S;
    while now < day {
        now += 600 * S;
        if slot.failed(now, FailureKind::PageCausable, true) == Decision::Restart {
            restarts += 1;
            slot.started(now, Start::Automatic);
        }
    }
    let per_hour = restarts as f64 / 24.0;
    println!("{{\"probe\":\"patient_page\",\"hours\":24,\"restarts\":{restarts},\"per_hour\":{per_hour:.1}}}");
    assert!(per_hour <= 6.0, "{per_hour}");
}

// ---------------------------------------------------------------------------------------
// Finding 4: attribution

/// Finding 4 (inverted). A crash or a hang names no tab, so no tab reloads automatically;
/// the user's reload of one tab loads that tab only.
#[test]
fn an_unattributed_failure_reloads_nothing_automatically() {
    let mut rig = Rig::new();
    rig.rx.transport_failed("host_died");
    assert_eq!(rig.rx.failed_target(), None);
    // Tab 2 is the page that crashed the host; nothing says so.
    let tabs = [
        TabAtFailure { target: 1, visible: true, caused: rig.rx.failed_target() == Some(1) },
        TabAtFailure { target: 2, visible: true, caused: rig.rx.failed_target() == Some(2) },
    ];
    for restore_full in [false, true] {
        assert_eq!(restore_plan(&tabs, restore_full, None), vec![(1, TabPlan::Panel), (2, TabPlan::Panel)]);
        assert_eq!(
            restore_plan(&tabs, restore_full, Some((1, Cause::User))),
            vec![(1, TabPlan::Load(Cause::User)), (2, TabPlan::Panel)]
        );
    }
}

/// Finding 4 (inverted). Two tabs of one host share its GPU. Tab 2's frame waits first (the
/// heavy job), tab 1's frame queues behind it. One late tab is named; when both are late
/// the receiver names neither.
#[test]
fn a_fence_timeout_names_a_tab_only_when_one_is_late() {
    let mut rig = Rig::new();
    rig.add(1, 1, Role::Content, Storage::DmaBuf, 64, 1).unwrap();
    rig.add(2, 1, Role::Content, Storage::DmaBuf, 64, 2).unwrap();
    rig.frame(2, 1).unwrap(); // the culprit's frame starts waiting
    rig.now += 60_000_000;
    rig.frame(1, 1).unwrap(); // the neighbour's frame waits behind it, 60 ms later
    let mut out = Vec::new();
    rig.now += 45_000_000; // 105 ms: only the culprit's deadline has passed
    assert_eq!(rig.rx.tick(rig.now, &mut out), Err(Failure("fence_timeout")));
    assert_eq!(rig.rx.failed_target(), Some(2), "one late fence is named correctly");

    let mut rig = Rig::new();
    rig.add(1, 1, Role::Content, Storage::DmaBuf, 64, 1).unwrap();
    rig.add(2, 1, Role::Content, Storage::DmaBuf, 64, 2).unwrap();
    rig.frame(2, 1).unwrap();
    rig.now += 2_000_000;
    rig.frame(1, 1).unwrap(); // 2 ms later
    rig.now += 110_000_000; // the shell's next tick sees both late (112 ms and 110 ms)
    assert_eq!(rig.rx.tick(rig.now, &mut out), Err(Failure("fence_timeout")));
    assert_eq!(rig.rx.failed_target(), None, "two late tabs: neither is named");
}

/// Probe 6 (inverted). A failure names only an open tab of this channel, never an id the
/// channel never had (another host's tab id).
#[test]
fn a_failure_never_names_a_tab_of_another_host() {
    let mut rig = Rig::new();
    let foreign = Msg::SurfaceHide(SurfaceHide { target: 777, role: Role::Popup });
    assert_eq!(rig.host(foreign, None), Err(Failure("unknown_target")));
    assert_eq!(rig.rx.failed_target(), None);
}

// ---------------------------------------------------------------------------------------
// The hold rule (§7.4 rules 2, 4, 5) against a model: no counterexample expected

struct Rng(u64);
impl Rng {
    fn next(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % below
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shown {
    mode: TextMode,
    caret: (i32, i32),
}

#[derive(Default)]
struct Tab {
    committed: u64,
    engine: u64,
    focused: bool,
    held: Option<(u64, Shown)>,
    current: Option<Shown>,
    // What the receiver's actions say.
    text: Option<Shown>,
    secure: bool,
}

struct Model {
    rig: Rig,
    tabs: [Tab; 3],
    app_active: bool,
    serial: i32,
    beat: u64,
    applied: u64,
    held_applied: u64,
    deferred: u64,
}

impl Model {
    fn absorb(&mut self, actions: &[Action]) {
        for action in actions {
            match action {
                Action::Navigate { target, .. } => self.tabs[*target as usize].text = None,
                Action::TextInput { target, mode, caret, .. } => {
                    let tab = &mut self.tabs[*target as usize];
                    assert_eq!(
                        caret.x as u64, tab.committed,
                        "a state of document {} applied under {}",
                        caret.x, tab.committed
                    );
                    tab.text = Some(Shown { mode: *mode, caret: (caret.x, caret.y) });
                    self.applied += 1;
                }
                Action::SecureInput { target, enabled } => self.tabs[*target as usize].secure = *enabled,
                _ => {}
            }
        }
        for (id, tab) in self.tabs.iter().enumerate().skip(1) {
            if tab.secure {
                let password = tab.text.is_some_and(|shown| shown.mode == TextMode::Password);
                assert!(password && tab.focused && self.app_active, "secure entry on without cause, tab {id}");
            }
        }
    }

    fn wanted(&self, tab: &Tab) -> bool {
        self.app_active && tab.focused && tab.current.is_some_and(|shown| shown.mode == TextMode::Password)
    }

    fn text_input(&mut self, target: u64, mode: TextMode) {
        self.serial = (self.serial + 1) % 1_000;
        self.rig.now += 10_000;
        let generation = self.tabs[target as usize].engine;
        let shown = Shown { mode, caret: (generation as i32, self.serial) };
        let actions = self.rig.host(text(target, generation, mode, self.serial), None).unwrap();
        let tab = &mut self.tabs[target as usize];
        if generation == tab.committed {
            tab.current = Some(shown);
        } else if generation > tab.committed {
            tab.held = Some((generation, shown));
        }
        let before = self.applied;
        self.absorb(&actions);
        let tab = &self.tabs[target as usize];
        if generation == tab.committed {
            if self.applied == before && tab.text != tab.current {
                self.deferred += 1;
            }
            // Rule 5: on at once, whatever the budget.
            if self.wanted(tab) {
                assert!(tab.secure, "a password field of the committed document left secure entry off");
            }
        }
    }

    fn commit(&mut self, target: u64) {
        let tab = &mut self.tabs[target as usize];
        if tab.committed == tab.engine {
            return;
        }
        tab.committed += 1;
        let generation = tab.committed;
        tab.current = tab.held.filter(|(held, _)| *held == generation).map(|(_, shown)| shown);
        if tab.held.is_some_and(|(held, _)| held <= generation) {
            tab.held = None;
        }
        if tab.current.is_some() {
            self.held_applied += 1;
        }
        let mut out = Vec::new();
        self.rig.rx.commit(target, (generation, generation), 10 + generation as OriginId, &mut out).unwrap();
        self.absorb(&out);
        let tab = &self.tabs[target as usize];
        assert_eq!(tab.text, tab.current, "after the commit of {generation}");
        assert_eq!(tab.secure, self.wanted(tab), "secure entry after the commit of {generation}");
    }

    fn refresh(&mut self) {
        self.rig.now += REFRESH_NS;
        self.beat += 1;
        self.rig.beat(self.beat);
        let mut out = Vec::new();
        self.rig.rx.tick(self.rig.now, &mut out).unwrap();
        self.absorb(&out);
        for (id, tab) in self.tabs.iter().enumerate().skip(1) {
            assert_eq!(tab.text, tab.current, "tab {id} after a refresh");
            assert_eq!(tab.secure, self.wanted(tab), "secure entry of tab {id} after a refresh");
        }
    }
}

/// An honest two-channel host: every TEXT_INPUT carries the engine's current document, the
/// commits reach the shell later and in order. Random focus, activation, floods, commits and
/// refreshes. Checked: a state is only ever applied under its own document; secure entry is
/// never on without a focused password field of the committed document; it is on at once
/// for one; and after every refresh and every commit the shell shows exactly what the rules
/// say (the last state of the committed document, or the one held for it).
#[test]
fn the_hold_rule_matches_a_model() {
    let modes = [TextMode::None, TextMode::Text, TextMode::Password, TextMode::Password];
    let (mut applied, mut held_applied, mut deferred) = (0, 0, 0);
    for seed in 1..=400u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut model = Model {
            rig: Rig::new(),
            tabs: Default::default(),
            app_active: true,
            serial: 0,
            beat: 0,
            applied: 0,
            held_applied: 0,
            deferred: 0,
        };
        for tab in model.tabs.iter_mut().skip(1) {
            (tab.committed, tab.engine, tab.focused) = (1, 1, true);
        }
        for _ in 0..600 {
            let target = 1 + rng.next(2);
            match rng.next(20) {
                0..=7 => model.text_input(target, modes[rng.next(4) as usize]),
                8 => {
                    // A flood on one tab, well over the latest-state budget.
                    for _ in 0..(100 + rng.next(400)) {
                        let target = if rng.next(8) == 0 { 3 - target } else { target };
                        model.text_input(target, modes[rng.next(4) as usize]);
                    }
                }
                9..=10 => {
                    let tab = &mut model.tabs[target as usize];
                    if tab.engine < tab.committed + 2 {
                        tab.engine += 1; // the engine commits; the shell has not read it yet
                    }
                }
                11..=13 => model.commit(target),
                14..=15 => {
                    let focused = rng.next(2) == 0;
                    model.tabs[target as usize].focused = focused;
                    let flags = if focused { CONFIG_VISIBLE | CONFIG_FOCUSED } else { CONFIG_VISIBLE };
                    let actions = model.rig.config(target, flags);
                    model.absorb(&actions);
                }
                16 => {
                    model.app_active = !model.app_active;
                    let mut out = Vec::new();
                    model.rig.rx.set_app_active(model.app_active, &mut out);
                    model.absorb(&out);
                }
                _ => model.refresh(),
            }
        }
        model.refresh();
        applied += model.applied;
        held_applied += model.held_applied;
        deferred += model.deferred;
    }
    println!("{{\"probe\":\"hold_model\",\"cases\":400,\"applied\":{applied},\"held_then_applied\":{held_applied},\"deferred\":{deferred}}}");
    assert!(held_applied > 1_000 && deferred > 1_000, "the model did not reach the hold or the deferral");
}

/// The gap the model found by construction (not a finding), closed: over budget, a password
/// state of an unfocused tab is deferred; when focus arrives, it applies with the focus and
/// secure entry is on at once, not at the next refresh.
#[test]
fn a_deferred_password_state_applies_when_focus_arrives() {
    let mut rig = Rig::new();
    rig.config(1, CONFIG_VISIBLE);
    for y in 0..300 {
        rig.host(text(1, 1, TextMode::Text, y), None).unwrap();
    }
    assert!(rig.host(text(1, 1, TextMode::Password, 5), None).unwrap().is_empty());
    let on_focus = rig.config(1, CONFIG_VISIBLE | CONFIG_FOCUSED);
    assert!(on_focus.contains(&Action::SecureInput { target: 1, enabled: true }), "{on_focus:?}");
    let mut out = Vec::new();
    rig.now += REFRESH_NS;
    rig.rx.tick(rig.now, &mut out).unwrap();
    assert!(out.is_empty(), "{out:?}");
}
