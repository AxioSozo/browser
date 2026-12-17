//! Model-based properties of the shell's receiver state machine against an adversarial
//! host. A shadow model built only from the shell's own decisions (which tab has which
//! identity, which generation is committed with which origin) and a model compositor
//! (what is on screen, what it still reads) checks every action:
//!
//! - I2: a presented frame always carries the identity the shell bound to that tab, from a
//!   buffer registered to that tab; a frame claiming another identity fails the channel;
//!   no kernel object is ever registered twice (no pixel aliasing across tabs).
//! - I3: a presented frame's generation is the tab's committed generation and its origin is
//!   the origin the shell committed for it; every frame on screen carries the address
//!   bar's origin; a popup is on screen only over content of its own generation.
//! - Buffer lifetime: a frame is released only once the compositor no longer reads it
//!   (it retires frames late here: delayed display), a buffer is dropped only when no
//!   frame on screen or retiring reads it, and every accepted frame is released exactly
//!   once, through commits, closes, resizes (older configs), fences and hold expiry.
//! - After a failure nothing goes to the host, and closing every tab still frees every
//!   buffer once the compositor is done with it.
//!
//! - Page-driven state (contract §7.4): a TEXT_INPUT is applied only under the document
//!   it names (held for a newer one's commit, dropped for an older one), secure keyboard
//!   entry is on only while the applied state is a password field, and an impossible
//!   CURSOR or TEXT_INPUT ends its tab (EndTarget) with every frame and buffer of that tab
//!   released, while the channel stays up.
//!
//! - The cover (contract §16): from a bind or a commit, same origin or not, a tab is
//!   covered until the shell reported `first_paint` of its committed generation and a
//!   content frame of that generation is presented; only then does `Uncover` come. While
//!   covered no input goes through and no popup shows, and a same-document address of
//!   another origin or another document is refused.
//!
//! Fix-round changes: u64 sequence numbers, frames answer ticks from `begin_frame`, the
//! compositor model retires frames (retire-before-release), dma-buf frames wait for fences,
//! inputs may be dropped while the screen does not show the committed document.

use std::collections::{BTreeMap, BTreeSet};

use native_surface::state::*;
use native_surface::wire::*;
use proptest::prelude::*;
use std::result::Result;

const TOKEN: [u8; 32] = [7; 32];
const HOST: u32 = 4242;

#[derive(Clone, Debug)]
enum Op {
    Bind {
        identity: u8,
    },
    Commit {
        target: u8,
        same_origin: bool,
    },
    Close {
        target: u8,
    },
    Config {
        target: u8,
        wrong_size: bool,
    },
    Input {
        target: u8,
    },
    Displayed {
        target: u8,
        popup: bool,
    },
    Retire {
        pick: u8,
    },
    Signal {
        pick: u8,
    },
    Tick {
        advance_ms: u16,
    },
    Add {
        target: u8,
        buffer: u8,
        role: u8,
        key: u8,
        short: bool,
        dmabuf: bool,
    },
    Remove {
        target: u8,
        buffer: u8,
    },
    Frame {
        target: u8,
        buffer: u8,
        identity_ok: bool,
        gen_delta: i8,
        skew: bool,
        config_delta: i8,
        popup: bool,
        input: u8,
        reuse_id: bool,
        tick: u8,
    },
    Hide {
        target: u8,
    },
    Heartbeat,
    Cursor {
        target: u8,
        buffer: u8,
    },
    /// `doc`: 0 an older document, 1 the committed one, 2 and 3 documents not committed
    /// yet. `bad_input` names an input the shell never sent (ends the tab).
    TextInput {
        target: u8,
        doc: u8,
        password: bool,
        bad_input: bool,
    },
    Ack {
        target: u8,
        seq: u8,
    },
    WrongSender {
        target: u8,
    },
    BadSeq,
    /// The shell reports `first_paint`: of the committed generation, or (`stale`) of the
    /// one before it.
    FirstPaint {
        target: u8,
        stale: bool,
    },
    /// The shell reports a same-document address: of the committed origin, or (`foreign`)
    /// of another one.
    SameDocument {
        target: u8,
        foreign: bool,
    },
}

/// Operations. Most are what an honest host and shell do; deliberate protocol errors
/// (an unbound target, a raw buffer id `9`, a wrong identity, a future config, a frame
/// without a tick, a bad sequence number, ...) stay in, but rare, so a case runs long
/// enough to reach presents, commits, closes and retirements before it may fail.
fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (0u8..3).prop_map(|identity| Op::Bind { identity }),
        10 => (any::<u8>(), prop::bool::weighted(0.3)).prop_map(|(target, same_origin)| Op::Commit { target, same_origin }),
        3 => any::<u8>().prop_map(|target| Op::Close { target }),
        8 => (any::<u8>(), prop::bool::weighted(0.02)).prop_map(|(target, wrong_size)| Op::Config { target, wrong_size }),
        10 => any::<u8>().prop_map(|target| Op::Input { target }),
        20 => (any::<u8>(), any::<bool>()).prop_map(|(target, popup)| Op::Displayed { target, popup }),
        20 => any::<u8>().prop_map(|pick| Op::Retire { pick }),
        10 => any::<u8>().prop_map(|pick| Op::Signal { pick }),
        5 => prop_oneof![9 => 0u16..40, 1 => 40u16..3000].prop_map(|advance_ms| Op::Tick { advance_ms }),
        15 => (any::<u8>(), 1u8..100, 1u8..4, 0u8..100, prop::bool::weighted(0.01), prop::bool::weighted(0.2))
            .prop_map(|(target, buffer, role, key, short, dmabuf)| Op::Add { target, buffer, role, key, short, dmabuf }),
        3 => (any::<u8>(), 1u8..100).prop_map(|(target, buffer)| Op::Remove { target, buffer }),
        50 => (
            (any::<u8>(), 1u8..250, prop::bool::weighted(0.998), -1i8..3, prop::bool::weighted(0.002)),
            (
                prop_oneof![960 => Just(0i8), 37 => Just(-1i8), 3 => Just(1i8)],
                prop::bool::weighted(0.2),
                0u8..250,
                prop::bool::weighted(0.002),
                0u8..250,
            ),
        )
            .prop_map(|((target, buffer, identity_ok, gen_delta, skew), (config_delta, popup, input, reuse_id, tick))| Op::Frame {
                target, buffer, identity_ok, gen_delta, skew, config_delta, popup, input, reuse_id, tick
            }),
        4 => any::<u8>().prop_map(|target| Op::Hide { target }),
        10 => Just(Op::Heartbeat),
        4 => (any::<u8>(), 0u8..250).prop_map(|(target, buffer)| Op::Cursor { target, buffer }),
        8 => (any::<u8>(), 0u8..4, any::<bool>(), prop::bool::weighted(0.02))
            .prop_map(|(target, doc, password, bad_input)| Op::TextInput { target, doc, password, bad_input }),
        6 => (any::<u8>(), 0u8..60).prop_map(|(target, seq)| Op::Ack { target, seq }),
        2 => any::<u8>().prop_map(|target| Op::WrongSender { target }),
        1 => prop::bool::weighted(0.25).prop_map(|bad| if bad { Op::BadSeq } else { Op::Heartbeat }),
        10 => (any::<u8>(), prop::bool::weighted(0.2)).prop_map(|(target, stale)| Op::FirstPaint { target, stale }),
        3 => (any::<u8>(), any::<bool>()).prop_map(|(target, foreign)| Op::SameDocument { target, foreign }),
    ]
}

#[derive(Default, Debug)]
struct Shadow {
    identity: u32,
    committed: Generation,
    origin: OriginId,
    config_seq: u32,
    input_sent: u64,
    input_acked: u64,
    last_tick: u64,
    registered: BTreeMap<u32, (Role, HandleKey)>,
    outstanding: BTreeSet<u64>,
    /// frame_id -> buffer_id of every outstanding frame (the buffer is in flight).
    busy: BTreeMap<u64, u32>,
    /// The applied text-input state is a password field.
    password: bool,
    /// Secure keyboard entry is on for this tab.
    secure: bool,
    /// The content is covered (from the bind or a commit until Uncover).
    covered: bool,
    /// The shell reported `first_paint` of the committed generation.
    painted: bool,
}

#[derive(Clone, Copy, Debug)]
struct Shown {
    frame_id: u64,
    buffer_id: u32,
    generation: Generation,
    origin: OriginId,
}

struct World {
    rx: Receiver,
    /// The identity this channel serves (fixed by the first bind).
    identity: Option<u32>,
    targets: BTreeMap<u64, Shadow>,
    next_target: u64,
    keys: BTreeMap<HandleKey, (u64, u32)>,
    released: BTreeSet<u64>,
    seq: u64,
    frame_id: u64,
    heartbeat: u64,
    now: u64,
    origins: u64,
    failed: bool,
    presented: u64,
    uncovered: u64,
    /// Model compositor: what each slot shows, and frames it took off screen but still
    /// reads (retired later by `Op::Retire`).
    on_screen: BTreeMap<(u64, Role), Shown>,
    retiring: Vec<(u64, Shown)>,
    /// Frames waiting for fences.
    fences: Vec<(u64, u64)>,
}

const LOGICAL: u32 = 64;
/// Buffer picks that stand for a misbehaving host sending a raw buffer id.
const RAW: [u8; 2] = [99, 249];

impl World {
    fn new() -> World {
        let mut world = World {
            rx: Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(1_000_000_000),
            identity: None,
            targets: BTreeMap::new(),
            next_target: 1,
            keys: BTreeMap::new(),
            released: BTreeSet::new(),
            seq: 0,
            frame_id: 0,
            heartbeat: 0,
            now: 1_000_000_000,
            origins: 1000,
            failed: false,
            presented: 0,
            uncovered: 0,
            on_screen: BTreeMap::new(),
            retiring: Vec::new(),
            fences: Vec::new(),
        };
        let connect = Msg::Connect(Connect {
            token: TOKEN,
            host_pid: HOST,
            version_major: VERSION_MAJOR,
            version_minor: 0,
            capabilities: CAPS_MASK,
        });
        let (result, actions) = world.host(connect, HOST, None, false);
        assert_eq!(result, Ok(Disposition::Accepted));
        assert!(matches!(actions[..], [Action::SendConnected { .. }]));
        world
    }

    /// A valid prefix: two bound, configured targets with three content buffers and one
    /// popup buffer each, so random operations start from a live channel (the review
    /// found that unseeded cases almost never reach a Present).
    fn seed(&mut self) {
        for t in 0..2u8 {
            self.apply(&Op::Bind { identity: 0 });
            self.apply(&Op::Config { target: t, wrong_size: false });
            for (buffer, role) in [(1u8, 1u8), (2, 1), (3, 1), (4, 2)] {
                self.apply(&Op::Add { target: t, buffer, role, key: t * 8 + buffer, short: false, dmabuf: false });
            }
        }
        assert!(!self.failed, "the seed prefix is valid");
    }

    /// Maps a fuzzed byte onto bound, closed or never-bound target ids.
    fn target(&self, pick: u8) -> u64 {
        if pick == 255 || self.next_target <= 1 {
            return self.next_target;
        }
        1 + pick as u64 % (self.next_target - 1)
    }

    /// A registered buffer of `role` that no outstanding frame holds (what an honest host
    /// paints into), or `None`. A [`RAW`] pick stands for a misbehaving host.
    fn free_buffer(&self, target: u64, role: Option<Role>, pick: u8) -> Option<u32> {
        if RAW.contains(&pick) {
            return None;
        }
        let shadow = self.targets.get(&target)?;
        let busy: BTreeSet<u32> = shadow.busy.values().copied().collect();
        let free: Vec<u32> = shadow
            .registered
            .iter()
            .filter(|(id, (r, _))| {
                role.is_none_or(|role| *r == role) && !busy.contains(id) && !self.reads(target, **id)
            })
            .map(|(id, _)| *id)
            .collect();
        (!free.is_empty()).then(|| free[pick as usize % free.len()])
    }

    fn sync_failed(&mut self) {
        if self.rx.failure().is_some() {
            self.failed = true;
        }
    }

    /// Sends one host message through the real codec (so the state machine only sees
    /// codec-valid messages), then checks every resulting action.
    fn host(
        &mut self,
        msg: Msg,
        pid: u32,
        facts: Option<HandleFacts>,
        bad_seq: bool,
    ) -> (Result<Disposition, Failure>, Vec<Action>) {
        let seq = if bad_seq { self.seq + 2 } else { self.seq + 1 };
        let Ok(encoded) = encode(seq, &msg) else {
            return (Ok(Disposition::Ignored("invalid")), vec![]);
        };
        let envelope = decode(encoded.as_bytes()).expect("codec round trip");
        let mut actions = Vec::new();
        let result = self.rx.on_message(&envelope, pid, facts, self.now, &mut actions);
        if self.failed {
            assert!(result.is_err(), "a failed channel accepted a message");
            assert!(actions.is_empty(), "a failed channel produced actions");
        }
        match result {
            Ok(Disposition::Accepted) => self.seq = seq,
            Ok(Disposition::Ignored(_)) => {}
            Err(_) => self.failed = true,
        }
        (result, actions)
    }

    fn reads(&self, target: u64, buffer_id: u32) -> bool {
        self.on_screen.iter().any(|((t, _), shown)| *t == target && shown.buffer_id == buffer_id)
            || self.retiring.iter().any(|(t, shown)| *t == target && shown.buffer_id == buffer_id)
    }

    fn reads_frame(&self, target: u64, frame_id: u64) -> bool {
        self.on_screen.iter().any(|((t, _), shown)| *t == target && shown.frame_id == frame_id)
            || self.retiring.iter().any(|(t, shown)| *t == target && shown.frame_id == frame_id)
    }

    /// Checks one transaction's actions and plays the model compositor.
    fn check(&mut self, actions: Vec<Action>) {
        let mut ended = Vec::new();
        for action in actions {
            if self.failed {
                assert!(
                    !matches!(
                        action,
                        Action::Release { .. } | Action::SendConnected { .. } | Action::RequestRepaint { .. }
                    ),
                    "a failed channel still talks to the host: {action:?}"
                );
            }
            match action {
                Action::Present { target, identity, generation, origin, buffer_id, frame_id, role, .. } => {
                    let shadow = self.targets.get(&target).expect("presented on an unbound or closed tab");
                    assert_eq!(identity, shadow.identity, "I2: frame shown under another identity");
                    assert_eq!(generation, shadow.committed, "I3: frame of an uncommitted/old generation shown");
                    assert_eq!(origin, shadow.origin, "I3: address bar origin differs from the frame's");
                    let (buffer_role, _) =
                        shadow.registered.get(&buffer_id).expect("I2: buffer not registered to this tab");
                    assert_eq!(*buffer_role, role);
                    assert!(shadow.outstanding.contains(&frame_id), "presented a frame that is not outstanding");
                    assert!(!self.reads(target, buffer_id), "presented into a buffer the compositor still reads");
                    self.presented += 1;
                    let shown = Shown { frame_id, buffer_id, generation, origin };
                    if let Some(old) = self.on_screen.insert((target, role), shown) {
                        self.retiring.push((target, old));
                    }
                }
                Action::Remove { target, role, frame_id } => {
                    let shown = self.on_screen.get(&(target, role)).copied();
                    let shown =
                        shown.filter(|s| s.frame_id == frame_id).expect("removed a frame that is not on screen");
                    self.on_screen.remove(&(target, role));
                    self.retiring.push((target, shown));
                }
                Action::Navigate { target, generation, origin } => {
                    let shadow = self.targets.get_mut(&target).expect("navigate on an unknown tab");
                    assert_eq!((generation, origin), (shadow.committed, shadow.origin));
                    shadow.password = false; // a commit clears the text-input state
                    shadow.covered = true;
                }
                Action::Uncover { target, generation } => {
                    let content = self.on_screen.get(&(target, Role::Content)).map(|shown| shown.generation);
                    let shadow = self.targets.get_mut(&target).expect("uncover on an unknown tab");
                    assert!(!self.failed, "a failed channel lifted a cover");
                    assert!(shadow.covered, "uncovered twice");
                    assert_eq!(generation, shadow.committed, "I3: uncovered for another generation");
                    assert!(shadow.painted, "I3: uncovered before first_paint");
                    assert_eq!(content, Some(generation), "I3: uncovered without a frame of the document");
                    shadow.covered = false;
                    self.uncovered += 1;
                }
                Action::Release { target, frame_id, .. } => {
                    assert!(self.released.insert(frame_id), "frame {frame_id} released twice");
                    assert!(
                        !self.reads_frame(target, frame_id),
                        "frame {frame_id} released while the compositor reads it"
                    );
                    if let Some(shadow) = self.targets.get_mut(&target) {
                        assert!(shadow.outstanding.remove(&frame_id), "released a frame that was never accepted");
                        shadow.busy.remove(&frame_id);
                    }
                }
                Action::DropBuffer { target, buffer_id } => {
                    assert!(!self.reads(target, buffer_id), "buffer {buffer_id} dropped while the compositor reads it");
                    if let Some(shadow) = self.targets.get_mut(&target) {
                        if let Some((_, key)) = shadow.registered.remove(&buffer_id) {
                            self.keys.remove(&key);
                        }
                    }
                }
                Action::AwaitFence { target, frame_id, .. } => self.fences.push((target, frame_id)),
                Action::TextInput { target, mode, caret, .. } => {
                    let shadow = self.targets.get_mut(&target).expect("text input on an unknown tab");
                    // The model's host writes the document generation (mod 32) into the caret; the
                    // receiver clamps the caret to the content rect, empty before the first config.
                    let expected = if shadow.config_seq == 0 { 0 } else { shadow.committed.0 % 32 };
                    assert_eq!(caret.x as u64, expected, "a text-input state of another document");
                    shadow.password = mode == TextMode::Password;
                }
                Action::SecureInput { target, enabled } => {
                    if let Some(shadow) = self.targets.get_mut(&target) {
                        shadow.secure = enabled;
                    }
                }
                Action::EndTarget { target, .. } => {
                    assert!(!self.failed, "a failed channel ended a tab");
                    assert!(self.targets.contains_key(&target), "ended a tab that is not open");
                    ended.push(target);
                }
                _ => {}
            }
        }
        for shadow in self.targets.values() {
            assert!(!shadow.secure || shadow.password, "secure entry on without a password field");
        }
        // The receiver closed these tabs itself; the compositor finishes reading them.
        for id in ended {
            self.forget(id);
        }
        // (A tab the shell is closing is gone from the receiver already.)
        for (id, shadow) in &self.targets {
            if let Some(covered) = self.rx.covered(*id) {
                assert_eq!(covered, shadow.covered, "the receiver's cover differs from its actions");
            }
        }
        self.check_screen();
    }

    /// A tab is gone (closed by the shell or ended by the receiver): the compositor
    /// finishes its reads, and nothing of it may stay registered or outstanding.
    fn forget(&mut self, id: u64) {
        while let Some(index) = self.retiring.iter().position(|(t, _)| *t == id) {
            self.retire(index);
        }
        assert!(!self.on_screen.keys().any(|(t, _)| *t == id), "a closed tab is still on screen");
        if let Some(shadow) = self.targets.remove(&id) {
            if !self.failed {
                assert!(shadow.outstanding.is_empty(), "closing a tab leaked frames {:?}", shadow.outstanding);
            }
            assert!(shadow.registered.is_empty(), "closing a tab leaked buffers {:?}", shadow.registered);
        }
    }

    /// I3 on screen: every frame carries the address bar's origin, and a popup only shows
    /// over uncovered content of its own generation.
    fn check_screen(&self) {
        for ((target, role), shown) in &self.on_screen {
            if let Some(shadow) = self.targets.get(target) {
                assert_eq!(shown.origin, shadow.origin, "I3: {role:?} of another origin on screen");
                if *role == Role::Popup {
                    assert!(!shadow.covered, "I3: a popup over a covered tab");
                    let content = self.on_screen.get(&(*target, Role::Content));
                    assert!(
                        content.is_some_and(|c| c.generation == shown.generation),
                        "I3: popup of generation {:?} over content {:?}",
                        shown.generation,
                        content.map(|c| c.generation)
                    );
                }
            }
        }
    }

    fn retire(&mut self, index: usize) {
        let (target, shown) = self.retiring.remove(index);
        let mut actions = Vec::new();
        self.rx.retired(target, shown.frame_id, &mut actions);
        self.check(actions);
    }

    fn apply(&mut self, op: &Op) {
        match op.clone() {
            Op::Bind { identity } => {
                let id = self.next_target;
                let identity = identity as u32 + 1;
                if self.rx.bind_target(id, identity, (1, 1), 1).is_ok() {
                    assert!(
                        self.identity.is_none_or(|bound| bound == identity),
                        "I2: a second identity bound to one host"
                    );
                    self.identity = Some(identity);
                    self.next_target += 1;
                    let shadow = Shadow { identity, committed: (1, 1), origin: 1, covered: true, ..Shadow::default() };
                    self.targets.insert(id, shadow);
                } else if !self.failed && self.targets.len() < Limits::default().max_targets {
                    // One identity per channel (I2): only another identity is refused.
                    assert!(
                        self.identity.is_some_and(|bound| bound != identity),
                        "bind of identity {identity} refused"
                    );
                }
            }
            Op::Commit { target, same_origin } => {
                let id = self.target(target);
                let Some(shadow) = self.targets.get(&id) else {
                    return;
                };
                let generation = (shadow.committed.0 + 1, shadow.committed.1 + 1);
                let origin = if same_origin {
                    shadow.origin
                } else {
                    self.origins += 1;
                    self.origins
                };
                let mut actions = Vec::new();
                if self.rx.commit(id, generation, origin, &mut actions).is_ok() {
                    let shadow = self.targets.get_mut(&id).unwrap();
                    shadow.committed = generation;
                    shadow.origin = origin;
                    shadow.painted = false;
                    assert!(matches!(actions.first(), Some(Action::Navigate { .. })), "a commit starts with Navigate");
                    self.check(actions);
                    // Nothing of an older generation stays on screen, whatever the origin,
                    // and the tab is covered.
                    for ((t, role), shown) in &self.on_screen {
                        assert!(
                            *t != id || shown.generation == generation,
                            "{role:?} of an old document stayed on screen (same origin: {same_origin})"
                        );
                    }
                    assert!(self.targets[&id].covered, "a commit left the tab uncovered");
                } else {
                    assert!(self.failed);
                }
            }
            Op::Close { target } => {
                let id = self.target(target);
                let mut actions = Vec::new();
                self.rx.close_target(id, &mut actions);
                self.check(actions);
                self.forget(id);
            }
            Op::Config { target, wrong_size } => {
                let id = self.target(target);
                let Some(shadow) = self.targets.get(&id) else {
                    return;
                };
                let config = TargetConfig {
                    target: id,
                    config_seq: shadow.config_seq + 1,
                    logical_width: if wrong_size { LOGICAL + 1 } else { LOGICAL },
                    logical_height: LOGICAL,
                    scale_120: 120,
                    color: ColorSpace::Srgb,
                    flags: CONFIG_VISIBLE | CONFIG_FOCUSED,
                    frame_rate: 120,
                };
                if let Ok(actions) = self.rx.note_config(&config) {
                    self.targets.get_mut(&id).unwrap().config_seq += 1;
                    self.check(actions);
                }
            }
            Op::Input { target } => {
                let id = self.target(target);
                let Some(shadow) = self.targets.get(&id) else {
                    return;
                };
                if let Ok(Some(document)) = self.rx.note_input(id, shadow.input_sent + 1, self.now) {
                    let shadow = self.targets.get_mut(&id).unwrap();
                    assert!(!shadow.covered, "input reached a covered tab");
                    assert_eq!(document, shadow.committed.0, "input stamped with another document");
                    shadow.input_sent += 1;
                }
            }
            Op::Displayed { target, popup } => {
                let id = self.target(target);
                let role = if popup { Role::Popup } else { Role::Content };
                let Some(shown) = self.on_screen.get(&(id, role)).copied() else {
                    return;
                };
                let mut actions = Vec::new();
                self.rx.displayed(id, role, shown.frame_id, &mut actions);
                self.check(actions);
            }
            Op::Retire { pick } => {
                if !self.retiring.is_empty() {
                    let index = pick as usize % self.retiring.len();
                    self.retire(index);
                }
            }
            Op::Signal { pick } => {
                if !self.fences.is_empty() {
                    let (target, frame_id) = self.fences.remove(pick as usize % self.fences.len());
                    let mut actions = Vec::new();
                    self.rx.fence_signalled(target, frame_id, &mut actions);
                    self.check(actions);
                }
            }
            Op::Tick { advance_ms } => {
                self.now += advance_ms as u64 * 1_000_000;
                let mut actions = Vec::new();
                if self.rx.tick(self.now, &mut actions).is_err() {
                    self.failed = true;
                    assert!(actions.is_empty());
                }
                self.check(actions);
            }
            Op::Add { target, buffer, role, key, short, dmabuf } => {
                let id = self.target(target);
                let role = [Role::Content, Role::Popup, Role::Cursor][(role as usize - 1) % 3];
                let side = if role == Role::Cursor { 32 } else { LOGICAL };
                let mut planes = [Plane::default(); MAX_PLANES];
                planes[0] = Plane { offset: 0, stride: side * 4 };
                let total = (side * 4 * side) as u64;
                let dmabuf = dmabuf && role != Role::Cursor;
                let mut buffer_id = buffer as u32;
                if let Some(shadow) = self.targets.get(&id) {
                    if !RAW.contains(&buffer) {
                        let limit = match role {
                            Role::Content => Limits::default().content_buffers,
                            Role::Popup => Limits::default().popup_buffers,
                            Role::Cursor => Limits::default().cursor_buffers,
                        };
                        if shadow.registered.values().filter(|(r, _)| *r == role).count() >= limit {
                            return;
                        }
                        match (1..9).find(|b| !shadow.registered.contains_key(b)) {
                            Some(free) => buffer_id = free,
                            None => return,
                        }
                    }
                }
                let add = BufferAdd {
                    target: id,
                    total_bytes: total,
                    modifier: MODIFIER_LINEAR,
                    buffer_id,
                    width: side,
                    height: side,
                    fourcc: FOURCC_ARGB8888,
                    role,
                    storage: if dmabuf { Storage::DmaBuf } else { Storage::Shm },
                    plane_count: 1,
                    color: ColorSpace::Srgb,
                    alpha: AlphaMode::Premultiplied,
                    planes,
                };
                // key 0: the same kernel object as an existing buffer (aliasing).
                let key = match self.keys.keys().next() {
                    Some(existing) if key == 0 => *existing,
                    _ => HandleKey(2, id << 16 | buffer_id as u64 | (self.frame_id << 24)),
                };
                let mut facts = HandleFacts::new(key, if short { total - 1 } else { total });
                facts.descriptors = dmabuf as u32;
                let aliased = self.keys.contains_key(&key);
                let (result, actions) = self.host(Msg::BufferAdd(add), HOST, Some(facts), false);
                if result.is_ok() && !self.failed {
                    assert!(!short, "accepted a handle smaller than its buffer");
                    assert!(!aliased, "I2: accepted a kernel object registered twice");
                    if let Some(shadow) = self.targets.get_mut(&id) {
                        if !actions.iter().any(|a| matches!(a, Action::DropBuffer { .. })) {
                            shadow.registered.insert(buffer_id, (role, key));
                            self.keys.insert(key, (id, buffer_id));
                        }
                    }
                }
                self.check(actions);
            }
            Op::Remove { target, buffer } => {
                let id = self.target(target);
                let buffer_id = match self.free_buffer(id, None, buffer) {
                    Some(free) => free,
                    None if RAW.contains(&buffer) || !self.targets.contains_key(&id) => buffer as u32,
                    None => return,
                };
                let (_, actions) =
                    self.host(Msg::BufferRemove(BufferRemove { target: id, buffer_id }), HOST, None, false);
                self.check(actions);
            }
            Op::Frame { target, buffer, identity_ok, gen_delta, skew, config_delta, popup, input, reuse_id, tick } => {
                let id = self.target(target);
                let role = if popup { Role::Popup } else { Role::Content };
                // An honest host paints only after its first TARGET_CONFIG.
                if !RAW.contains(&buffer) && self.targets.get(&id).is_some_and(|s| s.config_seq == 0) {
                    return;
                }
                let buffer_id = match self.free_buffer(id, Some(role), buffer) {
                    Some(free) => free,
                    None if RAW.contains(&buffer) || !self.targets.contains_key(&id) => buffer as u32,
                    None => return,
                };
                let (identity, committed, config_seq, input_sent, last_tick) = match self.targets.get(&id) {
                    Some(s) => (s.identity, s.committed, s.config_seq, s.input_sent, s.last_tick),
                    None => (1, (1, 1), 1, 0, 0),
                };
                // Mostly a fresh tick; sometimes none, or the last one again.
                let begin_frame_seq = match tick {
                    0 => 0,
                    1 => last_tick,
                    _ => match self.rx.begin_frame(id, self.now, 8_333_333) {
                        Ok(Some(begin)) => {
                            if let Some(shadow) = self.targets.get_mut(&id) {
                                shadow.last_tick = begin.sequence;
                            }
                            begin.sequence
                        }
                        _ => last_tick,
                    },
                };
                let generation = (
                    (committed.0 as i64 + gen_delta as i64).max(0) as u64,
                    (committed.1 as i64 + gen_delta as i64 + if skew { 1 } else { 0 }).max(0) as u64,
                );
                if !reuse_id {
                    self.frame_id += 1;
                }
                let frame_id = self.frame_id.max(1);
                let frame = Frame {
                    target: id,
                    frame_id,
                    document_generation: generation.0,
                    navigation_generation: generation.1,
                    begin_frame_seq,
                    input_seq: if input == 249 {
                        input_sent + 1
                    } else {
                        input_sent.saturating_sub((input % 3) as u64)
                    },
                    paint_time_ns: self.now,
                    send_time_ns: self.now,
                    identity: if identity_ok { identity } else { identity + 1 },
                    buffer_id,
                    config_seq: (config_seq as i64 + config_delta as i64).max(0) as u32,
                    role,
                    flags: 0,
                    content_width: LOGICAL,
                    content_height: LOGICAL,
                    logical_width: LOGICAL,
                    logical_height: LOGICAL,
                    scale_120: 120,
                    popup_x: 0,
                    popup_y: 0,
                    damage: vec![],
                };
                let was_failed = self.failed;
                let bound = self.targets.contains_key(&id);
                let (result, actions) = self.host(Msg::Frame(frame), HOST, None, false);
                if !was_failed && bound && !identity_ok && result.is_ok() {
                    panic!("I2: a frame claiming another identity was accepted");
                }
                if result == Ok(Disposition::Accepted) {
                    match self.targets.get_mut(&id) {
                        Some(shadow) => {
                            shadow.outstanding.insert(frame_id);
                            shadow.busy.insert(frame_id, buffer_id);
                        }
                        None => {
                            // Closed tab: must be released in the same call.
                            assert!(
                                actions
                                    .iter()
                                    .any(|a| matches!(a, Action::Release { frame_id: f, .. } if *f == frame_id)),
                                "frame for a closed tab not released at once"
                            );
                            assert!(self.released.insert(frame_id));
                            let rest: Vec<Action> = actions
                                .into_iter()
                                .filter(|a| !matches!(a, Action::Release { frame_id: f, .. } if *f == frame_id))
                                .collect();
                            self.check(rest);
                            return;
                        }
                    }
                }
                self.check(actions);
            }
            Op::Hide { target } => {
                let id = self.target(target);
                let (_, actions) =
                    self.host(Msg::SurfaceHide(SurfaceHide { target: id, role: Role::Popup }), HOST, None, false);
                self.check(actions);
            }
            Op::Heartbeat => {
                self.heartbeat += 1;
                let beat = Msg::Heartbeat(Heartbeat { sequence: self.heartbeat, host_time_ns: self.now });
                let (_, actions) = self.host(beat, HOST, None, false);
                self.check(actions);
            }
            Op::Cursor { target, buffer } => {
                let id = self.target(target);
                let committed = self.targets.get(&id).map(|s| s.committed.0).unwrap_or(1);
                let buffer_id = match buffer {
                    0 | 249 => buffer as u32,
                    _ => self.free_buffer(id, Some(Role::Cursor), buffer).unwrap_or(0),
                };
                let cursor = Cursor {
                    target: id,
                    document_generation: committed,
                    buffer_id,
                    kind: 5,
                    hotspot_x: 0,
                    hotspot_y: 0,
                    width: if buffer_id == 0 { 0 } else { 32 },
                    height: if buffer_id == 0 { 0 } else { 32 },
                    scale_120: 120,
                };
                let (_, actions) = self.host(Msg::Cursor(cursor), HOST, None, false);
                self.check(actions);
            }
            Op::TextInput { target, doc, password, bad_input } => {
                let id = self.target(target);
                let (committed, sent) = self.targets.get(&id).map(|s| (s.committed.0, s.input_sent)).unwrap_or((1, 0));
                let document_generation = (committed + doc as u64).saturating_sub(1);
                let text = TextInput {
                    target: id,
                    document_generation,
                    input_seq: if bad_input { sent + 1 } else { sent },
                    caret: Rect { x: (document_generation % 32) as i32, y: 0, width: 1, height: 1 },
                    mode: if password { TextMode::Password } else { TextMode::Text },
                    composing: false,
                };
                let (_, actions) = self.host(Msg::TextInput(text), HOST, None, false);
                self.check(actions);
            }
            Op::Ack { target, seq } => {
                let id = self.target(target);
                let (acked, sent) = self.targets.get(&id).map(|s| (s.input_acked, s.input_sent)).unwrap_or((0, 0));
                let input_seq = if seq == 59 { sent + 1 } else { (acked + (seq % 3) as u64).min(sent) };
                if input_seq == 0 || (seq != 59 && input_seq <= acked) {
                    return;
                }
                let ack = Msg::InputAck(InputAck { target: id, input_seq, verdict: Verdict::NotConsumed });
                let (result, actions) = self.host(ack, HOST, None, false);
                if result == Ok(Disposition::Accepted) {
                    if let Some(shadow) = self.targets.get_mut(&id) {
                        assert!(input_seq <= shadow.input_sent && input_seq > shadow.input_acked);
                        shadow.input_acked = input_seq;
                    }
                }
                self.check(actions);
            }
            Op::WrongSender { target } => {
                // A third party (any same-user process can find a Mach service name).
                let id = self.target(target);
                let beat = Msg::BufferRemove(BufferRemove { target: id, buffer_id: 1 });
                let before = self.failed;
                let (result, actions) = self.host(beat, HOST + 1, None, false);
                if !before {
                    assert_eq!(result, Ok(Disposition::Ignored("wrong_sender")));
                    assert!(actions.is_empty());
                }
            }
            Op::FirstPaint { target, stale } => {
                let id = self.target(target);
                let Some(shadow) = self.targets.get(&id) else {
                    return;
                };
                let committed = shadow.committed;
                let generation = if stale { (committed.0 - 1, committed.1 - 1) } else { committed };
                let mut actions = Vec::new();
                let result = self.rx.first_paint(id, generation, &mut actions);
                if self.failed {
                    assert!(result.is_err() && actions.is_empty(), "a failed channel took first_paint");
                } else {
                    assert_eq!(result, Ok(()));
                    if !stale {
                        self.targets.get_mut(&id).unwrap().painted = true;
                    }
                    self.check(actions);
                }
            }
            Op::SameDocument { target, foreign } => {
                let id = self.target(target);
                let Some(shadow) = self.targets.get(&id) else {
                    return;
                };
                let origin = if foreign { self.origins + 1 } else { shadow.origin };
                let result = self.rx.same_document(id, shadow.committed, origin);
                if !self.failed {
                    assert_eq!(result, Ok(!foreign), "I3: a same-document address of another origin");
                }
            }
            Op::BadSeq => {
                let before = self.failed;
                self.heartbeat += 1;
                let beat = Msg::Heartbeat(Heartbeat { sequence: self.heartbeat, host_time_ns: self.now });
                let (result, _) = self.host(beat, HOST, None, true);
                if !before {
                    assert_eq!(result, Err(Failure("bad_seq")));
                }
            }
        }
        self.sync_failed();
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4000))]

    #[test]
    fn receiver_invariants(seeded in prop::bool::weighted(0.9), ops in prop::collection::vec(op(), 1..300)) {
        let mut world = World::new();
        if seeded {
            world.seed();
        }
        for op in &ops {
            world.apply(op);
        }
        // Closing every tab (the compositor finishing its reads) releases every accepted
        // frame and drops every buffer, failed channel or not.
        let ids: Vec<u64> = world.targets.keys().copied().collect();
        for id in ids {
            world.apply(&Op::Close { target: (id - 1) as u8 });
        }
        while !world.retiring.is_empty() {
            world.retire(0);
        }
        prop_assert_eq!(world.rx.buffer_count(), 0);
        prop_assert_eq!(world.rx.registered_bytes(), 0);
        prop_assert_eq!(world.rx.registered_descriptors(), 0);
    }
}

/// Reachability of the random cases (fixed seed): how many reach a Present and how many
/// end in a failure. Guards against a model that passes because nothing happens.
#[test]
fn random_cases_reach_present() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::{RngAlgorithm, TestRng, TestRunner};
    let mut runner =
        TestRunner::new_with_rng(ProptestConfig::default(), TestRng::from_seed(RngAlgorithm::ChaCha, &[0x5e; 32]));
    let strategy = (prop::bool::weighted(0.9), prop::collection::vec(op(), 1..300));
    let (mut cases, mut presenting, mut presents, mut failed, mut operations) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut releases = 0u64;
    let mut uncovers = 0u64;
    let mut reasons = BTreeMap::new();
    for _ in 0..1000 {
        let (seeded, ops) = strategy.new_tree(&mut runner).unwrap().current();
        let mut world = World::new();
        if seeded {
            world.seed();
        }
        for op in &ops {
            world.apply(op);
        }
        cases += 1;
        operations += ops.len() as u64;
        presents += world.presented;
        releases += world.released.len() as u64;
        uncovers += world.uncovered;
        presenting += (world.presented > 0) as u64;
        failed += world.failed as u64;
        if let Some(reason) = world.rx.failure() {
            *reasons.entry(reason.0).or_insert(0u64) += 1;
        }
    }
    println!("{{\"failure_reasons\":{reasons:?}}}");
    println!(
        "{{\"model_reachability\":{{\"cases\":{cases},\"operations\":{operations},\"cases_with_present\":{presenting},\"presents\":{presents},\"releases\":{releases},\"uncovers\":{uncovers},\"cases_failed\":{failed}}}}}"
    );
    assert!(presenting * 2 >= cases, "only {presenting} of {cases} random cases presented a frame");
    assert!(uncovers * 4 >= cases, "only {uncovers} uncovers in {cases} random cases");
}

/// The happy path presents frames at all (guards against a vacuous model).
#[test]
fn happy_path_presents() {
    let mut world = World::new();
    world.apply(&Op::Bind { identity: 0 });
    world.apply(&Op::Config { target: 0, wrong_size: false });
    world.apply(&Op::Add { target: 0, buffer: 1, role: 1, key: 1, short: false, dmabuf: false });
    world.apply(&Op::Add { target: 0, buffer: 2, role: 1, key: 2, short: false, dmabuf: false });
    let frame = |buffer: u8, gen_delta: i8| Op::Frame {
        target: 0,
        buffer,
        identity_ok: true,
        gen_delta,
        skew: false,
        config_delta: 0,
        popup: false,
        input: 2,
        reuse_id: false,
        tick: 2,
    };
    for round in 0..10u8 {
        world.apply(&frame(1 + round % 2, 0));
        world.apply(&Op::Displayed { target: 0, popup: false });
        // The compositor finishes with the frame it replaced: its buffer comes back.
        world.apply(&Op::Retire { pick: 0 });
    }
    assert!(!world.failed);
    assert_eq!(world.presented, 10);
    assert_eq!(world.released.len(), 9, "every replaced frame was released after it retired");
    // A frame painted for the next navigation is held, then shown with the new origin.
    world.apply(&frame(1, 1));
    assert_eq!(world.presented, 10);
    world.apply(&Op::Commit { target: 0, same_origin: false });
    assert_eq!(world.presented, 11);
    assert!(!world.failed);
}
