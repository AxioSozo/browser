//! The cover (contract §16, I3, every engine): the shell never shows a new address over
//! pixels it has not confirmed belong to that address's document.
//!
//! - From a bind or a commit, same origin or not, the content stays covered until
//!   `first_paint` of the committed generation; a frame of the new generation, a repaint
//!   or a late report of an older document never lifts it.
//! - A recovery (a GPU-process restart in the host, a failed channel, a restarted channel)
//!   leaves the cover state as it was; it never lifts it.
//! - A same-document address with a foreign origin is refused.
//!
//! Open question 17 of the contract: these tests fail against the receiver before it had
//! the cover (same-origin exception, uncovered by the first frame).

use native_surface::state::*;
use native_surface::wire::*;
use std::result::Result;

const TOKEN: [u8; 32] = [5; 32];
const HOST: u32 = 77;
const T: u64 = 1;
const ID: u32 = 2;
const SIDE: u32 = 64;
const ORIGIN_A: OriginId = 10;
const ORIGIN_B: OriginId = 20;
const START: u64 = 1_000_000_000;

struct Rig {
    rx: Receiver,
    target: u64,
    seq: u64,
    frame_id: u64,
    now: u64,
}

fn config(target: u64, seq: u32) -> TargetConfig {
    TargetConfig {
        target,
        config_seq: seq,
        logical_width: SIDE,
        logical_height: SIDE,
        scale_120: 120,
        color: ColorSpace::Srgb,
        flags: CONFIG_VISIBLE | CONFIG_FOCUSED,
        frame_rate: 120,
    }
}

fn add(target: u64, buffer_id: u32, role: Role) -> BufferAdd {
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
        storage: Storage::Shm,
        plane_count: 1,
        color: ColorSpace::Srgb,
        alpha: AlphaMode::Premultiplied,
        planes,
    }
}

impl Rig {
    /// A connected channel with target `target` bound at generation (1, 1), origin A:
    /// content buffers 1, 2, 3, popup buffers 4, 5.
    fn on(target: u64, key_base: u64) -> Rig {
        let rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(START);
        let mut rig = Rig { rx, target, seq: 0, frame_id: 0, now: START };
        let connect = Msg::Connect(Connect {
            token: TOKEN,
            host_pid: HOST,
            version_major: VERSION_MAJOR,
            version_minor: 0,
            capabilities: CAPS_MASK,
        });
        rig.host(connect, None).unwrap();
        rig.rx.bind_target(target, ID, (1, 1), ORIGIN_A).unwrap();
        rig.rx.note_config(&config(target, 1)).unwrap();
        for (id, role) in
            [(1, Role::Content), (2, Role::Content), (3, Role::Content), (4, Role::Popup), (5, Role::Popup)]
        {
            rig.add(id, role, key_base + id as u64).unwrap();
        }
        rig
    }

    fn new() -> Rig {
        Rig::on(T, 0)
    }

    fn host(&mut self, msg: Msg, facts: Option<HandleFacts>) -> Result<Vec<Action>, Failure> {
        let envelope = decode(encode(self.seq + 1, &msg).unwrap().as_bytes()).unwrap();
        let mut out = Vec::new();
        self.rx.on_message(&envelope, HOST, facts, self.now, &mut out)?;
        self.seq += 1;
        Ok(out)
    }

    fn add(&mut self, buffer_id: u32, role: Role, key: u64) -> Result<Vec<Action>, Failure> {
        let add = add(self.target, buffer_id, role);
        let facts = HandleFacts::new(HandleKey(3, key), add.total_bytes);
        self.host(Msg::BufferAdd(add), Some(facts))
    }

    fn frame(&mut self, buffer_id: u32, role: Role, generation: Generation) -> Vec<Action> {
        let tick = self.rx.begin_frame(self.target, self.now, 8_333_333).unwrap().map_or(0, |b| b.sequence);
        self.frame_id += 1;
        self.now += 10_000_000;
        let msg = Msg::Frame(Frame {
            target: self.target,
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
            popup_x: if role == Role::Popup { 5 } else { 0 },
            popup_y: if role == Role::Popup { 5 } else { 0 },
            damage: vec![],
        });
        self.host(msg, None).unwrap()
    }

    fn commit(&mut self, generation: Generation, origin: OriginId) -> Vec<Action> {
        let mut out = Vec::new();
        self.rx.commit(self.target, generation, origin, &mut out).unwrap();
        out
    }

    fn first_paint(&mut self, generation: Generation) -> Result<Vec<Action>, Failure> {
        let mut out = Vec::new();
        self.rx.first_paint(self.target, generation, &mut out)?;
        Ok(out)
    }

    fn retire(&mut self, frame_id: u64) {
        let mut out = Vec::new();
        self.rx.retired(self.target, frame_id, &mut out);
    }

    fn display(&mut self, frame_id: u64) {
        let mut out = Vec::new();
        self.rx.displayed(self.target, Role::Content, frame_id, &mut out);
    }

    fn covered(&self) -> Option<bool> {
        self.rx.covered(self.target)
    }

    /// The first document has painted and is on screen, uncovered (frame 1, buffer 1).
    fn painted() -> Rig {
        let mut rig = Rig::new();
        rig.frame(1, Role::Content, (1, 1));
        rig.first_paint((1, 1)).unwrap();
        rig.display(1);
        assert_eq!(rig.covered(), Some(false));
        rig
    }
}

fn presents(actions: &[Action]) -> Vec<(Role, u64)> {
    actions
        .iter()
        .filter_map(|a| if let Action::Present { role, frame_id, .. } = a { Some((*role, *frame_id)) } else { None })
        .collect()
}

fn uncovers(actions: &[Action]) -> Vec<Generation> {
    actions
        .iter()
        .filter_map(|a| if let Action::Uncover { generation, .. } = a { Some(*generation) } else { None })
        .collect()
}

#[test]
fn a_same_origin_commit_covers_the_old_content() {
    let mut rig = Rig::painted();
    let out = rig.commit((2, 2), ORIGIN_A);
    assert!(
        matches!(out.first(), Some(Action::Navigate { generation: (2, 2), origin: ORIGIN_A, .. })),
        "a commit starts with Navigate: {out:?}"
    );
    assert!(
        out.contains(&Action::Remove { target: T, role: Role::Content, frame_id: 1 }),
        "the old document's pixels stayed under the new address: {out:?}"
    );
    assert_eq!(rig.covered(), Some(true));
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(None), "input reached a covered tab");
}

#[test]
fn only_first_paint_of_the_committed_generation_lifts_the_cover() {
    let mut rig = Rig::painted();
    rig.commit((2, 2), ORIGIN_B);
    // The new document's first frame goes under the cover; so do the frames after it.
    for buffer in [2, 3] {
        let out = rig.frame(buffer, Role::Content, (2, 2));
        assert_eq!(presents(&out).len(), 1);
        assert!(uncovers(&out).is_empty(), "a frame lifted the cover: {out:?}");
    }
    rig.retire(1);
    rig.display(3);
    assert_eq!(rig.covered(), Some(true), "the first frames of the new generation are not first_paint");
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(None), "input reached a covered tab");
    // A late report of the document that was left changes nothing.
    assert_eq!(rig.first_paint((1, 1)), Ok(vec![]));
    assert_eq!(rig.covered(), Some(true));
    // A report of a generation not committed yet is the shell's bug.
    assert_eq!(rig.first_paint((3, 3)), Err(Failure("shell_first_paint_not_committed")));
    // first_paint of the committed generation, its frame already presented: lifted now.
    let out = rig.first_paint((2, 2)).unwrap();
    assert_eq!(out, vec![Action::Uncover { target: T, generation: (2, 2) }]);
    assert_eq!(rig.covered(), Some(false));
    assert_eq!(rig.rx.note_input(T, 1, rig.now), Ok(Some(2)));
}

#[test]
fn first_paint_before_its_frame_lifts_the_cover_with_that_frame() {
    let mut rig = Rig::painted();
    rig.commit((2, 2), ORIGIN_B);
    assert_eq!(rig.first_paint((2, 2)), Ok(vec![]), "nothing of the new document to show yet");
    assert_eq!(rig.covered(), Some(true));
    let out = rig.frame(2, Role::Content, (2, 2));
    assert_eq!(presents(&out), vec![(Role::Content, 2)]);
    assert_eq!(uncovers(&out), vec![(2, 2)], "frame and uncover are one transaction: {out:?}");
    let present = out.iter().position(|a| matches!(a, Action::Present { .. })).unwrap();
    let uncover = out.iter().position(|a| matches!(a, Action::Uncover { .. })).unwrap();
    assert!(present < uncover, "the cover lifts over the new frame, not over an empty tab");
}

#[test]
fn a_popup_waits_for_the_cover() {
    let mut rig = Rig::painted();
    rig.commit((2, 2), ORIGIN_B);
    rig.frame(2, Role::Content, (2, 2));
    let out = rig.frame(4, Role::Popup, (2, 2));
    assert!(presents(&out).is_empty(), "a popup showed over a covered tab: {out:?}");
    let out = rig.first_paint((2, 2)).unwrap();
    assert_eq!(uncovers(&out), vec![(2, 2)]);
    assert_eq!(presents(&out), vec![(Role::Popup, 3)], "the popup shows with the uncover");
}

#[test]
fn a_new_target_is_covered_until_its_first_paint() {
    let mut rig = Rig::new();
    assert_eq!(rig.covered(), Some(true));
    let out = rig.frame(1, Role::Content, (1, 1));
    assert_eq!(presents(&out).len(), 1);
    assert!(uncovers(&out).is_empty());
    assert_eq!(rig.covered(), Some(true), "the first frame of a new tab lifted the cover");
    assert_eq!(uncovers(&rig.first_paint((1, 1)).unwrap()), vec![(1, 1)]);
}

/// A GPU-process restart in the host: new buffers, frames of the same generation
/// repainted. The cover state from before it stays, either way.
#[test]
fn a_gpu_process_restart_leaves_the_cover_as_it_was() {
    // Covered before: still covered after.
    let mut rig = Rig::painted();
    rig.commit((2, 2), ORIGIN_B);
    rig.frame(2, Role::Content, (2, 2));
    for (buffer, key) in [(8, 108), (9, 109)] {
        rig.add(buffer, Role::Content, key).unwrap();
    }
    for buffer in [8, 9] {
        let out = rig.frame(buffer, Role::Content, (2, 2));
        assert!(uncovers(&out).is_empty(), "the repaint after a recovery lifted the cover: {out:?}");
    }
    assert_eq!(rig.covered(), Some(true));
    // Uncovered before: uncovered after, and no new cover without a commit.
    let mut rig = Rig::painted();
    for (buffer, key) in [(8, 108), (9, 109)] {
        rig.add(buffer, Role::Content, key).unwrap();
    }
    for buffer in [8, 9] {
        let out = rig.frame(buffer, Role::Content, (1, 1));
        assert!(!out.iter().any(|a| matches!(a, Action::Navigate { .. } | Action::Uncover { .. })), "{out:?}");
    }
    assert_eq!(rig.covered(), Some(false));
}

/// A failed channel keeps the cover under the crash panel; the restarted channel's
/// targets start covered and stay so until their own first_paint.
#[test]
fn a_channel_failure_and_restart_never_lift_the_cover() {
    let mut rig = Rig::painted();
    rig.commit((2, 2), ORIGIN_B);
    rig.frame(2, Role::Content, (2, 2));
    rig.rx.transport_failed("host_died");
    let mut out = Vec::new();
    rig.rx.teardown(&mut out);
    assert!(uncovers(&out).is_empty(), "teardown lifted the cover: {out:?}");
    assert_eq!(rig.covered(), Some(true), "the crash panel shows uncovered pixels");
    assert_eq!(rig.first_paint((2, 2)), Err(Failure("host_died")), "a failed channel lifts nothing");
    assert_eq!(rig.covered(), Some(true));
    // The restart: a new channel, a new target id for the same tab.
    let mut restarted = Rig::on(T + 1, 1000);
    assert_eq!(restarted.covered(), Some(true));
    let out = restarted.frame(1, Role::Content, (1, 1));
    assert!(uncovers(&out).is_empty(), "the restarted host's first frame lifted the cover");
    assert_eq!(restarted.covered(), Some(true));
    assert_eq!(uncovers(&restarted.first_paint((1, 1)).unwrap()), vec![(1, 1)]);
}

#[test]
fn a_same_document_address_with_a_foreign_origin_is_refused() {
    let mut rig = Rig::painted();
    assert_eq!(rig.rx.same_document(T, (1, 1), ORIGIN_A), Ok(true), "a fragment of the same origin");
    assert_eq!(rig.rx.same_document(T, (1, 1), ORIGIN_B), Ok(false), "pushState to another origin");
    assert_eq!(rig.rx.same_document(T, (0, 0), ORIGIN_A), Ok(false), "a document that is not the committed one");
    assert_eq!(rig.rx.same_document(T + 9, (1, 1), ORIGIN_A), Err(Failure("shell_unknown_target")));
    // The address bar keeps the committed origin: frames still carry it.
    let out = rig.frame(2, Role::Content, (1, 1));
    assert!(matches!(out.as_slice(), [Action::Present { origin: ORIGIN_A, .. }, ..]), "{out:?}");
    assert_eq!(rig.covered(), Some(false), "a refused address does not cover");
}
