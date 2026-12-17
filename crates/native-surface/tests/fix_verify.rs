//! Verification review of the surface-v2 fix round
//! (docs/native/reviews/surface-v2-fix-verify.md): one variation per high finding that the
//! fix round's own tests do not cover, at the state-machine level.
//!
//! The tests with a V-number (`v1_` … `v5_`) FAILED at e91676885 and were `#[ignore]`d:
//! each states a property the contract promises and reproduces the gap named in its doc
//! comment. Fix round 2 (`native/explore/surface-v2-fix2`) fixed the five gaps and
//! un-ignored them. The other tests record variations that already held.

use native_surface::state::*;
use native_surface::wire::*;
use std::result::Result;

const TOKEN: [u8; 32] = [6; 32];
const HOST: u32 = 4242;
const T: u64 = 1;
const ID: u32 = 3;
const SIDE: u32 = 64;
const ORIGIN_A: OriginId = 10;
const ORIGIN_B: OriginId = 20;
const START: u64 = 1_000_000_000;
const FRAME_NS: u64 = 8_333_333;

struct Rig {
    rx: Receiver,
    seq: u64,
    frame_id: u64,
    now: u64,
}

fn config(target: u64, seq: u32, flags: u8) -> TargetConfig {
    TargetConfig {
        target,
        config_seq: seq,
        logical_width: SIDE,
        logical_height: SIDE,
        scale_120: 120,
        color: ColorSpace::Srgb,
        flags,
        frame_rate: 120,
    }
}

fn add(target: u64, buffer_id: u32, role: Role, storage: Storage) -> BufferAdd {
    let side = if role == Role::Cursor { 32 } else { SIDE };
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[0] = Plane { offset: 0, stride: side * 4 };
    BufferAdd {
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
    }
}

impl Rig {
    /// Connected, target T bound to ORIGIN_A at (1, 1), visible and focused, no buffers.
    fn bare(shell_caps: u64) -> Rig {
        let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, shell_caps).spawned_at(START);
        let connect = Msg::Connect(Connect {
            token: TOKEN,
            host_pid: HOST,
            version_major: VERSION_MAJOR,
            version_minor: 0,
            capabilities: CAPS_MASK,
        });
        let mut out = Vec::new();
        rx.on_message(&decode(encode(1, &connect).unwrap().as_bytes()).unwrap(), HOST, None, START, &mut out).unwrap();
        rx.bind_target(T, ID, (1, 1), ORIGIN_A).unwrap();
        // The rig's host is honest: it reports first_paint with the bind and with every
        // commit, so the first frame of each document lifts the cover (tests/cover.rs).
        rx.first_paint(T, (1, 1), &mut out).unwrap();
        rx.note_config(&config(T, 1, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap();
        Rig { rx, seq: 1, frame_id: 0, now: START }
    }

    /// Content buffers 1..=4 (shm), popup 7, 8 (shm) and popup 10 (dma-buf). Tests add the
    /// dma-buf content buffers 9 and 11 themselves (six content buffers is the limit).
    fn new() -> Rig {
        let mut rig = Rig::bare(CAPS_MASK);
        rig.register(&[1, 2, 3, 4], Role::Content, Storage::Shm);
        rig.register(&[7, 8], Role::Popup, Storage::Shm);
        rig.register(&[10], Role::Popup, Storage::DmaBuf);
        rig
    }

    fn register(&mut self, ids: &[u32], role: Role, storage: Storage) {
        for id in ids {
            let add = add(T, *id, role, storage);
            let mut facts = HandleFacts::new(HandleKey(2, *id as u64), add.total_bytes);
            facts.descriptors = (storage == Storage::DmaBuf) as u32;
            self.host(Msg::BufferAdd(add), Some(facts)).unwrap();
        }
    }

    fn host(&mut self, msg: Msg, facts: Option<HandleFacts>) -> Result<Vec<Action>, Failure> {
        let envelope = decode(encode(self.seq + 1, &msg).unwrap().as_bytes()).unwrap();
        let mut out = Vec::new();
        self.rx.on_message(&envelope, HOST, facts, self.now, &mut out)?;
        self.seq += 1;
        Ok(out)
    }

    fn frame_on(&mut self, target: u64, buffer_id: u32, role: Role, generation: Generation, tick: u64) -> Msg {
        self.frame_id += 1;
        Msg::Frame(Frame {
            target,
            frame_id: self.frame_id,
            document_generation: generation.0,
            navigation_generation: generation.1,
            begin_frame_seq: tick,
            input_seq: 0,
            paint_time_ns: self.now,
            send_time_ns: self.now,
            identity: ID,
            buffer_id,
            config_seq: 1,
            role,
            flags: 0,
            content_width: SIDE,
            content_height: SIDE,
            logical_width: SIDE,
            logical_height: SIDE,
            scale_120: 120,
            popup_x: 0,
            popup_y: 0,
            damage: vec![],
        })
    }

    /// A frame answering a tick the shell issues now (0 when the host paces itself).
    fn frame(&mut self, buffer_id: u32, role: Role, generation: Generation) -> Result<Vec<Action>, Failure> {
        let tick = self.rx.begin_frame(T, self.now, FRAME_NS as u32).unwrap().map_or(0, |b| b.sequence);
        let msg = self.frame_on(T, buffer_id, role, generation, tick);
        self.host(msg, None)
    }

    fn commit(&mut self, generation: Generation, origin: OriginId) -> Vec<Action> {
        let mut out = Vec::new();
        self.rx.commit(T, generation, origin, &mut out).unwrap();
        self.rx.first_paint(T, generation, &mut out).unwrap();
        out
    }

    fn retire(&mut self, frame_id: u64) -> Vec<Action> {
        let mut out = Vec::new();
        self.rx.retired(T, frame_id, &mut out);
        out
    }

    fn display(&mut self, role: Role, frame_id: u64) {
        let mut out = Vec::new();
        self.rx.displayed(T, role, frame_id, &mut out);
    }
}

fn presents(actions: &[Action]) -> Vec<(Role, u64, OriginId)> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Present { role, frame_id, origin, .. } => Some((*role, *frame_id, *origin)),
            _ => None,
        })
        .collect()
}

fn releases(actions: &[Action]) -> Vec<u64> {
    actions
        .iter()
        .filter_map(|a| if let Action::Release { frame_id, .. } = a { Some(*frame_id) } else { None })
        .collect()
}

fn removes(actions: &[Action]) -> Vec<u64> {
    actions
        .iter()
        .filter_map(|a| if let Action::Remove { frame_id, .. } = a { Some(*frame_id) } else { None })
        .collect()
}

// ---------------------------------------------------------------------------------------
// F2 (I3 after a commit): variations that hold

/// A frame of the next document that waits for its fences when the commit arrives is not
/// lost and is never shown before the commit; an old document's waiting frame goes back.
#[test]
fn v_f2_fenced_frames_follow_the_commit() {
    let mut rig = Rig::new();
    rig.register(&[9], Role::Content, Storage::DmaBuf);
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    // The new document's first frame (dma-buf) arrives before the commit and waits.
    let early = rig.frame(9, Role::Content, (2, 2)).unwrap();
    assert!(presents(&early).is_empty());
    let commit = rig.commit((2, 2), ORIGIN_B);
    assert_eq!(removes(&commit), vec![1], "the old document leaves the screen");
    assert!(presents(&commit).is_empty(), "a frame whose fences are pending was shown");
    assert!(!commit.contains(&Action::RequestRepaint { target: T }), "a frame of the new document is on its way");
    let mut shown = Vec::new();
    rig.rx.fence_signalled(T, 2, &mut shown);
    assert_eq!(presents(&shown), vec![(Role::Content, 2, ORIGIN_B)]);

    // The other way round: the old document's frame is still waiting at the commit.
    let mut rig = Rig::new();
    rig.register(&[9], Role::Content, Storage::DmaBuf);
    rig.frame(9, Role::Content, (1, 1)).unwrap();
    let commit = rig.commit((2, 2), ORIGIN_B);
    assert_eq!(releases(&commit), vec![1]);
    let mut late = Vec::new();
    rig.rx.fence_signalled(T, 1, &mut late);
    assert!(late.is_empty(), "a released frame came back when its fence signalled: {late:?}");
}

/// A fence signalling for a popup of the new document, with no content of that document
/// on screen, does not show the popup; it appears with its content.
#[test]
fn v_f2_a_fenced_popup_still_waits_for_its_content() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.commit((2, 2), ORIGIN_B);
    rig.frame(10, Role::Popup, (2, 2)).unwrap();
    let mut out = Vec::new();
    rig.rx.fence_signalled(T, 2, &mut out);
    assert!(presents(&out).is_empty(), "popup of the new document shown over a placeholder: {out:?}");
    let shown = rig.frame(2, Role::Content, (2, 2)).unwrap();
    assert_eq!(presents(&shown), vec![(Role::Content, 3, ORIGIN_B), (Role::Popup, 2, ORIGIN_B)]);
}

/// A same-origin commit removes the old pixels like any other (contract §16; it used to
/// keep them until the next cross-origin commit), and the late `displayed` of an old frame
/// never opens the input gate for the new document.
#[test]
fn v_f2_a_same_origin_commit_removes_the_old_content() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    let same = rig.commit((2, 2), ORIGIN_A);
    assert_eq!(removes(&same), vec![1]);
    rig.display(Role::Content, 1);
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(None), "input reached a document the user cannot see");
    let cross = rig.commit((3, 3), ORIGIN_B);
    assert!(removes(&cross).is_empty(), "nothing left to remove");
    rig.display(Role::Content, 1);
    assert_eq!(rig.rx.note_input(T, 2, rig.now), Ok(None));
}

// ---------------------------------------------------------------------------------------
// F2 / F7 (input follows the screen): a variation that FAILS

/// V1. A compositor with one refresh of latency reports `displayed(n)` after the receiver
/// already presented frame n+1 (the normal case for a page that animates from its first
/// frame: a video, a spinner). The user sees the committed document, so input must open.
#[test]
fn v1_input_opens_when_the_compositor_lags_one_frame() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.display(Role::Content, 1);
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(Some(1)));
    rig.commit((2, 2), ORIGIN_B);
    rig.retire(1);
    // The new document animates: frame n+1 is presented before the compositor reports
    // frame n on screen; each frame is retired when its successor is on screen.
    let mut input_seq = 1;
    let mut delivered = 0;
    let mut previous: Option<u64> = None;
    for step in 0..240u32 {
        rig.now += FRAME_NS;
        let buffer = 1 + step % 4;
        let out = rig.frame(buffer, Role::Content, (2, 2)).unwrap();
        let shown = presents(&out)[0].1;
        if let Some(older) = previous.replace(shown) {
            rig.display(Role::Content, older);
            if older > 2 {
                rig.retire(older - 1);
            }
        }
        input_seq += 1;
        if rig.rx.note_input(T, input_seq, rig.now) != Ok(None) {
            delivered += 1;
        }
    }
    assert!(delivered > 0, "2 s of frames of the committed document on screen and no input was ever let through");
}

// ---------------------------------------------------------------------------------------
// Astra, buffer lifetime: variations that hold

/// A frame taken off screen (SURFACE_HIDE, commit) is still read by the compositor until
/// it retires it: the host may neither repaint nor remove that buffer.
#[test]
fn v_lifetime_a_removed_frame_stays_in_flight_until_retired() {
    for attempt in ["frame", "remove"] {
        let mut rig = Rig::new();
        rig.frame(1, Role::Content, (1, 1)).unwrap();
        rig.frame(7, Role::Popup, (1, 1)).unwrap();
        let hidden = rig.host(Msg::SurfaceHide(SurfaceHide { target: T, role: Role::Popup }), None).unwrap();
        assert_eq!((removes(&hidden), releases(&hidden)), (vec![2], vec![]));
        let result = match attempt {
            "frame" => rig.frame(7, Role::Popup, (1, 1)).map(|_| ()),
            _ => rig.host(Msg::BufferRemove(BufferRemove { target: T, buffer_id: 7 }), None).map(|_| ()),
        };
        let expected = if attempt == "frame" { "buffer_in_flight" } else { "remove_in_flight" };
        assert_eq!(result, Err(Failure(expected)));
    }
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    let commit = rig.commit((2, 2), ORIGIN_B);
    assert_eq!((removes(&commit), releases(&commit)), (vec![1], vec![]));
    // The host answers the repaint request on another buffer; buffer 1 comes back later.
    assert_eq!(presents(&rig.frame(2, Role::Content, (2, 2)).unwrap()), vec![(Role::Content, 2, ORIGIN_B)]);
    assert_eq!(releases(&rig.retire(1)), vec![1]);
    assert!(rig.frame(1, Role::Content, (2, 2)).is_ok());
}

/// A failed channel whose embedder closes tabs without calling `teardown` first still
/// drops each buffer exactly once, after the compositor's last read, and sends nothing.
#[test]
fn v_lifetime_close_after_failure_without_teardown() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.frame(2, Role::Content, (3, 3)).unwrap(); // held for a commit that never comes
    rig.rx.transport_failed("host_died");
    let mut out = Vec::new();
    rig.rx.close_target(T, &mut out);
    assert!(releases(&out).is_empty(), "RELEASE after the channel failed");
    let dropped_at_close = out.iter().filter(|a| matches!(a, Action::DropBuffer { .. })).count();
    assert_eq!(dropped_at_close, 6, "every buffer the compositor does not read goes at once: {out:?}");
    assert_eq!(rig.rx.buffer_count(), 1);
    let retired = rig.retire(1);
    assert_eq!(retired, vec![Action::DropBuffer { target: T, buffer_id: 1 }]);
    assert!(rig.retire(1).is_empty());
    assert_eq!((rig.rx.buffer_count(), rig.rx.registered_bytes(), rig.rx.registered_descriptors()), (0, 0, 0));
}

// ---------------------------------------------------------------------------------------
// F3 (fence deadline): a variation that FAILS

/// V2. Contract 7.5: "A fence that has not signalled 100 ms after its frame arrived fails
/// the channel. A GPU job of 5 s in a host therefore ends that host." A host that sends
/// a new dma-buf frame every 50 ms, none of whose fences ever signals, must hit that
/// deadline.
#[test]
fn v2_the_fence_deadline_survives_newer_frames() {
    let mut rig = Rig::new();
    rig.register(&[9, 11], Role::Content, Storage::DmaBuf);
    let mut failed = None;
    let mut superseded = 0;
    for step in 0..40u32 {
        let buffer = if step % 2 == 0 { 9 } else { 11 };
        match rig.frame(buffer, Role::Content, (1, 1)) {
            Ok(out) => superseded += releases(&out).len(),
            Err(failure) => {
                failed = Some(failure);
                break;
            }
        }
        rig.now += 50_000_000;
        let mut out = Vec::new();
        if let Err(failure) = rig.rx.tick(rig.now, &mut out) {
            failed = Some(failure);
            break;
        }
    }
    assert_eq!(
        failed,
        Some(Failure("fence_timeout")),
        "2 s of frames whose fences never signalled ({superseded} superseded and released unseen), no deadline"
    );
}

// ---------------------------------------------------------------------------------------
// F5 (message budgets): variations that FAIL

/// V3. Every host message needs a bound (review F5). FRAME is "bounded by ticks" and
/// INPUT_ACK "by inputs sent", but both are accepted without any check when they name a
/// target the shell has closed: any tab the user ever closed on this host.
#[test]
fn v3_messages_for_a_closed_target_are_budgeted() {
    for kind in ["frame", "input_ack"] {
        let mut rig = Rig::new();
        rig.rx.bind_target(2, ID, (1, 1), ORIGIN_A).unwrap();
        let mut out = Vec::new();
        rig.rx.close_target(2, &mut out);
        let mut accepted = 0u32;
        let mut shell_sends = 0usize;
        for _ in 0..100_000u32 {
            let msg = match kind {
                "frame" => rig.frame_on(2, 1, Role::Content, (1, 1), 999_999),
                _ => Msg::InputAck(InputAck { target: 2, input_seq: 77, verdict: Verdict::NotConsumed }),
            };
            match rig.host(msg, None) {
                Ok(actions) => {
                    accepted += 1;
                    shell_sends += releases(&actions).len();
                }
                Err(_) => break,
            }
        }
        assert!(
            accepted <= 4096,
            "{accepted} {kind} messages for a closed target accepted at one instant ({shell_sends} RELEASEs queued)"
        );
    }
}

/// V4. A host that paces itself at exactly the config's frame rate, with the six content
/// buffers the contract allows, is honest. When the shell's receive thread is late by five
/// refresh intervals (42 ms at 120 Hz), the queued frames arrive together.
#[test]
fn v4_a_self_paced_host_survives_a_late_shell() {
    let mut rig = Rig::bare(CAPS_MASK & !CAP_EXTERNAL_BEGIN_FRAME);
    rig.register(&[1, 2, 3, 4, 5, 6], Role::Content, Storage::Shm);
    // Steady state: one frame per interval, each retired when its successor is shown.
    for step in 0..120u32 {
        rig.now += FRAME_NS;
        let out = rig.frame(1 + step % 6, Role::Content, (1, 1)).expect("on-rate frames are accepted");
        let shown = presents(&out)[0].1;
        rig.display(Role::Content, shown);
        if shown > 1 {
            rig.retire(shown - 1);
        }
    }
    // The shell does not read for five intervals; the host keeps painting into its five
    // free buffers at the same rate. All five frames are then handled at one instant.
    rig.now += 5 * FRAME_NS;
    let mut result = Ok(());
    for step in 120..125u32 {
        if let Err(failure) = rig.frame(1 + step % 6, Role::Content, (1, 1)) {
            result = Err(failure);
            break;
        }
    }
    assert_eq!(result, Ok(()), "an on-rate host was failed because the shell read late");
}

/// V4b. Without ticks, content and popup frames of one target draw from one budget sized
/// for one role: a popup that repaints while the content animates (hover over a `<select>`
/// above a video) exceeds it. With ticks the rule is one frame per tick *per role*.
#[test]
fn v4b_a_self_paced_popup_does_not_spend_the_content_budget() {
    let mut rig = Rig::bare(CAPS_MASK & !CAP_EXTERNAL_BEGIN_FRAME);
    rig.register(&[1, 2, 3], Role::Content, Storage::Shm);
    rig.register(&[7, 8], Role::Popup, Storage::Shm);
    let mut result = Ok(());
    let mut last: [Option<u64>; 2] = [None, None];
    'run: for step in 0..120u32 {
        rig.now += FRAME_NS;
        for (slot, role, buffer) in [(0, Role::Content, 1 + step % 3), (1, Role::Popup, 7 + step % 2)] {
            match rig.frame(buffer, role, (1, 1)) {
                Ok(out) => {
                    let shown = presents(&out)[0].1;
                    if let Some(old) = last[slot].replace(shown) {
                        rig.retire(old);
                    }
                }
                Err(failure) => {
                    result = Err((failure, step));
                    break 'run;
                }
            }
        }
    }
    assert_eq!(result, Ok(()), "one content and one popup frame per refresh failed the channel");
}

// ---------------------------------------------------------------------------------------
// F4 (budgets): variations that hold, and what the ledger means in numbers

/// Bytes stay charged while the compositor reads a closed tab's buffer, so closing tabs
/// cannot be used to get past the channel budget.
#[test]
fn v_f4_closed_tabs_keep_their_charge_until_retired() {
    let limits = Limits { max_channel_bytes: 4 * (SIDE * SIDE * 4) as u64, ..Limits::default() };
    let mut rx = Receiver::new(limits, TOKEN, HOST, CAPS_MASK).spawned_at(START);
    let connect = Msg::Connect(Connect {
        token: TOKEN,
        host_pid: HOST,
        version_major: VERSION_MAJOR,
        version_minor: 0,
        capabilities: CAPS_MASK,
    });
    let mut out = Vec::new();
    rx.on_message(&decode(encode(1, &connect).unwrap().as_bytes()).unwrap(), HOST, None, START, &mut out).unwrap();
    rx.bind_target(T, ID, (1, 1), ORIGIN_A).unwrap();
    rx.bind_target(2, ID, (1, 1), ORIGIN_A).unwrap();
    rx.note_config(&config(T, 1, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap();
    let mut rig = Rig { rx, seq: 1, frame_id: 0, now: START };
    rig.register(&[1, 2, 3, 4], Role::Content, Storage::Shm);
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    let mut out = Vec::new();
    rig.rx.close_target(T, &mut out);
    let one = (SIDE * SIDE * 4) as u64;
    assert_eq!(rig.rx.registered_bytes(), one, "the buffer the compositor still reads stays charged");
    // Target 2 may now use what was freed, and no more.
    for (id, expected) in [(1u32, true), (2, true), (3, true), (4, false)] {
        let add = add(2, id, Role::Content, Storage::Shm);
        let facts = HandleFacts::new(HandleKey(2, 100 + id as u64), add.total_bytes);
        let result = rig.host(Msg::BufferAdd(add), Some(facts));
        assert_eq!(result.is_ok(), expected, "buffer {id}: {result:?}");
        if !expected {
            assert_eq!(result, Err(Failure("channel_budget")));
        }
    }
}

/// The ledger reserves a channel's whole byte budget when it opens (contract 6.2). With
/// the default 1 GiB per channel and one host per identity and engine (contract 16), the
/// process-wide budget must be (engines x identities) GiB or new hosts are refused: a
/// ledger sized to a 4 GiB machine admits four hosts, used or not. Recorded, not a defect
/// of the code: the contract names no process-wide number.
#[test]
fn v_f4_the_byte_ledger_admits_one_channel_per_reserved_gib() {
    let limits = Limits::default();
    let ledger = Ledger::new(4 << 30, 1 << 20);
    let mut open = Vec::new();
    while let Ok(rx) = Receiver::open(&ledger, limits, TOKEN, HOST, CAPS_MASK) {
        open.push(rx);
    }
    assert_eq!(open.len(), 4, "channels admitted by a 4 GiB process budget");
    assert_eq!(open.iter().map(|rx| rx.registered_bytes()).sum::<u64>(), 0, "none of them registered a byte");
}

// ---------------------------------------------------------------------------------------
// F7 (secure input): a variation that FAILS

/// V5. Contract 11: while the focused target's TEXT_INPUT mode is `password` and the app is
/// active, secure keyboard entry is on. The fix turns it off when the target loses focus;
/// when focus comes back to the same password field (the host has nothing new to report),
/// it must be on again, as it is after the app is re-activated.
#[test]
fn v5_secure_input_returns_with_focus() {
    let password = Msg::TextInput(TextInput {
        target: T,
        document_generation: 1,
        input_seq: 0,
        caret: Rect { x: 2, y: 2, width: 1, height: 12 },
        mode: TextMode::Password,
        composing: false,
    });
    // Control: app deactivation and re-activation restores it.
    let mut rig = Rig::new();
    rig.host(password.clone(), None).unwrap();
    let mut out = Vec::new();
    rig.rx.set_app_active(false, &mut out);
    rig.rx.set_app_active(true, &mut out);
    assert_eq!(out.last(), Some(&Action::SecureInput { target: T, enabled: true }));

    let mut rig = Rig::new();
    assert!(rig.host(password, None).unwrap().contains(&Action::SecureInput { target: T, enabled: true }));
    let blurred = rig.rx.note_config(&config(T, 2, CONFIG_VISIBLE)).unwrap();
    assert!(blurred.contains(&Action::SecureInput { target: T, enabled: false }));
    let focused = rig.rx.note_config(&config(T, 3, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap();
    assert!(
        focused.contains(&Action::SecureInput { target: T, enabled: true }),
        "the password field has focus again and secure keyboard entry stays off: {focused:?}"
    );
}

/// An ack for a key sent to the previous document gets no shortcut fallback, even inside
/// the 500 ms window and with focus (F7 variation that holds).
#[test]
fn v_f7_no_fallback_across_a_commit() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.display(Role::Content, 1);
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(Some(1)));
    rig.commit((2, 2), ORIGIN_A);
    rig.now += 1_000_000;
    let out =
        rig.host(Msg::InputAck(InputAck { target: T, input_seq: 1, verdict: Verdict::NotConsumed }), None).unwrap();
    assert_eq!(
        out,
        vec![Action::InputVerdict { target: T, input_seq: 1, verdict: Verdict::NotConsumed, fallback: false }]
    );
}
