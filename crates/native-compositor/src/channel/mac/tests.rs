//! Actual IOSurface imports across an intervening change of target state.
//! No window, browser or external process.
use super::*;
use native_surface::state::HandleFacts;
use native_surface::wire::*;

const TOKEN: [u8; 32] = [3; 32];
const PID: u32 = 77;
const TARGET: u64 = 11;
const ID: u32 = 2;
const SIDE: u32 = 64;
const KEY: (u64, u32) = (TARGET, 1);

fn message(s: &mut Shared, seq: u64, msg: Msg, handle: Option<HandleFacts>) -> Vec<Action> {
    let mut out = Vec::new();
    let envelope = decode(encode(seq, &msg).unwrap().as_bytes()).unwrap();
    s.rx.on_message(&envelope, PID, handle, seq * 10_000_000, &mut out).unwrap();
    out
}

fn config(seq: u32, width: u32) -> TargetConfig {
    TargetConfig {
        target: TARGET,
        config_seq: seq,
        logical_width: width,
        logical_height: SIDE,
        scale_120: 120,
        color: ColorSpace::Srgb,
        flags: CONFIG_VISIBLE | CONFIG_FOCUSED,
        frame_rate: 120,
    }
}

fn channel() -> Shared {
    let mut s = Shared {
        rx: Receiver::new(Limits::default(), TOKEN, PID, CAPS_MASK).for_identity(ID),
        outbox: Outbox::new(OUTBOX_LIMIT),
        sender: Sender::None,
        early: vec![],
        queue: vec![],
        buffers: HashMap::new(),
        frame_received: HashMap::new(),
        ended: false,
    };
    message(
        &mut s,
        1,
        Msg::Connect(Connect {
            token: TOKEN,
            host_pid: PID,
            version_major: VERSION_MAJOR,
            version_minor: 0,
            capabilities: CAPS_MASK,
        }),
        None,
    );
    s.rx.bind_target(TARGET, ID, (1, 1), 10).unwrap();
    s.rx.note_config(&config(1, SIDE)).unwrap();
    s
}

fn prepare(seq: u64) -> (Imported, HandleFacts) {
    let surface = mach::Surface::create(SIDE, SIDE, mach::PIXEL_FORMAT_BGRA, false).unwrap();
    let stride = u32::try_from(surface.bytes_per_row()).unwrap();
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[0] = Plane { offset: 0, stride };
    let add = BufferAdd {
        target: TARGET,
        total_bytes: u64::from(stride) * u64::from(SIDE),
        modifier: MODIFIER_LINEAR,
        buffer_id: KEY.1,
        width: SIDE,
        height: SIDE,
        fourcc: FOURCC_ARGB8888,
        role: Role::Content,
        storage: Storage::IoSurface,
        plane_count: 1,
        color: ColorSpace::Srgb,
        alpha: AlphaMode::Premultiplied,
        planes,
    };
    let received = Received::Message {
        envelope: Envelope { seq, msg: Msg::BufferAdd(add.clone()) },
        ports: vec![surface.make_port()],
        bytes: 0,
    };
    let (mapped, facts) = import(&received).unwrap().unwrap();
    assert_eq!(surface.id(), mapped.id());
    (Imported { add, surface: mapped }, facts)
}

fn finish(s: &mut Shared, seq: u64, (imported, facts): (Imported, HandleFacts)) {
    let before = s.rx.buffer_count();
    let mut out = message(s, seq, Msg::BufferAdd(imported.add.clone()), Some(facts));
    register(s, before, imported, &mut out);
    s.push(out, seq * 10_000_000);
    assert_eq!(s.buffers.len(), s.rx.buffer_count());
}

fn close(s: &mut Shared) {
    let mut out = Vec::new();
    s.rx.close_target(TARGET, &mut out);
    s.push(out, 35_000_000);
}

#[test]
fn close_during_import_does_not_register_any_buffer() {
    let mut s = channel();
    let pending = prepare(2);
    close(&mut s);
    finish(&mut s, 2, pending);
    assert!(s.buffers.is_empty() && s.rx.failure().is_none());
    assert_eq!(s.rx.registered_bytes(), 0);
    assert_eq!(s.rx.registered_descriptors(), 0);
}

#[test]
fn resize_during_import_keeps_the_original_buffer_description() {
    let mut s = channel();
    let pending = prepare(2);
    s.rx.note_config(&config(2, 2 * SIDE)).unwrap();
    finish(&mut s, 2, pending);
    assert_eq!(s.buffers[&KEY].width(), SIDE);
    let out = message(&mut s, 3, Msg::BufferRemove(BufferRemove { target: TARGET, buffer_id: KEY.1 }), None);
    s.push(out, 30_000_000);
    assert!(s.buffers.is_empty() && s.rx.failure().is_none());
    assert_eq!(s.rx.registered_bytes(), 0);
}

#[test]
fn late_registration_does_not_forget_a_previous_presentation_with_the_same_key() {
    let mut s = channel();
    finish(&mut s, 2, prepare(2));
    let original = s.buffers[&KEY].surface.id();
    let tick = s.rx.begin_frame(TARGET, 20_000_000, 8_333_333).unwrap().map_or(0, |t| t.sequence);
    let frame = Frame {
        target: TARGET,
        frame_id: 1,
        document_generation: 1,
        navigation_generation: 1,
        begin_frame_seq: tick,
        input_seq: 0,
        paint_time_ns: 30_000_000,
        send_time_ns: 30_000_000,
        identity: ID,
        buffer_id: KEY.1,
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
    };
    let mut events = message(&mut s, 3, Msg::Frame(frame), None);
    s.rx.first_paint(TARGET, (1, 1), &mut events).unwrap();
    s.rx.displayed(TARGET, Role::Content, 1, &mut events);
    assert_eq!(s.rx.covered(TARGET), Some(false));
    close(&mut s);
    assert_eq!(s.buffers[&KEY].surface.id(), original);
    let out = message(&mut s, 4, Msg::BufferRemove(BufferRemove { target: TARGET, buffer_id: KEY.1 }), None);
    s.push(out, 40_000_000);
    let pending = prepare(5);
    assert_ne!(pending.0.surface.id(), original);
    finish(&mut s, 5, pending);
    assert_eq!(s.buffers[&KEY].surface.id(), original);
    let mut out = Vec::new();
    s.rx.retired(TARGET, 1, &mut out);
    s.push(out, 60_000_000);
    assert!(s.buffers.is_empty() && s.rx.failure().is_none());
    assert_eq!(s.rx.registered_bytes(), 0);
}
