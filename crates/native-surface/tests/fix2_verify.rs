//! Re-verification of fix round 2 (docs/native/reviews/surface-v2-fix2-verify.md): one
//! variation per item (V1-V5 and the new process-wide numbers) that the author's tests and
//! the first verification's tests do not cover, at the state-machine level.
//!
//! Tests marked `#[ignore]` FAIL at 5b2db62c2: each states a property the contract
//! promises and names the gap in its reason. Run them with
//! `cargo test -p native-surface --test fix2_verify -- --include-ignored`.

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
const MS: u64 = 1_000_000;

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
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[0] = Plane { offset: 0, stride: SIDE * 4 };
    BufferAdd {
        target,
        total_bytes: (SIDE * 4 * SIDE) as u64,
        modifier: MODIFIER_LINEAR,
        buffer_id,
        width: SIDE,
        height: SIDE,
        fourcc: FOURCC_ARGB8888,
        role,
        storage,
        plane_count: 1,
        color: ColorSpace::Srgb,
        alpha: AlphaMode::Premultiplied,
        planes,
    }
}

fn rect(n: i32) -> Rect {
    Rect { x: n, y: n, width: 1, height: 1 }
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

    /// Content buffers 1..=4 and popup 7, 8 (shm).
    fn new() -> Rig {
        let mut rig = Rig::bare(CAPS_MASK);
        rig.register(&[1, 2, 3, 4], Role::Content, Storage::Shm);
        rig.register(&[7, 8], Role::Popup, Storage::Shm);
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

    fn frame_msg(&mut self, buffer_id: u32, role: Role, generation: Generation, damage: Vec<Rect>) -> Msg {
        let tick = self.rx.begin_frame(T, self.now, FRAME_NS as u32).unwrap().map_or(0, |b| b.sequence);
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
            damage,
        })
    }

    fn frame(&mut self, buffer_id: u32, role: Role, generation: Generation) -> Result<Vec<Action>, Failure> {
        let msg = self.frame_msg(buffer_id, role, generation, vec![]);
        self.host(msg, None)
    }

    fn damaged(&mut self, buffer_id: u32, generation: Generation, n: i32) -> Vec<Action> {
        let msg = self.frame_msg(buffer_id, Role::Content, generation, vec![rect(n)]);
        self.host(msg, None).unwrap()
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

    fn display(&mut self, frame_id: u64) {
        let mut out = Vec::new();
        self.rx.displayed(T, Role::Content, frame_id, &mut out);
    }

    fn tick(&mut self) -> Result<(), Failure> {
        let mut out = Vec::new();
        self.rx.tick(self.now, &mut out)
    }
}

fn presents(actions: &[Action]) -> Vec<u64> {
    actions
        .iter()
        .filter_map(|a| if let Action::Present { frame_id, .. } = a { Some(*frame_id) } else { None })
        .collect()
}

fn damage_of(actions: &[Action]) -> Damage {
    actions
        .iter()
        .find_map(|a| if let Action::Present { damage, .. } = a { Some(damage.clone()) } else { None })
        .expect("a Present")
}

fn releases(actions: &[Action]) -> Vec<u64> {
    actions
        .iter()
        .filter_map(|a| if let Action::Release { frame_id, .. } = a { Some(*frame_id) } else { None })
        .collect()
}

fn secure(actions: &[Action]) -> Vec<bool> {
    actions
        .iter()
        .filter_map(|a| if let Action::SecureInput { enabled, .. } = a { Some(*enabled) } else { None })
        .collect()
}

fn password(generation: u64, mode: TextMode) -> Msg {
    Msg::TextInput(TextInput {
        target: T,
        document_generation: generation,
        input_seq: 0,
        caret: Rect { x: 2, y: 2, width: 1, height: 12 },
        mode,
        composing: false,
    })
}

// ---------------------------------------------------------------------------------------
// V1: input follows the screen with a lagging compositor

/// The compositor is three refreshes behind and never displays one of the frames (it
/// retires it unseen). The late report of the first frame of the committed document opens
/// input, and the next Present carries exactly the damage of the frames presented after
/// the displayed one, the skipped frame's included.
#[test]
fn v1_three_frames_of_lag_and_a_skipped_frame() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap(); // frame 1
    rig.display(1);
    rig.commit((2, 2), ORIGIN_B);
    rig.retire(1);
    // Frames 2..=5 of the new document, presented before any report.
    for (buffer, n) in [(1, 2), (2, 3), (3, 4), (4, 5)] {
        assert_eq!(presents(&rig.damaged(buffer, (2, 2), n)), vec![n as u64]);
    }
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(None), "nothing of the new document is reported on screen yet");
    rig.retire(3); // skipped by the compositor: never displayed
    rig.display(2);
    assert_eq!(rig.rx.note_input(T, 2, rig.now), Ok(Some(2)), "frame 2 of the committed document is on screen");
    // Frame 6 reuses the skipped frame's buffer. Damage since frame 2: frames 3, 4, 5, 6.
    let shown = rig.damaged(2, (2, 2), 6);
    assert_eq!(damage_of(&shown), Damage::Rects(vec![rect(3), rect(4), rect(5), rect(6)]));
    rig.display(5);
    rig.retire(2);
    rig.retire(4);
    let shown = rig.damaged(1, (2, 2), 7);
    assert_eq!(damage_of(&shown), Damage::Rects(vec![rect(6), rect(7)]));
    // A report that arrives out of order for an already retired frame changes nothing.
    rig.display(4);
    let shown = rig.damaged(3, (2, 2), 8);
    assert_eq!(damage_of(&shown), Damage::Rects(vec![rect(6), rect(7), rect(8)]));
}

/// Contract 7.2: "Only a frame presented and not yet retired can be reported." A
/// compositor adapter that reports `retired(n)` before `displayed(n)` for every frame
/// therefore never opens input (it fails closed). Recorded so the M1 adapter keeps the
/// order; this is the V1 symptom again if it does not.
#[test]
fn v1_a_report_for_a_retired_frame_does_not_open_input() {
    let mut rig = Rig::new();
    rig.frame(1, Role::Content, (1, 1)).unwrap();
    rig.frame(2, Role::Content, (1, 1)).unwrap();
    rig.retire(1);
    rig.display(1);
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(None));
    rig.display(2);
    assert_eq!(rig.rx.note_input(T, 2, rig.now), Ok(Some(1)));
}

// ---------------------------------------------------------------------------------------
// V2: the fence deadline belongs to the run

/// The run's deadline survives a commit that keeps the waiting frame and a newer frame
/// that replaces it; AwaitFence reports the run's deadline, not the frame's. A run that
/// ends because its fence signalled gives the next frame a fresh deadline (an honest GPU
/// that needs 90 ms per frame is not failed).
#[test]
fn v2_the_run_deadline_survives_a_commit_and_ends_with_a_signal() {
    let deadline_of = |actions: &[Action]| {
        actions
            .iter()
            .find_map(|a| if let Action::AwaitFence { deadline_ns, .. } = a { Some(*deadline_ns) } else { None })
            .expect("AwaitFence")
    };
    let mut rig = Rig::new();
    rig.register(&[9, 11], Role::Content, Storage::DmaBuf);
    // A frame of the next document waits before its commit.
    let first = rig.frame(9, Role::Content, (2, 2)).unwrap();
    assert_eq!(deadline_of(&first), START + 100 * MS);
    rig.now = START + 60 * MS;
    rig.commit((2, 2), ORIGIN_B);
    rig.now = START + 80 * MS;
    let second = rig.frame(11, Role::Content, (2, 2)).unwrap();
    assert_eq!(releases(&second), vec![1]);
    assert_eq!(deadline_of(&second), START + 100 * MS, "the newer frame got its own deadline");
    rig.now = START + 99 * MS;
    assert_eq!(rig.tick(), Ok(()));
    rig.now = START + 101 * MS;
    assert_eq!(rig.tick(), Err(Failure("fence_timeout")));

    // Honest slow GPU: every fence signals after 90 ms, the next frame follows 5 ms later.
    let mut rig = Rig::new();
    rig.register(&[9, 11], Role::Content, Storage::DmaBuf);
    for step in 0..20u64 {
        let buffer = if step % 2 == 0 { 9 } else { 11 };
        let out = rig.frame(buffer, Role::Content, (1, 1)).unwrap();
        assert_eq!(deadline_of(&out), rig.now + 100 * MS);
        rig.now += 90 * MS;
        assert_eq!(rig.tick(), Ok(()));
        let mut shown = Vec::new();
        rig.rx.fence_signalled(T, rig.frame_id, &mut shown);
        assert_eq!(presents(&shown), vec![rig.frame_id]);
        if step > 0 {
            rig.retire(rig.frame_id - 1);
        }
        rig.now += 5 * MS;
    }
}

/// A frame that needs no fence (shm, or IOSurface without ACQUIRE_FENCE) overtakes a
/// waiting frame of the same role. When the older frame's fence signals later, it must not
/// replace the newer frame on screen: frames are shown in the order the host sent them.
#[test]
fn v2_a_late_fence_does_not_put_an_older_frame_over_a_newer_one() {
    let mut rig = Rig::new();
    rig.register(&[9], Role::Content, Storage::DmaBuf);
    assert!(presents(&rig.frame(9, Role::Content, (1, 1)).unwrap()).is_empty(), "frame 1 waits for its fence");
    assert_eq!(presents(&rig.frame(1, Role::Content, (1, 1)).unwrap()), vec![2], "frame 2 needs no fence");
    let mut late = Vec::new();
    rig.rx.fence_signalled(T, 1, &mut late);
    assert!(presents(&late).is_empty(), "frame 1 was presented after frame 2: {late:?}");
    assert_eq!(releases(&late), vec![1], "the overtaken frame goes back to the host");
}

// ---------------------------------------------------------------------------------------
// V3: messages for a closed target

/// An honest host that learns of the close a little late is not failed: a whole ring of
/// content and popup frames plus the acks of 100 ms of input, all at one instant, fit the
/// message burst, and every frame gets its RELEASE. A host that keeps sending for a closed
/// target at twice the message rate is failed, and what it gets through is bounded by the
/// bucket (burst + rate x time).
#[test]
fn v3_a_late_honest_host_survives_and_a_sustained_flood_does_not() {
    let mut rig = Rig::new();
    let mut out = Vec::new();
    rig.rx.close_target(T, &mut out);
    let mut released = 0;
    for index in 0..9u32 {
        let role = if index < 6 { Role::Content } else { Role::Popup };
        rig.frame_id += 1;
        let frame = Frame {
            target: T,
            frame_id: rig.frame_id,
            document_generation: 1,
            navigation_generation: 1,
            begin_frame_seq: 1,
            input_seq: 0,
            paint_time_ns: 0,
            send_time_ns: 0,
            identity: ID,
            buffer_id: 1 + index,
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
        };
        released += releases(&rig.host(Msg::Frame(frame), None).expect("a frame that raced the close")).len();
    }
    assert_eq!(released, 9, "every frame for the closed tab is released once");
    for input_seq in 1..=12u64 {
        let ack = Msg::InputAck(InputAck { target: T, input_seq, verdict: Verdict::Consumed });
        rig.host(ack, None).expect("an ack that raced the close");
    }
    rig.host(Msg::Heartbeat(Heartbeat { sequence: 1, host_time_ns: 0 }), None).expect("the channel is alive");

    // 4,000 messages per second for a closed target, for two seconds.
    let mut rig = Rig::new();
    let mut out = Vec::new();
    rig.rx.close_target(T, &mut out);
    let (mut accepted, mut failure) = (0u32, None);
    for input_seq in 1..=8000u64 {
        rig.now += 250_000;
        match rig.host(Msg::InputAck(InputAck { target: T, input_seq, verdict: Verdict::Consumed }), None) {
            Ok(_) => accepted += 1,
            Err(reason) => {
                failure = Some(reason);
                break;
            }
        }
    }
    assert_eq!(failure, Some(Failure("flood")));
    let seconds = (rig.now - START) as f64 / 1e9;
    let bound = 256.0 + 2000.0 * seconds + 1.0;
    assert!((accepted as f64) <= bound, "{accepted} accepted in {seconds:.3} s, bound {bound:.0}");
}

// ---------------------------------------------------------------------------------------
// V4: the self-paced frame budget

/// One minute of frames from a self-paced host whose clock runs `percent` fast.
fn self_paced_minute(percent: u64) -> Result<u32, (Failure, u32)> {
    let mut rig = Rig::bare(CAPS_MASK & !CAP_EXTERNAL_BEGIN_FRAME);
    rig.register(&[1, 2, 3, 4, 5, 6], Role::Content, Storage::Shm);
    let interval = FRAME_NS * 100 / (100 + percent);
    let frames = (60_000_000_000 / interval) as u32;
    for step in 0..frames {
        rig.now += interval;
        match rig.frame(1 + step % 6, Role::Content, (1, 1)) {
            Ok(out) => {
                let shown = presents(&out)[0];
                rig.display(shown);
                if shown > 1 {
                    rig.retire(shown - 1);
                }
            }
            Err(failure) => return Err((failure, step)),
        }
    }
    Ok(frames)
}

/// A host whose clock is 4% fast (inside the 5% tolerance) runs for a minute; a host 10%
/// fast is still caught, so the tolerance did not turn the budget off.
#[test]
fn v4_drift_inside_the_tolerance_is_accepted_and_outside_it_is_not() {
    assert_eq!(self_paced_minute(0), Ok(7200));
    let frames = self_paced_minute(4).expect("a host 4% fast was failed");
    assert!(frames > 7400);
    let (failure, step) = self_paced_minute(10).expect_err("a host 10% fast ran for a minute");
    assert_eq!(failure, Failure("frame_rate"));
    println!("{{\"ten_percent_fast_failed_at_frame\":{step}}}");
}

/// Popups have their own ring-sized burst: a full popup ring and a full content ring
/// delivered at one instant after a late shell are both accepted; one frame more of
/// either role is not.
#[test]
fn v4_both_rings_at_one_instant() {
    for extra in [Role::Content, Role::Popup] {
        let limits = Limits::default();
        let mut rig = Rig::bare(CAPS_MASK & !CAP_EXTERNAL_BEGIN_FRAME);
        rig.register(&[1, 2, 3, 4, 5, 6], Role::Content, Storage::Shm);
        rig.register(&[7, 8, 9], Role::Popup, Storage::Shm);
        rig.now += 1_000_000_000;
        let mut last: [Option<u64>; 2] = [None, None];
        let mut send = |rig: &mut Rig, role: Role, buffer: u32| -> Result<(), Failure> {
            let out = rig.frame(buffer, role, (1, 1))?;
            let slot = usize::from(role == Role::Popup);
            if let Some(old) = last[slot].replace(presents(&out)[0]) {
                rig.retire(old);
            }
            Ok(())
        };
        for index in 0..limits.frame_burst.max(limits.content_buffers as u32) {
            send(&mut rig, Role::Content, 1 + index % 6).expect("content ring");
        }
        for index in 0..limits.frame_burst.max(limits.popup_buffers as u32) {
            send(&mut rig, Role::Popup, 7 + index % 3).expect("popup ring");
        }
        // A buffer whose last frame was already retired (not the one on screen).
        let buffer = if extra == Role::Content { 1 } else { 8 };
        assert_eq!(send(&mut rig, extra, buffer), Err(Failure("frame_rate")), "{extra:?}");
    }
}

// ---------------------------------------------------------------------------------------
// V5: secure input follows focus, mode, document and channel

/// The cases around the fixed one: the password field appears while the tab is blurred;
/// the mode changes while blurred; the document changes while blurred; the tab is focused
/// but not visible.
#[test]
fn v5_secure_input_around_a_blur() {
    // TEXT_INPUT `password` arrives while blurred: off until focus returns, then on.
    let mut rig = Rig::new();
    assert!(secure(&rig.rx.note_config(&config(T, 2, CONFIG_VISIBLE)).unwrap()).is_empty());
    assert!(secure(&rig.host(password(1, TextMode::Password), None).unwrap()).is_empty());
    assert_eq!(secure(&rig.rx.note_config(&config(T, 3, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap()), vec![true]);

    // The field stops being a password field while blurred: stays off on refocus.
    let mut rig = Rig::new();
    assert_eq!(secure(&rig.host(password(1, TextMode::Password), None).unwrap()), vec![true]);
    assert_eq!(secure(&rig.rx.note_config(&config(T, 2, CONFIG_VISIBLE)).unwrap()), vec![false]);
    assert!(secure(&rig.host(password(1, TextMode::Text), None).unwrap()).is_empty());
    assert!(secure(&rig.rx.note_config(&config(T, 3, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap()).is_empty());

    // A commit while blurred forgets the old document's field.
    let mut rig = Rig::new();
    assert_eq!(secure(&rig.host(password(1, TextMode::Password), None).unwrap()), vec![true]);
    assert_eq!(secure(&rig.rx.note_config(&config(T, 2, CONFIG_VISIBLE)).unwrap()), vec![false]);
    assert!(secure(&rig.commit((2, 2), ORIGIN_B)).is_empty());
    assert!(secure(&rig.rx.note_config(&config(T, 3, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap()).is_empty());
    let mut out = Vec::new();
    rig.rx.set_app_active(false, &mut out);
    rig.rx.set_app_active(true, &mut out);
    assert!(secure(&out).is_empty(), "the previous document's password field came back: {out:?}");

    // Focused but hidden (a minimised window keeps its focused tab): off.
    let mut rig = Rig::new();
    assert_eq!(secure(&rig.host(password(1, TextMode::Password), None).unwrap()), vec![true]);
    assert_eq!(secure(&rig.rx.note_config(&config(T, 2, CONFIG_FOCUSED)).unwrap()), vec![false]);
    // The app is inactive when focus returns: off until the app is active again.
    assert!(secure(&rig.rx.note_config(&config(T, 3, CONFIG_VISIBLE)).unwrap()).is_empty());
    let mut out = Vec::new();
    rig.rx.set_app_active(false, &mut out);
    assert!(secure(&rig.rx.note_config(&config(T, 4, CONFIG_VISIBLE | CONFIG_FOCUSED)).unwrap()).is_empty());
    rig.rx.set_app_active(true, &mut out);
    assert_eq!(secure(&out), vec![true]);
}

/// Contract 11: the shell "MUST turn secure entry off when ... the channel fails ... so a
/// host cannot hold it on system-wide". After the channel failed and was torn down, the
/// app losing and regaining key focus must not turn it on again for the dead tab.
#[test]
fn v5_secure_input_stays_off_after_the_channel_failed() {
    let mut rig = Rig::new();
    assert_eq!(secure(&rig.host(password(1, TextMode::Password), None).unwrap()), vec![true]);
    rig.rx.transport_failed("host_died");
    let mut out = Vec::new();
    rig.rx.teardown(&mut out);
    assert_eq!(secure(&out), vec![false], "teardown turns it off");
    let mut out = Vec::new();
    rig.rx.set_app_active(false, &mut out);
    rig.rx.set_app_active(true, &mut out);
    assert!(secure(&out).is_empty(), "secure input came back for a failed channel: {out:?}");
}

// ---------------------------------------------------------------------------------------
// The process-wide numbers (contract 6.2)

/// Contract 6.2: "Bytes: 8 GiB by default ... this number is the count of hosts the shell
/// runs at once: 8", and descriptors are the soft limit raised to the hard limit minus
/// 1,024. With the documented defaults the ledger of a process that starts with the
/// platform's default soft limit (256 for a macOS app, 1,024 on Linux) admits eight hosts.
#[test]
fn the_default_process_ledger_admits_eight_hosts() {
    let mut before = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) }, 0);
    let start = if cfg!(target_os = "macos") { 256 } else { 1024 };
    let lowered = libc::rlimit { rlim_cur: start.min(before.rlim_max), rlim_max: before.rlim_max };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);
    let limits = Limits::default();
    let ledger = Ledger::for_process(DEFAULT_PROCESS_BYTES, DEFAULT_RESERVED_DESCRIPTORS);
    let mut after = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut after) }, 0);
    let (_, descriptors) = ledger.free();
    let mut channels = Vec::new();
    while let Ok(reservation) = ledger.open_channel(&limits) {
        channels.push(reservation);
    }
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &before) };
    println!(
        "{{\"soft_before\":{},\"soft_lowered_to\":{},\"hard\":{},\"soft_after_for_process\":{},\"ledger_descriptors\":{descriptors},\"per_channel\":{},\"channels\":{}}}",
        before.rlim_cur,
        lowered.rlim_cur,
        before.rlim_max,
        after.rlim_cur,
        limits.channel_descriptors(),
        channels.len()
    );
    assert_eq!(channels.len(), 8, "hosts admitted by the documented default budgets");
}
