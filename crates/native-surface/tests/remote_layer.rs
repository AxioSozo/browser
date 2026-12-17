//! Remote-layer mode on the surface channel (contract §17a.1): the channel carries size,
//! input and the state that answers input, never buffers or frames; the presentation is
//! the slot's, not the host's; input opens only when the compositor shows the published
//! tree uncovered for the committed, painted document.

use native_surface::state::*;
use native_surface::wire::*;
use std::result::Result;

const TOKEN: [u8; 32] = [9; 32];
const HOST: u32 = 77;
const T: u64 = 5;
const ID: u32 = 2;

struct Rig {
    rx: Receiver,
    seq: u64,
    now: u64,
}

impl Rig {
    fn new(remote: bool) -> Rig {
        let start = 1_000_000_000;
        let rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(start).remote_layer(remote);
        Rig { rx, seq: 0, now: start }
    }

    fn host(&mut self, msg: Msg, facts: Option<HandleFacts>) -> Result<Vec<Action>, Failure> {
        let envelope = decode(encode(self.seq + 1, &msg).unwrap().as_bytes()).unwrap();
        let mut out = Vec::new();
        self.now += 20_000_000;
        self.rx.on_message(&envelope, HOST, facts, self.now, &mut out)?;
        self.seq += 1;
        Ok(out)
    }

    fn connect(&mut self, capabilities: u64) -> Result<Vec<Action>, Failure> {
        let connect =
            Connect { token: TOKEN, host_pid: HOST, version_major: VERSION_MAJOR, version_minor: 0, capabilities };
        self.host(Msg::Connect(connect), None)
    }

    fn config(&mut self, seq: u32, flags: u8) -> Vec<Action> {
        let config = TargetConfig {
            target: T,
            config_seq: seq,
            logical_width: 640,
            logical_height: 480,
            scale_120: 240,
            color: ColorSpace::Srgb,
            flags,
            frame_rate: 60,
        };
        self.rx.note_config(&config).unwrap()
    }

    /// Bound, connected, configured visible and focused, document 1 committed.
    fn committed() -> Rig {
        let mut rig = Rig::new(true);
        rig.rx.bind_target(T, ID, NO_DOCUMENT, 0).unwrap();
        rig.connect(CAP_REMOTE_LAYER | CAP_IME).unwrap();
        rig.config(1, CONFIG_VISIBLE | CONFIG_FOCUSED);
        let mut out = Vec::new();
        rig.rx.commit(T, (1, 1), 3, &mut out).unwrap();
        rig
    }
}

#[test]
fn the_presentation_is_the_slots_and_connected_says_so() {
    // A remote-layer slot's host must say REMOTE_LAYER; a frame-mode slot's must not.
    let mut rig = Rig::new(true);
    assert_eq!(rig.connect(CAP_IME).unwrap_err().0, "wrong_presentation");
    let mut rig = Rig::new(false);
    assert_eq!(rig.connect(CAP_REMOTE_LAYER).unwrap_err().0, "wrong_presentation");
    // Agreed: the bit itself and the intersection of the rest.
    let mut rig = Rig::new(true);
    let out = rig.connect(CAP_REMOTE_LAYER | CAP_IME | CAP_EXTERNAL_BEGIN_FRAME).unwrap();
    let agreed = out.iter().find_map(|a| match a {
        Action::SendConnected { capabilities, .. } => Some(*capabilities),
        _ => None,
    });
    assert_eq!(agreed, Some(CAP_REMOTE_LAYER | CAP_IME | CAP_EXTERNAL_BEGIN_FRAME));
    assert!(rig.rx.is_remote_layer());
    // An unknown bit is still a decoding error.
    let bad =
        Connect { token: TOKEN, host_pid: HOST, version_major: VERSION_MAJOR, version_minor: 0, capabilities: 256 };
    assert_eq!(validate(&Msg::Connect(bad)).unwrap_err().0, "bad_capabilities");
}

#[test]
fn buffers_frames_and_hides_are_protocol_violations() {
    let msgs = [
        Msg::BufferRemove(BufferRemove { target: T, buffer_id: 1 }),
        Msg::SurfaceHide(SurfaceHide { target: T, role: Role::Popup }),
        Msg::Frame(Frame {
            target: T,
            frame_id: 1,
            document_generation: 1,
            navigation_generation: 1,
            begin_frame_seq: 0,
            input_seq: 0,
            paint_time_ns: 0,
            send_time_ns: 0,
            identity: ID,
            buffer_id: 1,
            config_seq: 1,
            role: Role::Content,
            flags: 0,
            content_width: 8,
            content_height: 8,
            logical_width: 8,
            logical_height: 8,
            scale_120: 120,
            popup_x: 0,
            popup_y: 0,
            damage: vec![],
        }),
    ];
    for msg in msgs {
        let mut rig = Rig::committed();
        assert_eq!(rig.host(msg, None).unwrap_err().0, "frame_in_remote_layer");
        assert_eq!(rig.rx.failed_target(), Some(T));
    }
}

#[test]
fn no_begin_frame_and_no_repaint_request_in_remote_layer_mode() {
    let mut rig = Rig::committed();
    assert_eq!(rig.rx.begin_frame(T, 1, 16_666_666).unwrap(), None);
    let mut out = Vec::new();
    rig.rx.commit(T, (2, 2), 3, &mut out).unwrap();
    assert!(!out.iter().any(|a| matches!(a, Action::RequestRepaint { .. })), "{out:?}");
}

#[test]
fn input_opens_only_when_the_painted_committed_document_is_shown_uncovered() {
    let mut rig = Rig::committed();
    // Committed, not painted, not shown: closed.
    assert_eq!(rig.rx.note_input(T, 1, rig.now).unwrap(), None);
    // Shown before its paint: nothing opens (the shell's cover cannot have lifted).
    assert!(!rig.rx.remote_shown(T, (1, 1)).unwrap());
    assert_eq!(rig.rx.note_input(T, 2, rig.now).unwrap(), None);
    rig.rx.first_paint(T, (1, 1), &mut Vec::new()).unwrap();
    // Another document's word changes nothing.
    assert!(!rig.rx.remote_shown(T, (2, 2)).unwrap());
    assert!(rig.rx.remote_shown(T, (1, 1)).unwrap());
    assert_eq!(rig.rx.note_input(T, 3, rig.now).unwrap(), Some(1));
    // A commit closes it again until the next document is shown.
    rig.rx.commit(T, (2, 2), 3, &mut Vec::new()).unwrap();
    assert_eq!(rig.rx.note_input(T, 4, rig.now).unwrap(), None);
    assert!(!rig.rx.remote_shown(T, (1, 1)).unwrap(), "the old document's word");
    rig.rx.first_paint(T, (2, 2), &mut Vec::new()).unwrap();
    assert!(rig.rx.remote_shown(T, (2, 2)).unwrap());
    assert_eq!(rig.rx.note_input(T, 5, rig.now).unwrap(), Some(2));
    // A frame-mode receiver never opens this way.
    let mut frames = Rig::new(false);
    frames.rx.bind_target(T, ID, NO_DOCUMENT, 0).unwrap();
    assert_eq!(frames.rx.remote_shown(T, (1, 1)).unwrap_err().0, "shell_not_remote_layer");
}

#[test]
fn acks_and_secure_entry_work_as_in_frame_mode() {
    let mut rig = Rig::committed();
    rig.rx.first_paint(T, (1, 1), &mut Vec::new()).unwrap();
    assert!(rig.rx.remote_shown(T, (1, 1)).unwrap());
    assert_eq!(rig.rx.note_input(T, 1, rig.now).unwrap(), Some(1));
    let out = rig.host(Msg::InputAck(InputAck { target: T, input_seq: 1, verdict: Verdict::Consumed }), None).unwrap();
    assert!(out.iter().any(|a| matches!(a, Action::InputVerdict { input_seq: 1, .. })), "{out:?}");
    // A password field of the committed document: secure entry on at once.
    let text = |mode| {
        Msg::TextInput(TextInput {
            target: T,
            document_generation: 1,
            input_seq: 1,
            caret: Rect { x: 1, y: 2, width: 2, height: 14 },
            mode,
            composing: false,
        })
    };
    let out = rig.host(text(TextMode::Password), None).unwrap();
    assert!(out.iter().any(|a| matches!(a, Action::SecureInput { enabled: true, .. })), "{out:?}");
    // Focus leaves the page (the UI took it): off; back: on again without a new TEXT_INPUT.
    let out = rig.config(2, CONFIG_VISIBLE);
    assert!(out.iter().any(|a| matches!(a, Action::SecureInput { enabled: false, .. })), "{out:?}");
    let out = rig.config(3, CONFIG_VISIBLE | CONFIG_FOCUSED);
    assert!(out.iter().any(|a| matches!(a, Action::SecureInput { enabled: true, .. })), "{out:?}");
    // The app deactivates: off. A commit: off and the field forgotten.
    let mut out = Vec::new();
    rig.rx.set_app_active(false, &mut out);
    assert!(out.iter().any(|a| matches!(a, Action::SecureInput { enabled: false, .. })), "{out:?}");
    let mut out = Vec::new();
    rig.rx.set_app_active(true, &mut out);
    assert!(out.iter().any(|a| matches!(a, Action::SecureInput { enabled: true, .. })), "{out:?}");
    let mut out = Vec::new();
    rig.rx.commit(T, (2, 2), 3, &mut out).unwrap();
    assert!(out.iter().any(|a| matches!(a, Action::SecureInput { enabled: false, .. })), "{out:?}");
    let out = rig.config(4, CONFIG_VISIBLE | CONFIG_FOCUSED);
    assert!(!out.iter().any(|a| matches!(a, Action::SecureInput { enabled: true, .. })), "{out:?}");
}
