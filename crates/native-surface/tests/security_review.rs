//! Security review of engine-surface-v2 (docs/native/reviews/surface-v2-security.md):
//! receiver state machine.
//!
//! Every test states a property the shell needs against a buggy or compromised engine
//! host. The reproducers (S1-S7) FAILED at 97e154638, each reproducing the finding it
//! names; the fix round (native/explore/surface-v2-fix) un-ignored them.
//!
//! Harness changes in the fix round (the properties are unchanged): sequence numbers are
//! u64; frames answer a BEGIN_FRAME the shell issued (EXTERNAL_BEGIN_FRAME is agreed);
//! the model compositor retires a frame when it is replaced or removed, and only then does
//! the receiver send RELEASE, so "on screen" is built from Present and Remove.

use std::collections::BTreeMap;

use native_surface::state::*;
use native_surface::wire::*;
use std::result::Result;

const TOKEN: [u8; 32] = [9; 32];
const HOST: u32 = 777;
const SIDE: u32 = 64;
const TARGET: u64 = 1;
const IDENTITY: u32 = 5;
const ORIGIN_A: OriginId = 100;
const ORIGIN_B: OriginId = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shown {
    frame_id: u64,
    generation: Generation,
    origin: OriginId,
}

/// A minimal shell around the receiver: it sends host messages through the real codec
/// and keeps what a compositor would have on screen, built only from the receiver's
/// actions (Present, then `displayed`; Remove takes a frame off screen; both retire).
struct Shell {
    rx: Receiver,
    seq: u64,
    frame_id: u64,
    now: u64,
    on_screen: BTreeMap<(u64, Role), Shown>,
    presents: Vec<(Role, Shown)>,
    actions: usize,
}

impl Shell {
    fn fresh(now: u64) -> Shell {
        Shell {
            rx: Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(now),
            seq: 0,
            frame_id: 0,
            now,
            on_screen: BTreeMap::new(),
            presents: Vec::new(),
            actions: 0,
        }
    }

    fn connected() -> Shell {
        let mut shell = Shell::fresh(1_000_000_000);
        shell
            .host(
                Msg::Connect(Connect {
                    token: TOKEN,
                    host_pid: HOST,
                    version_major: VERSION_MAJOR,
                    version_minor: 0,
                    capabilities: CAPS_MASK,
                }),
                None,
            )
            .expect("connect");
        shell
    }

    /// Connected, one target bound to ORIGIN_A at generation (1, 1), configured, with
    /// content buffers 1 and 2 and popup buffers 3 and 4.
    fn with_target() -> Shell {
        let mut shell = Shell::connected();
        shell.rx.bind_target(TARGET, IDENTITY, (1, 1), ORIGIN_A).unwrap();
        shell
            .rx
            .note_config(&TargetConfig {
                target: TARGET,
                config_seq: 1,
                logical_width: SIDE,
                logical_height: SIDE,
                scale_120: 120,
                color: ColorSpace::Srgb,
                flags: CONFIG_VISIBLE | CONFIG_FOCUSED,
                frame_rate: 120,
            })
            .unwrap();
        for (buffer_id, role) in [(1, Role::Content), (2, Role::Content), (3, Role::Popup), (4, Role::Popup)] {
            shell.add(TARGET, buffer_id, role, buffer_id as u64, None).expect("buffer add");
        }
        shell
    }

    fn host(&mut self, msg: Msg, facts: Option<HandleFacts>) -> Result<Disposition, Failure> {
        self.host_from(msg, HOST, facts)
    }

    fn host_from(&mut self, msg: Msg, pid: u32, facts: Option<HandleFacts>) -> Result<Disposition, Failure> {
        let encoded = encode(self.seq + 1, &msg).expect("the test builds codec-valid messages");
        let envelope = decode(encoded.as_bytes()).expect("codec round trip");
        let mut actions = Vec::new();
        let result = self.rx.on_message(&envelope, pid, facts, self.now, &mut actions);
        if result == Ok(Disposition::Accepted) {
            self.seq += 1;
        }
        self.apply(actions);
        result
    }

    /// A compositor that commits every transaction at once: a Present replaces what was in
    /// its slot, a Remove empties it, and whatever leaves the screen is retired.
    fn apply(&mut self, mut actions: Vec<Action>) {
        while !actions.is_empty() {
            let mut more = Vec::new();
            for action in actions {
                self.actions += 1;
                match action {
                    Action::Present { target, role, frame_id, generation, origin, .. } => {
                        let shown = Shown { frame_id, generation, origin };
                        self.presents.push((role, shown));
                        if let Some(old) = self.on_screen.insert((target, role), shown) {
                            self.rx.retired(target, old.frame_id, &mut more);
                        }
                        self.rx.displayed(target, role, frame_id, &mut more);
                    }
                    Action::Remove { target, role, frame_id } => {
                        if self.on_screen.get(&(target, role)).is_some_and(|shown| shown.frame_id == frame_id) {
                            self.on_screen.remove(&(target, role));
                        }
                        self.rx.retired(target, frame_id, &mut more);
                    }
                    _ => {}
                }
            }
            actions = more;
        }
    }

    fn add(
        &mut self,
        target: u64,
        buffer_id: u32,
        role: Role,
        key: u64,
        real_bytes: Option<u64>,
    ) -> Result<Disposition, Failure> {
        let side = if role == Role::Cursor { 32 } else { SIDE };
        let mut planes = [Plane::default(); MAX_PLANES];
        planes[0] = Plane { offset: 0, stride: side * 4 };
        let total = (side * 4 * side) as u64;
        let add = BufferAdd {
            target,
            total_bytes: total,
            modifier: MODIFIER_LINEAR,
            buffer_id,
            width: side,
            height: side,
            fourcc: FOURCC_ARGB8888,
            role,
            storage: Storage::Shm,
            plane_count: 1,
            color: ColorSpace::Srgb,
            alpha: AlphaMode::Premultiplied,
            planes,
        };
        let facts = HandleFacts::new(HandleKey(2, key), real_bytes.unwrap_or(total));
        self.host(Msg::BufferAdd(add), Some(facts))
    }

    /// A frame answering a tick the shell has just issued.
    fn frame(&mut self, buffer_id: u32, role: Role, generation: Generation) -> Result<Disposition, Failure> {
        let tick = self.rx.begin_frame(TARGET, self.now, 8_333_333).expect("tick").expect("a visible target is ticked");
        self.frame_for_tick(buffer_id, role, generation, tick.sequence)
    }

    fn frame_for_tick(
        &mut self,
        buffer_id: u32,
        role: Role,
        generation: Generation,
        begin_frame_seq: u64,
    ) -> Result<Disposition, Failure> {
        self.frame_id += 1;
        self.host(
            Msg::Frame(Frame {
                target: TARGET,
                frame_id: self.frame_id,
                document_generation: generation.0,
                navigation_generation: generation.1,
                begin_frame_seq,
                input_seq: 0,
                paint_time_ns: self.now,
                send_time_ns: self.now,
                identity: IDENTITY,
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
            }),
            None,
        )
    }

    fn commit(&mut self, generation: Generation, origin: OriginId) {
        let mut actions = Vec::new();
        self.rx.commit(TARGET, generation, origin, &mut actions).expect("commit");
        self.apply(actions);
    }

    fn origins_on_screen(&self) -> Vec<(Role, OriginId)> {
        self.on_screen.iter().map(|((_, role), shown)| (*role, shown.origin)).collect()
    }
}

// ---------------------------------------------------------------------------------------
// Claims that hold (pass at 97e154638)

/// A stranger (another pid) cannot burn the one-time token, advance the sequence or fail
/// the channel, before or after CONNECT.
#[test]
fn a_stranger_cannot_use_up_the_token_or_the_sequence() {
    let mut shell = Shell::fresh(1);
    let connect = |token: [u8; 32], pid: u32| {
        Msg::Connect(Connect {
            token,
            host_pid: pid,
            version_major: VERSION_MAJOR,
            version_minor: 0,
            capabilities: CAPS_MASK,
        })
    };
    // Wrong token, right token and a claimed host pid, all from another process.
    for msg in [connect([0; 32], HOST + 1), connect(TOKEN, HOST + 1), connect(TOKEN, HOST)] {
        assert_eq!(shell.host_from(msg, HOST + 1, None), Ok(Disposition::Ignored("wrong_sender")));
    }
    assert!(!shell.rx.connected());
    assert_eq!(shell.host(connect(TOKEN, HOST), None), Ok(Disposition::Accepted));
    assert!(shell.rx.connected());
    let beat = Msg::Heartbeat(Heartbeat { sequence: 1, host_time_ns: 0 });
    assert_eq!(shell.host_from(beat.clone(), HOST + 1, None), Ok(Disposition::Ignored("wrong_sender")));
    assert_eq!(shell.host(beat, None), Ok(Disposition::Accepted));
}

/// The token is checked for the authenticated pid too, and a failed channel stays failed
/// (the host cannot retry tokens).
#[test]
fn a_wrong_token_from_the_host_is_fatal_and_final() {
    let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK);
    let connect = |token: [u8; 32], seq: u64| {
        let msg = Msg::Connect(Connect {
            token,
            host_pid: HOST,
            version_major: VERSION_MAJOR,
            version_minor: 0,
            capabilities: CAPS_MASK,
        });
        decode(encode(seq, &msg).unwrap().as_bytes()).unwrap()
    };
    let mut out = Vec::new();
    assert_eq!(rx.on_message(&connect([1; 32], 1), HOST, None, 0, &mut out), Err(Failure("bad_token")));
    assert_eq!(rx.on_message(&connect(TOKEN, 1), HOST, None, 0, &mut out), Err(Failure("bad_token")));
    assert!(out.is_empty());
}

// ---------------------------------------------------------------------------------------
// I3: what is on screen after a commit (findings S1, S2)

/// S2. After a commit, a popup frame of the new document must not be presented (with the
/// new origin for the address bar) while the content under it is still the old document.
#[test]
fn a_popup_never_brings_a_new_origin_over_old_content() {
    let mut shell = Shell::with_target();
    shell.frame(1, Role::Content, (1, 1)).unwrap();
    assert_eq!(shell.origins_on_screen(), vec![(Role::Content, ORIGIN_A)]);
    shell.commit((2, 2), ORIGIN_B);
    // The host paints only a popup for the new document; the content frame never comes.
    shell.frame(3, Role::Popup, (2, 2)).unwrap();
    let origins: Vec<OriginId> = shell.origins_on_screen().into_iter().map(|(_, origin)| origin).collect();
    assert!(
        origins.windows(2).all(|pair| pair[0] == pair[1]),
        "one tab shows pixels of two origins at once: {:?} (the address bar can match only one)",
        shell.origins_on_screen()
    );
}

/// S2. A commit must take the old document's popup off screen; the host is not trusted
/// to send SURFACE_HIDE.
#[test]
fn a_commit_hides_the_old_documents_popup() {
    let mut shell = Shell::with_target();
    shell.frame(1, Role::Content, (1, 1)).unwrap();
    shell.frame(3, Role::Popup, (1, 1)).unwrap();
    shell.commit((2, 2), ORIGIN_B);
    shell.frame(2, Role::Content, (2, 2)).unwrap();
    assert_eq!(
        shell.origins_on_screen(),
        vec![(Role::Content, ORIGIN_B)],
        "a popup painted by the previous origin is still composited over the new one"
    );
}

/// S1. A commit to a new origin with no frame of that generation available must not
/// leave the old document on screen as if it were live: the receiver has to tell the
/// shell to blank or freeze it (here: release it), so the shell can show the new origin
/// over a placeholder instead of choosing between a stale bar and a spoofed one.
#[test]
fn a_commit_without_a_frame_takes_the_old_document_off_screen() {
    let mut shell = Shell::with_target();
    shell.frame(1, Role::Content, (1, 1)).unwrap();
    let before = shell.actions;
    shell.commit((2, 2), ORIGIN_B);
    assert!(shell.actions > before, "commit produced no action at all");
    assert_eq!(shell.origins_on_screen(), vec![], "the old origin's frame is still presented as live");
}

/// S3. Frames painted for the next document are held per role: a held popup frame must
/// not evict the held content frame (the first, possibly only, paint of a static page).
#[test]
fn a_held_popup_frame_does_not_evict_the_held_content_frame() {
    let mut shell = Shell::with_target();
    shell.frame(1, Role::Content, (1, 1)).unwrap();
    // Both arrive before the control channel delivers the commit.
    shell.frame(2, Role::Content, (2, 2)).unwrap();
    shell.frame(3, Role::Popup, (2, 2)).unwrap();
    shell.presents.clear();
    shell.commit((2, 2), ORIGIN_B);
    let roles: Vec<Role> = shell.presents.iter().map(|(role, _)| *role).collect();
    assert!(roles.contains(&Role::Content), "the new document's content frame was dropped; presented only {roles:?}");
}

// ---------------------------------------------------------------------------------------
// Resource bounds (findings S4, S5, S6)

/// S4. The channel budget must count what a handle really pins, not what the host
/// declares: a host can back a 16 KiB registration with a 1 GiB object.
#[test]
fn the_budget_charges_what_the_handle_really_pins() {
    let mut shell = Shell::with_target();
    let real: u64 = 1 << 30;
    let mut pinned = 0u64;
    for buffer_id in 5..=8 {
        if shell.add(TARGET, buffer_id, Role::Content, 100 + buffer_id as u64, Some(real)) == Ok(Disposition::Accepted)
        {
            pinned += real;
        }
    }
    assert!(
        pinned <= Limits::default().max_channel_bytes,
        "{} GiB pinned behind a 1 GiB channel budget (registered_bytes says {} KiB)",
        pinned >> 30,
        shell.rx.registered_bytes() >> 10
    );
}

/// S5. A host must not be able to make the shell queue work without bound: 200,000
/// cursor changes inside one refresh interval have to be coalesced or fail the channel.
#[test]
fn a_message_flood_is_coalesced_or_fatal() {
    let mut shell = Shell::with_target();
    let before = shell.actions;
    let mut accepted = 0u64;
    for index in 0..200_000u32 {
        let cursor = Msg::Cursor(Cursor {
            target: TARGET,
            document_generation: 1,
            buffer_id: 0,
            kind: (index % 36) as u16,
            hotspot_x: 0,
            hotspot_y: 0,
            width: 0,
            height: 0,
            scale_120: 120,
        });
        match shell.host(cursor, None) {
            Ok(_) => accepted += 1,
            Err(_) => break,
        }
    }
    let queued = shell.actions - before;
    assert!(queued <= 1024, "{accepted} messages in one refresh interval produced {queued} UI actions");
}

/// S5. With EXTERNAL_BEGIN_FRAME agreed, a frame has to answer a tick the shell sent
/// ("at most one FRAME per tick per role", contract 7.4). The receiver has no record of
/// ticks, so the rule is not enforced.
#[test]
fn a_frame_must_answer_a_tick_the_shell_sent() {
    let mut shell = Shell::with_target();
    let result = shell.frame_for_tick(1, Role::Content, (1, 1), 123_456);
    assert!(result.is_err(), "a frame for tick 123456 was accepted although the shell sent no tick");
}

/// S6. A host that never sends CONNECT is a hung host too.
#[test]
fn a_host_that_never_connects_times_out() {
    let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK);
    let mut out = Vec::new();
    assert!(rx.tick(60_000_000_000, &mut out).is_err(), "60 s without CONNECT and the channel is still waiting");
}

// ---------------------------------------------------------------------------------------
// I2 (finding S7)

/// S7. "One host process serves one identity" (contract 16) has to be a property of the
/// channel, checked when a target is bound, not only an echo on frames.
#[test]
fn one_channel_serves_one_identity() {
    let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK);
    rx.bind_target(1, 1, (1, 1), ORIGIN_A).unwrap();
    assert!(rx.bind_target(2, 2, (1, 1), ORIGIN_B).is_err(), "a second identity was bound to the same host");
}
