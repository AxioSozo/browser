//! A target bound before its first document (`NO_DOCUMENT`): the compositor binds a target
//! in the same call that creates it, before the host has committed anything, so buffers and
//! early frames of the host never race the bind. Nothing shows and nothing uncovers until a
//! real commit.

use native_surface::state::*;
use native_surface::wire::*;
use std::result::Result;

const TOKEN: [u8; 32] = [7; 32];
const HOST: u32 = 91;
const T: u64 = 4;
const ID: u32 = 3;
const SIDE: u32 = 32;

fn add(buffer_id: u32) -> BufferAdd {
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[0] = Plane { offset: 0, stride: SIDE * 4 };
    BufferAdd {
        target: T,
        total_bytes: (SIDE * 4 * SIDE) as u64,
        modifier: MODIFIER_LINEAR,
        buffer_id,
        width: SIDE,
        height: SIDE,
        fourcc: FOURCC_ARGB8888,
        role: Role::Content,
        storage: Storage::Shm,
        plane_count: 1,
        color: ColorSpace::Srgb,
        alpha: AlphaMode::Premultiplied,
        planes,
    }
}

fn frame(frame_id: u64, buffer_id: u32, generation: Generation) -> Msg {
    Msg::Frame(Frame {
        target: T,
        frame_id,
        document_generation: generation.0,
        navigation_generation: generation.1,
        begin_frame_seq: 0,
        input_seq: 0,
        paint_time_ns: 0,
        send_time_ns: 0,
        identity: ID,
        buffer_id,
        config_seq: 1,
        role: Role::Content,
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

struct Rig {
    rx: Receiver,
    seq: u64,
    now: u64,
}

impl Rig {
    fn host(&mut self, msg: Msg, facts: Option<HandleFacts>) -> Result<Vec<Action>, Failure> {
        let envelope = decode(encode(self.seq + 1, &msg).unwrap().as_bytes()).unwrap();
        let mut out = Vec::new();
        self.now += 20_000_000;
        self.rx.on_message(&envelope, HOST, facts, self.now, &mut out)?;
        self.seq += 1;
        Ok(out)
    }
}

fn presents(actions: &[Action]) -> Vec<Generation> {
    actions
        .iter()
        .filter_map(|a| if let Action::Present { generation, .. } = a { Some(*generation) } else { None })
        .collect()
}

#[test]
fn a_target_bound_before_its_first_document_shows_nothing_until_a_commit_and_its_paint() {
    let start = 1_000_000_000;
    let mut rig =
        Rig { rx: Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(start), seq: 0, now: start };
    // Half a generation is still refused; NO_DOCUMENT is not.
    assert!(rig.rx.bind_target(T, ID, (0, 1), 1).is_err());
    rig.rx.bind_target(T, ID, NO_DOCUMENT, 0).unwrap();
    assert_eq!(rig.rx.covered(T), Some(true));
    let connect =
        Connect { token: TOKEN, host_pid: HOST, version_major: VERSION_MAJOR, version_minor: 0, capabilities: 0 };
    rig.host(Msg::Connect(connect), None).unwrap();
    let config = TargetConfig {
        target: T,
        config_seq: 1,
        logical_width: SIDE,
        logical_height: SIDE,
        scale_120: 120,
        color: ColorSpace::Srgb,
        flags: CONFIG_VISIBLE,
        frame_rate: 60,
    };
    rig.rx.note_config(&config).unwrap();
    for id in 1..=2 {
        let add = add(id);
        let facts = HandleFacts::new(HandleKey(3, id as u64), add.total_bytes);
        rig.host(Msg::BufferAdd(add), Some(facts)).unwrap();
    }
    // A frame of the document the host is about to commit: held, not shown.
    let early = rig.host(frame(1, 1, (1, 1)), None).unwrap();
    assert!(presents(&early).is_empty(), "{early:?}");
    // first_paint of a document never committed is a shell error.
    assert!(rig.rx.first_paint(T, (1, 1), &mut Vec::new()).is_err());
    // The commit presents the held frame under the cover; first_paint lifts it.
    let mut out = Vec::new();
    rig.rx.commit(T, (1, 1), 9, &mut out).unwrap();
    assert_eq!(presents(&out), vec![(1, 1)]);
    assert!(!out.iter().any(|a| matches!(a, Action::Uncover { .. })));
    assert_eq!(rig.rx.covered(T), Some(true));
    let mut out = Vec::new();
    rig.rx.first_paint(T, (1, 1), &mut out).unwrap();
    assert!(out.iter().any(|a| matches!(a, Action::Uncover { generation: (1, 1), .. })), "{out:?}");
}

fn bound_rig() -> Rig {
    let start = 1_000_000_000;
    let mut rig =
        Rig { rx: Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(start), seq: 0, now: start };
    rig.rx.bind_target(T, ID, NO_DOCUMENT, 0).unwrap();
    let connect =
        Connect { token: TOKEN, host_pid: HOST, version_major: VERSION_MAJOR, version_minor: 0, capabilities: 0 };
    rig.host(Msg::Connect(connect), None).unwrap();
    let config = TargetConfig {
        target: T,
        config_seq: 1,
        logical_width: SIDE,
        logical_height: SIDE,
        scale_120: 120,
        color: ColorSpace::Srgb,
        flags: CONFIG_VISIBLE,
        frame_rate: 60,
    };
    rig.rx.note_config(&config).unwrap();
    let add = add(1);
    let facts = HandleFacts::new(HandleKey(3, 1), add.total_bytes);
    rig.host(Msg::BufferAdd(add), Some(facts)).unwrap();
    rig
}

/// The frame guard alone: a frame that names generation zero, before any commit, is never
/// presented (whatever happens to it: held, refused, or the channel ends).
#[test]
fn a_frame_of_generation_zero_before_any_commit_is_never_presented() {
    let mut rig = bound_rig();
    match rig.host(frame(1, 1, NO_DOCUMENT), None) {
        Ok(out) => assert!(presents(&out).is_empty(), "{out:?}"),
        Err(_) => return,
    }
    let mut out = Vec::new();
    let _ = rig.rx.tick(rig.now + 1, &mut out);
    rig.rx.displayed(T, Role::Content, 1, &mut out);
    assert!(presents(&out).is_empty() && !out.iter().any(|a| matches!(a, Action::Uncover { .. })), "{out:?}");
    assert_eq!(rig.rx.covered(T), Some(true));
}

/// The paint guard alone: `first_paint` of generation zero before any commit does not
/// count (a shell error), so nothing is marked painted for a document that does not exist.
#[test]
fn first_paint_before_any_commit_does_not_count() {
    let mut rig = bound_rig();
    let mut out = Vec::new();
    assert!(rig.rx.first_paint(T, NO_DOCUMENT, &mut out).is_err(), "{out:?}");
    assert!(out.is_empty(), "{out:?}");
    assert_eq!(rig.rx.covered(T), Some(true));
}
