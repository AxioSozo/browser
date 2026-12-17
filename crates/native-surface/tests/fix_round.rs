//! Fix round (native/explore/surface-v2-fix): one test per fixed behaviour that the
//! security review's reproducers and the property model do not already pin down.
//! Platform-neutral; the transport-specific fixes are tested in mach_handles.rs,
//! fd_handles.rs and the security_review_* files.

use std::sync::Arc;

use native_surface::cap::CpuCap;
use native_surface::outbox::{Attempt, Outbox};
use native_surface::state::*;
use native_surface::wire::*;
use std::result::Result;

const TOKEN: [u8; 32] = [4; 32];
const HOST: u32 = 99;
const T: u64 = 1;
const ID: u32 = 3;
const SIDE: u32 = 64;
const ORIGIN_A: OriginId = 10;
const ORIGIN_B: OriginId = 20;
const START: u64 = 1_000_000_000;

/// A receiver plus a host that sends through the real codec. The test plays the
/// compositor itself (it decides when frames are displayed and retired).
struct Rig {
    rx: Receiver,
    seq: u64,
    frame_id: u64,
    now: u64,
}

fn connect(rx: &mut Receiver, caps: u64, now: u64) -> Vec<Action> {
    let msg = Msg::Connect(Connect {
        token: TOKEN,
        host_pid: HOST,
        version_major: VERSION_MAJOR,
        version_minor: 0,
        capabilities: caps,
    });
    let mut out = Vec::new();
    rx.on_message(&decode(encode(1, &msg).unwrap().as_bytes()).unwrap(), HOST, None, now, &mut out).unwrap();
    out
}

fn config(seq: u32, flags: u8) -> TargetConfig {
    TargetConfig {
        target: T,
        config_seq: seq,
        logical_width: SIDE,
        logical_height: SIDE,
        scale_120: 120,
        color: ColorSpace::Srgb,
        flags,
        frame_rate: 120,
    }
}

fn add(buffer_id: u32, role: Role, storage: Storage) -> BufferAdd {
    let side = if role == Role::Cursor { 32 } else { SIDE };
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[0] = Plane { offset: 0, stride: side * 4 };
    BufferAdd {
        target: T,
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
    fn with_caps(shell_caps: u64) -> Rig {
        let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, shell_caps).spawned_at(START);
        connect(&mut rx, CAPS_MASK, START);
        let mut rig = Rig { rx, seq: 1, frame_id: 0, now: START };
        rig.rx.bind_target(T, ID, (1, 1), ORIGIN_A).unwrap();
        // The rig's host is honest: it reports first_paint with the bind and with every
        // commit, so the first frame of each document lifts the cover (tests/cover.rs).
        rig.rx.first_paint(T, (1, 1), &mut Vec::new()).unwrap();
        rig.rx.note_config(&config(1, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap();
        rig
    }

    /// Content buffers 1, 2, 3 (shm), popup 4, 5, cursor 6, content 7 (dma-buf).
    fn new() -> Rig {
        let mut rig = Rig::with_caps(CAPS_MASK);
        for (id, role, storage) in [
            (1, Role::Content, Storage::Shm),
            (2, Role::Content, Storage::Shm),
            (3, Role::Content, Storage::Shm),
            (4, Role::Popup, Storage::Shm),
            (5, Role::Popup, Storage::Shm),
            (6, Role::Cursor, Storage::Shm),
            (7, Role::Content, Storage::DmaBuf),
        ] {
            rig.add(add(id, role, storage), id as u64).unwrap();
        }
        rig
    }

    fn host(&mut self, msg: Msg, facts: Option<HandleFacts>) -> Result<Vec<Action>, Failure> {
        let envelope = decode(encode(self.seq + 1, &msg).unwrap().as_bytes()).unwrap();
        let mut out = Vec::new();
        self.rx.on_message(&envelope, HOST, facts, self.now, &mut out)?;
        self.seq += 1;
        Ok(out)
    }

    fn add(&mut self, add: BufferAdd, key: u64) -> Result<Vec<Action>, Failure> {
        let mut facts = HandleFacts::new(HandleKey(2, key), add.total_bytes);
        facts.descriptors = (add.storage == Storage::DmaBuf) as u32;
        self.host(Msg::BufferAdd(add), Some(facts))
    }

    fn frame_msg(&mut self, buffer_id: u32, role: Role, generation: Generation, config_seq: u32) -> Msg {
        let tick = self.rx.begin_frame(T, self.now, 8_333_333).unwrap().map_or(0, |b| b.sequence);
        self.frame_id += 1;
        Msg::Frame(Frame {
            target: T,
            frame_id: self.frame_id,
            document_generation: generation.0,
            navigation_generation: generation.1,
            begin_frame_seq: tick,
            input_seq: 0,
            paint_time_ns: self.now,
            send_time_ns: self.now,
            identity: ID,
            buffer_id,
            config_seq,
            role,
            flags: 0,
            content_width: SIDE,
            content_height: SIDE,
            logical_width: SIDE,
            logical_height: SIDE,
            scale_120: 120,
            popup_x: if role == Role::Popup { 5 } else { 0 },
            popup_y: if role == Role::Popup { 5 } else { 0 },
            damage: vec![],
        })
    }

    fn frame(&mut self, buffer_id: u32, role: Role, generation: Generation) -> Result<Vec<Action>, Failure> {
        let msg = self.frame_msg(buffer_id, role, generation, 1);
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
        assert!(out.is_empty(), "displayed() is not a release point");
    }
}

fn presents(actions: &[Action]) -> Vec<u64> {
    actions
        .iter()
        .filter_map(|a| if let Action::Present { frame_id, .. } = a { Some(*frame_id) } else { None })
        .collect()
}

fn releases(actions: &[Action]) -> Vec<u64> {
    actions
        .iter()
        .filter_map(|a| if let Action::Release { frame_id, .. } = a { Some(*frame_id) } else { None })
        .collect()
}

fn drops(actions: &[Action]) -> Vec<u32> {
    actions
        .iter()
        .filter_map(|a| if let Action::DropBuffer { buffer_id, .. } = a { Some(*buffer_id) } else { None })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Astra: buffer lifetime (release only after the compositor's last read)

/// Delayed display: replacing a frame, or the compositor showing it late, never releases
/// it; only the compositor's retirement does.
#[test]
fn release_waits_for_the_compositor_to_finish_reading() {
    let mut rig = Rig::new();
    let first = rig.frame(1, Role::Content, (1, 1)).unwrap();
    assert_eq!(presents(&first), vec![1]);
    let second = rig.frame(2, Role::Content, (1, 1)).unwrap();
    assert_eq!(presents(&second), vec![2]);
    assert!(releases(&second).is_empty(), "frame 1 released when frame 2 was submitted");
    // The compositor displays frame 2 a whole refresh later; still nothing comes back.
    rig.display(Role::Content, 2);
    // A host that reuses buffer 1 before RELEASE breaks the protocol.
    assert_eq!(rig.frame(1, Role::Content, (1, 1)), Err(Failure("buffer_in_flight")));
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.frame(2, Role::Content, (1, 1)).unwrap();
    assert_eq!(releases(&rig.retire(1)), vec![1]);
    assert!(rig.retire(1).is_empty(), "retiring twice releases once");
    assert_eq!(presents(&rig.frame(1, Role::Content, (1, 1)).unwrap()), vec![3]);
}

/// A popup of a document that is no longer current is released at once, never shown.
#[test]
fn a_stale_popup_is_released_unseen() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.commit((2, 2), ORIGIN_B);
    let late = rig.frame(4, Role::Popup, (1, 1)).unwrap();
    assert!(presents(&late).is_empty());
    assert_eq!(releases(&late), vec![2]);
}

/// Resize: frames painted for the previous config keep the tab live (no freeze); a frame
/// older than the one on screen, or for a config the shell forgot, is released unseen.
#[test]
fn a_resize_keeps_frames_flowing_and_drops_late_ones() {
    let mut rig = Rig::new();
    rig.rx.note_config(&config(2, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap();
    let old = rig.frame_msg(1, Role::Content, (1, 1), 1);
    assert_eq!(presents(&rig.host(old, None).unwrap()), vec![1], "a frame for the previous size is shown");
    let new = rig.frame_msg(2, Role::Content, (1, 1), 2);
    let shown = rig.host(new, None).unwrap();
    assert_eq!(presents(&shown), vec![2]);
    assert!(
        matches!(
            shown.iter().find(|a| matches!(a, Action::Present { .. })),
            Some(Action::Present { damage: Damage::Full, .. })
        ),
        "a config change repaints everything"
    );
    let late = rig.frame_msg(3, Role::Content, (1, 1), 1);
    let late = rig.host(late, None).unwrap();
    assert!(presents(&late).is_empty(), "a frame older than the screen went back on screen");
    assert_eq!(releases(&late), vec![3]);
    for seq in 3..=12 {
        rig.rx.note_config(&config(seq, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap();
    }
    rig.retire(1);
    let forgotten = rig.frame_msg(1, Role::Content, (1, 1), 2);
    assert_eq!(releases(&rig.host(forgotten, None).unwrap()), vec![4], "config 2 is no longer remembered");
}

/// Close: frames on screen leave the screen at once, but their buffers are dropped (and
/// the frames released) only when the compositor retires them.
#[test]
fn closing_a_tab_drops_buffers_after_their_last_read() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.frame(4, Role::Popup, (1, 1)).unwrap();
    let mut out = Vec::new();
    rig.rx.close_target(T, &mut out);
    let removed: Vec<u64> = out
        .iter()
        .filter_map(|a| if let Action::Remove { frame_id, .. } = a { Some(*frame_id) } else { None })
        .collect();
    assert_eq!(removed, vec![1, 2]);
    let mut dropped = drops(&out);
    dropped.sort();
    assert_eq!(dropped, vec![2, 3, 5, 6, 7], "buffers nobody reads go at once");
    assert!(releases(&out).is_empty());
    let retired = rig.retire(1);
    assert_eq!((releases(&retired), drops(&retired)), (vec![1], vec![1]));
    let retired = rig.retire(2);
    assert_eq!((releases(&retired), drops(&retired)), (vec![2], vec![4]));
    assert_eq!((rig.rx.buffer_count(), rig.rx.registered_bytes()), (0, 0));
    // Messages for the closed tab are tolerated, never fatal.
    assert!(rig.host(Msg::BufferRemove(BufferRemove { target: T, buffer_id: 1 }), None).is_ok());
}

/// Crash: after the channel failed nothing goes to the host; buffers off screen are
/// dropped at once, the frozen frame stays readable until the compositor lets go of it.
#[test]
fn a_failed_channel_keeps_only_the_frozen_frame() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.frame(2, Role::Content, (1, 1)).unwrap();
    assert_eq!(rig.rx.transport_failed("host_died"), Failure("host_died"));
    let mut out = Vec::new();
    rig.rx.teardown(&mut out);
    let mut dropped = drops(&out);
    dropped.sort();
    assert_eq!(dropped, vec![3, 4, 5, 6, 7]);
    let retired = rig.retire(1);
    assert!(releases(&retired).is_empty(), "a failed channel still sends RELEASE");
    assert_eq!(drops(&retired), vec![1]);
    let retired = rig.retire(2);
    assert_eq!(drops(&retired), vec![2]);
    assert_eq!(rig.rx.buffer_count(), 0);
    assert_eq!(rig.rx.begin_frame(T, rig.now, 8_333_333), Err(Failure("host_died")));
}

// ---------------------------------------------------------------------------------------
// F2: commit as one UI transaction, popups, repaint

#[test]
fn a_cross_origin_commit_is_one_transaction() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.frame(4, Role::Popup, (1, 1)).unwrap();
    rig.host(
        Msg::Cursor(Cursor {
            target: T,
            document_generation: 1,
            buffer_id: 0,
            kind: 3,
            hotspot_x: 0,
            hotspot_y: 0,
            width: 0,
            height: 0,
            scale_120: 120,
        }),
        None,
    )
    .unwrap();
    let out = rig.commit((2, 2), ORIGIN_B);
    assert_eq!(out[0], Action::Navigate { target: T, generation: (2, 2), origin: ORIGIN_B });
    assert!(out.contains(&Action::Remove { target: T, role: Role::Popup, frame_id: 2 }));
    assert!(out.contains(&Action::Remove { target: T, role: Role::Content, frame_id: 1 }));
    assert!(out.contains(&Action::ResetCursor { target: T }));
    assert_eq!(out.last(), Some(&Action::RequestRepaint { target: T }), "no frame of the new document yet");
    let tick = rig.rx.begin_frame(T, rig.now, 8_333_333).unwrap().unwrap();
    assert_eq!(tick.flags & BEGIN_FRAME_REPAINT, BEGIN_FRAME_REPAINT);
}

/// Contract §16: a same-origin commit covers like any other (before the cover, it kept the
/// old content until the new document's first frame; tests/cover.rs has the rest).
#[test]
fn a_same_origin_commit_covers_like_any_other() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.frame(4, Role::Popup, (1, 1)).unwrap();
    let out = rig.commit((2, 2), ORIGIN_A);
    assert_eq!(out[0], Action::Navigate { target: T, generation: (2, 2), origin: ORIGIN_A });
    assert!(out.contains(&Action::Remove { target: T, role: Role::Popup, frame_id: 2 }));
    assert!(out.contains(&Action::Remove { target: T, role: Role::Content, frame_id: 1 }));
    assert_eq!(rig.rx.covered(T), Some(true));
    // The new document's popup waits for its content (this rig reports first_paint with
    // the commit), then both show in the transaction that lifts the cover.
    assert!(presents(&rig.frame(5, Role::Popup, (2, 2)).unwrap()).is_empty());
    let out = rig.frame(2, Role::Content, (2, 2)).unwrap();
    assert_eq!(presents(&out), vec![4, 3]);
    assert!(out.contains(&Action::Uncover { target: T, generation: (2, 2) }));
}

#[test]
fn a_popup_is_clipped_to_its_tab() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    let out = rig.frame(4, Role::Popup, (1, 1)).unwrap();
    let Some(Action::Present { clip, popup_position, .. }) = out.first() else { panic!("{out:?}") };
    assert_eq!((*clip, *popup_position), (Rect { x: 0, y: 0, width: SIDE as i32, height: SIDE as i32 }, (5, 5)));
}

// ---------------------------------------------------------------------------------------
// F3: fences never block, and have a deadline

#[test]
fn a_dmabuf_frame_waits_for_its_fences_with_a_deadline() {
    let mut rig = Rig::new();
    let out = rig.frame(7, Role::Content, (1, 1)).unwrap();
    assert!(presents(&out).is_empty());
    let Some(Action::AwaitFence { frame_id, deadline_ns, .. }) = out.first().cloned() else { panic!("{out:?}") };
    assert_eq!(deadline_ns, rig.now + Limits::default().fence_timeout_ns);
    let mut shown = Vec::new();
    rig.rx.fence_signalled(T, frame_id, &mut shown);
    assert_eq!(presents(&shown), vec![frame_id]);

    let mut rig = Rig::new();
    rig.frame(7, Role::Content, (1, 1)).unwrap();
    let mut out = Vec::new();
    assert!(rig.rx.tick(rig.now + 50_000_000, &mut out).is_ok());
    assert_eq!(rig.rx.tick(rig.now + 101_000_000, &mut out), Err(Failure("fence_timeout")));
}

// ---------------------------------------------------------------------------------------
// F4: budgets

#[test]
fn the_budget_charges_real_sizes_and_descriptors() {
    let mut rig = Rig::with_caps(CAPS_MASK);
    let small = add(1, Role::Content, Storage::Shm);
    // Allocator rounding is fine; a much larger object is not.
    let rounded = HandleFacts::new(HandleKey(2, 1), small.total_bytes + 16 * 1024);
    assert!(rig.host(Msg::BufferAdd(small.clone()), Some(rounded)).is_ok());
    assert_eq!(rig.rx.registered_bytes(), small.total_bytes + 16 * 1024);
    let mut rig = Rig::with_caps(CAPS_MASK);
    let huge = HandleFacts::new(HandleKey(2, 1), 1 << 30);
    assert_eq!(rig.host(Msg::BufferAdd(small), Some(huge)), Err(Failure("handle_too_large")));

    let limits = Limits { max_channel_descriptors: 2, ..Limits::default() };
    let mut rx = Receiver::new(limits, TOKEN, HOST, CAPS_MASK);
    connect(&mut rx, CAPS_MASK, 0);
    rx.bind_target(T, ID, (1, 1), ORIGIN_A).unwrap();
    let mut rig = Rig { rx, seq: 1, frame_id: 0, now: 0 };
    assert!(rig.add(add(1, Role::Content, Storage::DmaBuf), 1).is_ok());
    assert!(rig.add(add(2, Role::Content, Storage::DmaBuf), 2).is_ok());
    assert_eq!(rig.add(add(3, Role::Content, Storage::DmaBuf), 3), Err(Failure("descriptor_budget")));
}

/// Every channel reserves its budget from one process ledger: a host that exhausts its
/// own budget fails only its own channel; a channel that does not fit is refused when it
/// opens; target ids are unique across channels and never reused.
#[test]
fn channels_share_one_ledger_without_sharing_budgets() {
    let limits = Limits { max_channel_descriptors: 2, ..Limits::default() };
    let per_channel = limits.channel_descriptors();
    let ledger = Ledger::new(limits.max_channel_bytes * 2, per_channel * 2);
    let mut a = Receiver::open(&ledger, limits, TOKEN, HOST, CAPS_MASK).unwrap();
    let mut b = Receiver::open(&ledger, limits, TOKEN, HOST + 1, CAPS_MASK).unwrap();
    assert_eq!(
        Receiver::open(&ledger, limits, TOKEN, HOST + 2, CAPS_MASK).err(),
        Some(Failure("shell_budget_exhausted"))
    );
    a.bind_target(1, 1, (1, 1), ORIGIN_A).unwrap();
    assert_eq!(b.bind_target(1, 2, (1, 1), ORIGIN_A), Err(Failure("shell_reused_target_id")));
    b.bind_target(2, 2, (1, 1), ORIGIN_A).unwrap();
    let mut out = Vec::new();
    a.close_target(1, &mut out);
    assert_eq!(a.bind_target(1, 1, (1, 1), ORIGIN_A), Err(Failure("shell_reused_target_id")), "ids are never reused");
    drop(a);
    assert!(Receiver::open(&ledger, limits, TOKEN, HOST + 2, CAPS_MASK).is_ok(), "a closed channel returns its budget");
    assert_eq!(ledger.free(), (limits.max_channel_bytes, per_channel));
    drop(b);
    let _ = Arc::strong_count(&ledger);
}

// ---------------------------------------------------------------------------------------
// F5: flooding and pacing

#[test]
fn identical_cursor_and_text_input_states_cost_nothing() {
    let mut rig = Rig::new();
    let cursor = Msg::Cursor(Cursor {
        target: T,
        document_generation: 1,
        buffer_id: 0,
        kind: 2,
        hotspot_x: 0,
        hotspot_y: 0,
        width: 0,
        height: 0,
        scale_120: 120,
    });
    assert_eq!(rig.host(cursor.clone(), None).unwrap().len(), 1);
    assert_eq!(rig.host(cursor, None).unwrap().len(), 0);
    let text = Msg::TextInput(TextInput {
        target: T,
        document_generation: 1,
        input_seq: 0,
        caret: Rect { x: 1, y: 1, width: 2, height: 10 },
        mode: TextMode::Text,
        composing: false,
    });
    assert_eq!(rig.host(text.clone(), None).unwrap().len(), 1);
    assert_eq!(rig.host(text, None).unwrap().len(), 0);
}

#[test]
fn a_self_paced_host_stays_within_the_frame_rate() {
    let mut rig = Rig::with_caps(CAPS_MASK & !CAP_EXTERNAL_BEGIN_FRAME);
    rig.add(add(1, Role::Content, Storage::Shm), 1).unwrap();
    rig.add(add(2, Role::Content, Storage::Shm), 2).unwrap();
    assert_eq!(rig.rx.begin_frame(T, rig.now, 8_333_333), Ok(None), "no ticks without EXTERNAL_BEGIN_FRAME");
    let mut result = Ok(());
    // The burst is at least the role's ring (V4), so one frame more than that fails.
    let limits = Limits::default();
    for index in 0..limits.frame_burst.max(limits.content_buffers as u32) + 1 {
        let out = rig.frame(1 + index % 2, Role::Content, (1, 1));
        let Ok(out) = out else {
            result = out.map(|_| ());
            break;
        };
        if let Some(previous) = presents(&out).first().copied().filter(|id| *id > 1) {
            rig.retire(previous - 1);
        }
    }
    assert_eq!(result, Err(Failure("frame_rate")), "a burst above the config's frame rate");
}

#[test]
fn a_frame_answers_each_tick_once() {
    let mut rig = Rig::new();
    let msg = rig.frame_msg(1, Role::Content, (1, 1), 1);
    let Msg::Frame(mut frame) = msg.clone() else { unreachable!() };
    rig.host(msg, None).unwrap();
    frame.frame_id += 1;
    frame.buffer_id = 2;
    assert_eq!(rig.host(Msg::Frame(frame), None), Err(Failure("tick_answered_twice")));
}

#[test]
fn a_host_message_flood_is_fatal() {
    let mut rig = Rig::new();
    let mut result = Ok(());
    for sequence in 1..=10_000u64 {
        if let Err(failure) = rig.host(Msg::Heartbeat(Heartbeat { sequence, host_time_ns: 0 }), None) {
            result = Err(failure);
            assert!(sequence <= Limits::default().message_burst as u64 + 1);
            break;
        }
    }
    assert_eq!(result, Err(Failure("flood")));
}

#[test]
fn the_cpu_cap_bounds_work_per_period() {
    let (period, budget) = (8_000_000, 500_000);
    let mut cap = CpuCap::new(period, budget, 0, 0);
    assert_eq!(cap.charge(100_000, 400_000), None);
    assert_eq!(cap.charge(200_000, 500_000), Some(period), "budget spent: sleep to the next period");
    // The next period starts with a fresh budget.
    assert_eq!(cap.charge(period + 10, 700_000), None);
    assert_eq!(cap.charge(period + 20, 1_000_000), Some(2 * period));
    assert_eq!(cap.throttled, 2);
    assert!((cap.share() - 0.0625).abs() < 1e-9);
}

// ---------------------------------------------------------------------------------------
// Astra: receiver lifecycle (capabilities, sequence and ownership across failed sends)

#[test]
fn capabilities_are_enforced_both_ways() {
    let mut rig = Rig::with_caps(CAPS_MASK & !(CAP_POPUP_SURFACES | CAP_CUSTOM_CURSOR | CAP_ACQUIRE_FENCES));
    assert_eq!(rig.rx.agreed_capabilities() & CAP_RELEASE_FENCES, 0, "the shell has no GPU reader to fence");
    assert_eq!(rig.add(add(4, Role::Popup, Storage::Shm), 4), Err(Failure("capability_not_agreed")));
    let mut rig = Rig::with_caps(CAPS_MASK & !CAP_CUSTOM_CURSOR);
    assert_eq!(rig.add(add(6, Role::Cursor, Storage::Shm), 6), Err(Failure("capability_not_agreed")));
    let mut rig = Rig::with_caps(CAPS_MASK & !CAP_ACQUIRE_FENCES);
    rig.add(add(1, Role::Content, Storage::Shm), 1).unwrap();
    let Msg::Frame(mut frame) = rig.frame_msg(1, Role::Content, (1, 1), 1) else { unreachable!() };
    frame.flags = FRAME_ACQUIRE_FENCE;
    assert_eq!(rig.host(Msg::Frame(frame), None), Err(Failure("capability_not_agreed")));

    // The host side checks the shell too.
    let connected = |caps: u64, minor: u16| Envelope {
        seq: 1,
        msg: Msg::Connected(Connected { version_major: VERSION_MAJOR, version_minor: minor, capabilities: caps }),
    };
    let mut host = Producer::new(CAP_IME);
    assert_eq!(host.on_message(&connected(CAP_DRAG, 0)), Err("capability_not_offered"));
    let mut host = Producer::new(CAP_IME);
    assert_eq!(host.on_message(&connected(0, VERSION_MINOR + 1)), Err("bad_version"));
    let mut host = Producer::new(CAPS_MASK);
    host.on_message(&connected(CAP_IME, 0)).unwrap();
    let tick = |seq: u64, sequence: u64, flags: u32| Envelope {
        seq,
        msg: Msg::BeginFrame(BeginFrame { target: T, sequence, frame_time_ns: 0, interval_ns: 8_333_333, flags }),
    };
    host.targets.insert(T, ProducerTarget::default());
    assert_eq!(host.on_message(&tick(2, 1, BEGIN_FRAME_REPAINT)), Ok(()), "a repaint tick is always allowed");
    assert!(host.targets[&T].repaint);
    assert_eq!(host.on_message(&tick(3, 2, 0)), Err("capability_not_agreed"));
    // (A host fails its channel on any error; the refused tick still used seq 3.)
    let release =
        Envelope { seq: 4, msg: Msg::Release(Release { target: T, frame_id: 1, buffer_id: 1, flags: RELEASE_FENCE }) };
    assert_eq!(host.on_message(&release), Err("capability_not_agreed"));
}

#[test]
fn the_outbox_keeps_order_and_sequence_across_full_sends() {
    let mut outbox = Outbox::new(3);
    let mut sent: Vec<(u64, Kind)> = Vec::new();
    let mut full = true;
    let beat = |sequence| Msg::Heartbeat(Heartbeat { sequence, host_time_ns: 0 });
    let tick = |sequence, flags| {
        Msg::BeginFrame(BeginFrame { target: T, sequence, frame_time_ns: 0, interval_ns: 8_333_333, flags })
    };
    let mut attempt = |seq: u64, msg: &Msg, full: bool| {
        if full {
            Attempt::Full
        } else {
            sent.push((seq, msg.kind()));
            Attempt::Sent
        }
    };
    outbox.push(beat(1), |s, m| attempt(s, m, full)).unwrap();
    outbox.push(tick(1, BEGIN_FRAME_REPAINT), |s, m| attempt(s, m, full)).unwrap();
    outbox.push(tick(2, 0), |s, m| attempt(s, m, full)).unwrap();
    assert_eq!(
        (outbox.queued(), outbox.coalesced, outbox.last_seq()),
        (2, 1, 0),
        "the newer tick replaced the waiting one"
    );
    full = false;
    outbox.flush(|s, m| attempt(s, m, full)).unwrap();
    assert_eq!(sent, vec![(1, Kind::Heartbeat), (2, Kind::BeginFrame)], "in order, sequence numbers without gaps");
    let mut overflow = Outbox::new(2);
    let mut result = Ok(());
    for sequence in 1..=3 {
        result = overflow.push(beat(sequence), |_, _| Attempt::Full);
    }
    assert_eq!(result, Err(Failure("host_not_draining")));
    assert_eq!(Outbox::new(1).push(beat(1), |_, _| Attempt::Failed("host_port_dead")), Err(Failure("host_port_dead")));
}

/// F11: sequence numbers are u64 and the receiver never accepts a wrap or a restart.
#[test]
fn sequence_numbers_never_wrap_or_restart() {
    let envelope =
        decode(encode(u64::MAX, &Msg::Heartbeat(Heartbeat { sequence: 1, host_time_ns: 0 })).unwrap().as_bytes())
            .unwrap();
    assert_eq!(envelope.seq, u64::MAX, "the header carries 64 bits");
    let beat = Msg::Heartbeat(Heartbeat { sequence: 1, host_time_ns: 0 });
    assert_eq!(encode(0, &beat).err(), Some(WireError("bad_seq")), "0 is never a sequence number");
    // After CONNECT (seq 1) only seq 2 is accepted: no gap, no replay.
    let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK);
    connect(&mut rx, CAPS_MASK, 0);
    let mut out = Vec::new();
    let replay = decode(encode(1, &beat).unwrap().as_bytes()).unwrap();
    assert_eq!(rx.on_message(&replay, HOST, None, 0, &mut out), Err(Failure("bad_seq")));
}

#[test]
fn the_connect_deadline_counts_from_spawn() {
    let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(START);
    let mut out = Vec::new();
    assert!(rx.tick(START + 4_000_000_000, &mut out).is_ok());
    assert_eq!(rx.tick(START + 5_000_000_001, &mut out), Err(Failure("connect_timeout")));
}

// ---------------------------------------------------------------------------------------
// F7: input gating, acks, secure input; F6: cursor and caret confined to the tab

#[test]
fn input_waits_for_the_committed_document_on_screen() {
    let mut rig = Rig::new();
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(None), "nothing displayed yet");
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.display(Role::Content, 1);
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(Some(1)));
    rig.commit((2, 2), ORIGIN_B);
    assert_eq!(rig.rx.note_input(T, 2, rig.now), Ok(None), "the screen still shows the old document");
    rig.frame(2, Role::Content, (2, 2)).unwrap();
    rig.display(Role::Content, 2);
    assert_eq!(rig.rx.note_input(T, 2, rig.now), Ok(Some(2)));
}

#[test]
fn a_late_or_unfocused_ack_gets_no_shortcut_fallback() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.display(Role::Content, 1);
    let ack = |input_seq| Msg::InputAck(InputAck { target: T, input_seq, verdict: Verdict::NotConsumed });
    let fallback = |out: Vec<Action>| match out.as_slice() {
        [Action::InputVerdict { fallback, .. }] => *fallback,
        other => panic!("{other:?}"),
    };
    rig.rx.note_input(T, 1, rig.now).unwrap();
    rig.now += 100_000_000;
    assert!(fallback(rig.host(ack(1), None).unwrap()), "an ack within the window");
    rig.rx.note_input(T, 2, rig.now).unwrap();
    rig.now += 600_000_000;
    assert!(!fallback(rig.host(ack(2), None).unwrap()), "an ack after 600 ms");
    rig.rx.note_input(T, 3, rig.now).unwrap();
    rig.rx.note_config(&config(2, CONFIG_VISIBLE)).unwrap();
    assert!(!fallback(rig.host(ack(3), None).unwrap()), "the tab lost focus");
    assert_eq!(rig.host(ack(3), None), Err(Failure("bad_input_ack")), "one ack per input, in order");
}

#[test]
fn secure_input_ends_with_focus_commit_and_app_switch() {
    let password = |caret: Rect| {
        Msg::TextInput(TextInput {
            target: T,
            document_generation: 1,
            input_seq: 0,
            caret,
            mode: TextMode::Password,
            composing: false,
        })
    };
    let caret = Rect { x: 2, y: 2, width: 1, height: 12 };
    let mut rig = Rig::new();
    let out = rig.host(password(caret), None).unwrap();
    assert!(out.contains(&Action::SecureInput { target: T, enabled: true }));
    assert!(rig
        .rx
        .note_config(&config(2, CONFIG_VISIBLE))
        .unwrap()
        .contains(&Action::SecureInput { target: T, enabled: false }));

    let mut rig = Rig::new();
    rig.host(password(caret), None).unwrap();
    assert!(rig.commit((2, 2), ORIGIN_B).contains(&Action::SecureInput { target: T, enabled: false }));

    let mut rig = Rig::new();
    rig.host(password(caret), None).unwrap();
    let mut out = Vec::new();
    rig.rx.set_app_active(false, &mut out);
    assert_eq!(out, vec![Action::SecureInput { target: T, enabled: false }]);

    // A caret outside the tab is clamped to it.
    let mut rig = Rig::new();
    let out = rig.host(password(Rect { x: -500, y: 10, width: 4000, height: 9000 }), None).unwrap();
    let Some(Action::TextInput { caret, .. }) = out.iter().find(|a| matches!(a, Action::TextInput { .. })) else {
        panic!("{out:?}")
    };
    assert_eq!(*caret, Rect { x: 0, y: 10, width: SIDE as i32, height: SIDE as i32 - 10 });
}

#[test]
fn a_custom_cursor_reports_its_size_for_clipping() {
    let mut rig = Rig::new();
    let cursor = Msg::Cursor(Cursor {
        target: T,
        document_generation: 1,
        buffer_id: 6,
        kind: 0,
        hotspot_x: 3,
        hotspot_y: 4,
        width: 20,
        height: 24,
        scale_120: 120,
    });
    let out = rig.host(cursor, None).unwrap();
    assert_eq!(
        out,
        vec![Action::SetCursor { target: T, kind: 0, buffer_id: 6, hotspot: (3, 4), size: (20, 24), scale_120: 120 }]
    );
    let outside = Msg::Cursor(Cursor {
        target: T,
        document_generation: 1,
        buffer_id: 6,
        kind: 0,
        hotspot_x: 20,
        hotspot_y: 0,
        width: 20,
        height: 24,
        scale_120: 120,
    });
    // The page chose the hotspot: the tab ends, the host stays up (contract §7.4, §10).
    let out = rig.host(outside, None).unwrap();
    assert_eq!(out[0], Action::EndTarget { target: T, reason: "bad_hotspot" });
    assert!(rig.rx.failure().is_none());
}

// ---------------------------------------------------------------------------------------
// F10: one identity per channel, fixed at spawn

#[test]
fn the_identity_is_fixed_at_spawn() {
    let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).for_identity(7);
    assert_eq!(rx.bind_target(1, 8, (1, 1), ORIGIN_A), Err(Failure("shell_identity_mismatch")));
    assert!(rx.bind_target(1, 7, (1, 1), ORIGIN_A).is_ok());
}
