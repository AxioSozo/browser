//! macOS handle validation: every malformed right or surface is rejected, every right of
//! a rejected message is destroyed (no port-name leak), and a random campaign mixing
//! mutated messages with wrong handles never gets a bad surface past the receiver.
#![cfg(target_os = "macos")]

mod support;

use std::ptr;

use mach2::message::*;
use mach2::port::{mach_port_t, MACH_PORT_NULL};
use native_surface::mach::*;
use native_surface::state::HandleFacts;
use native_surface::wire::*;
use support::{mutate, Rng};

fn me() -> u32 {
    std::process::id()
}

/// Both tests count this process's port names, so they must not run at the same time
/// (plain `cargo test` runs them on two threads and the counts then disagree).
static PORT_NAMES: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Port(mach_port_t);

impl Port {
    fn new() -> Port {
        let port = allocate_receive_port(64).unwrap();
        assert_eq!(make_send(port), 0);
        Port(port)
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        deallocate(self.0); // the send right
        destroy_receive_right(self.0);
    }
}

fn add(width: u32, height: u32, stride: u32) -> BufferAdd {
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[0] = Plane { offset: 0, stride };
    BufferAdd {
        target: 1,
        total_bytes: stride as u64 * height as u64,
        modifier: MODIFIER_LINEAR,
        buffer_id: 1,
        width,
        height,
        fourcc: FOURCC_ARGB8888,
        role: Role::Content,
        storage: Storage::IoSurface,
        plane_count: 1,
        color: ColorSpace::Srgb,
        alpha: AlphaMode::Premultiplied,
        planes,
    }
}

fn bytes(msg: &Msg) -> Vec<u8> {
    encode(1, msg).unwrap().as_bytes().to_vec()
}

#[derive(Debug)]
enum Outcome {
    Accepted(Option<HandleFacts>),
    Rejected(&'static str),
    Ignored(&'static str),
}

/// Receives one message from `port` and runs the full receiver-side validation.
fn receive_and_validate(port: mach_port_t, expected_pid: u32) -> Outcome {
    let mut buffer = Box::<ReceiveBuffer>::default();
    match receive(port, &mut buffer, expected_pid, Direction::HostToShell, 1000) {
        Received::Message { envelope, ports, .. } => match &envelope.msg {
            Msg::BufferAdd(add) => match validate_surface(ports[0], add) {
                Ok((_surface, facts)) => Outcome::Accepted(Some(facts)),
                Err(reason) => Outcome::Rejected(reason),
            },
            _ => {
                for port in ports {
                    deallocate(port);
                }
                Outcome::Accepted(None)
            }
        },
        Received::Fatal(reason) => Outcome::Rejected(reason),
        Received::Ignored(reason) => Outcome::Ignored(reason),
        Received::TimedOut => Outcome::Rejected("timed_out"),
        Received::DeadName(_) => Outcome::Rejected("dead_name"),
    }
}

fn surface(width: u32, height: u32, format: u32, global: bool) -> Surface {
    Surface::create(width, height, format, global).expect("IOSurfaceCreate")
}

fn send_add(port: mach_port_t, msg: &BufferAdd, rights: &[(mach_port_t, u32)]) {
    assert_eq!(send(port, &bytes(&Msg::BufferAdd(msg.clone())), rights, 1000), 0);
}

#[test]
fn surface_cases_reject_and_never_leak() {
    let _serial = PORT_NAMES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let port = Port::new();
    let good = surface(64, 32, PIXEL_FORMAT_BGRA, false);
    // IOSurface caches one port name per surface once a port was made: warm it up so
    // the baseline only measures what the receiver does.
    deallocate(good.make_port());
    let baseline = port_name_count();
    let stride = good.bytes_per_row() as u32;

    // Valid.
    send_add(port.0, &add(64, 32, stride), &[(good.make_port(), MACH_MSG_TYPE_MOVE_SEND)]);
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Accepted(Some(_))));

    // Size, stride, format and global mismatches.
    let cases: Vec<(BufferAdd, Surface, &str)> = vec![
        (add(64, 33, stride), surface(64, 32, PIXEL_FORMAT_BGRA, false), "surface_mismatch"),
        (add(63, 32, stride), surface(64, 32, PIXEL_FORMAT_BGRA, false), "surface_mismatch"),
        (add(64, 32, stride + 64), surface(64, 32, PIXEL_FORMAT_BGRA, false), "surface_mismatch"),
        (add(64, 32, stride), surface(64, 32, PIXEL_FORMAT_RGBA, false), "surface_mismatch"),
        (add(64, 32, stride), surface(64, 32, PIXEL_FORMAT_BGRA, true), "global_surface"),
    ];
    for (message, object, reason) in cases {
        send_add(port.0, &message, &[(object.make_port(), MACH_MSG_TYPE_MOVE_SEND)]);
        match receive_and_validate(port.0, me()) {
            Outcome::Rejected(got) => assert_eq!(got, reason, "{message:?}"),
            other => panic!("expected {reason}, got {other:?}"),
        }
    }

    // A port that is not an IOSurface.
    let plain = Port::new();
    send_add(port.0, &add(64, 32, stride), &[(plain.0, MACH_MSG_TYPE_COPY_SEND)]);
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Rejected("not_an_iosurface")));

    // Wrong dispositions: send-once and receive rights.
    send_add(port.0, &add(64, 32, stride), &[(plain.0, MACH_MSG_TYPE_MAKE_SEND_ONCE)]);
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Rejected("bad_disposition")));
    let doomed = allocate_receive_port(1).unwrap();
    send_add(port.0, &add(64, 32, stride), &[(doomed, MACH_MSG_TYPE_MOVE_RECEIVE)]);
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Rejected("bad_disposition")));

    // Handle counts: missing, extra, on a message that takes none, too many.
    send_add(port.0, &add(64, 32, stride), &[]);
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Rejected("handle_count")));
    send_add(
        port.0,
        &add(64, 32, stride),
        &[(good.make_port(), MACH_MSG_TYPE_MOVE_SEND), (good.make_port(), MACH_MSG_TYPE_MOVE_SEND)],
    );
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Rejected("handle_count")));
    let beat = bytes(&Msg::Heartbeat(Heartbeat { sequence: 1, host_time_ns: 0 }));
    assert_eq!(send(port.0, &beat, &[(good.make_port(), MACH_MSG_TYPE_MOVE_SEND)], 1000), 0);
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Rejected("handle_count")));
    let five: Vec<(mach_port_t, u32)> = (0..5).map(|_| (good.make_port(), MACH_MSG_TYPE_MOVE_SEND)).collect();
    send_add(port.0, &add(64, 32, stride), &five);
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Rejected("descriptor_count")));

    // msgh_id that disagrees with the wire kind.
    let payload = bytes(&Msg::BufferAdd(add(64, 32, stride)));
    assert_eq!(
        send_raw(
            port.0,
            MSG_ID_BASE | Kind::Frame as i32,
            &payload,
            &[(good.make_port(), MACH_MSG_TYPE_MOVE_SEND)],
            0,
            1000
        ),
        0
    );
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Rejected("msgh_id_mismatch")));

    // Wrong sender: dropped silently, rights destroyed.
    send_add(port.0, &add(64, 32, stride), &[(good.make_port(), MACH_MSG_TYPE_MOVE_SEND)]);
    assert!(matches!(receive_and_validate(port.0, me() + 1), Outcome::Ignored("wrong_sender")));

    // OOL memory and a reply right.
    send_ool(port.0, &payload);
    let ool = receive_and_validate(port.0, me());
    assert!(matches!(ool, Outcome::Rejected("bad_descriptor_type")), "OOL: {ool:?}");
    let beat_reply = bytes(&Msg::Heartbeat(Heartbeat { sequence: 1, host_time_ns: 0 }));
    send_with_reply_right(port.0, &beat_reply, plain.0);
    assert!(matches!(receive_and_validate(port.0, me()), Outcome::Rejected("unexpected_reply_right")));

    drop(plain);
    assert_eq!(port_name_count(), baseline, "a rejected message leaked a port name");
}

fn send_ool(destination: mach_port_t, payload: &[u8]) {
    // Mach message structs are #pragma pack(4) in C.
    #[repr(C, packed(4))]
    struct OolMessage {
        header: mach_msg_header_t,
        body: mach_msg_body_t,
        ool: mach_msg_ool_descriptor_t,
        data: [u8; 256],
    }
    let memory = vec![0xabu8; 4096];
    let mut message = OolMessage {
        header: mach_msg_header_t {
            msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | MACH_MSGH_BITS_COMPLEX,
            msgh_size: 0,
            msgh_remote_port: destination,
            msgh_local_port: MACH_PORT_NULL,
            msgh_voucher_port: MACH_PORT_NULL,
            msgh_id: MSG_ID_BASE | Kind::BufferAdd as i32,
        },
        body: mach_msg_body_t { msgh_descriptor_count: 1 },
        ool: mach_msg_ool_descriptor_t::new(memory.as_ptr() as *mut _, false, MACH_MSG_VIRTUAL_COPY, 4096),
        data: [0; 256],
    };
    message.data[..payload.len()].copy_from_slice(payload);
    let size = std::mem::size_of::<mach_msg_header_t>()
        + std::mem::size_of::<mach_msg_body_t>()
        + std::mem::size_of::<mach_msg_ool_descriptor_t>()
        + payload.len();
    message.header.msgh_size = size as u32;
    let kr = unsafe {
        mach_msg(
            ptr::addr_of_mut!(message.header),
            MACH_SEND_MSG | MACH_SEND_TIMEOUT,
            size as u32,
            0,
            MACH_PORT_NULL,
            1000,
            MACH_PORT_NULL,
        )
    };
    assert_eq!(kr, 0);
}

fn send_with_reply_right(destination: mach_port_t, payload: &[u8], reply: mach_port_t) {
    #[repr(C)]
    struct Simple {
        header: mach_msg_header_t,
        data: [u8; 256],
    }
    let mut message = Simple {
        header: mach_msg_header_t {
            msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE),
            msgh_size: (std::mem::size_of::<mach_msg_header_t>() + payload.len()) as u32,
            msgh_remote_port: destination,
            msgh_local_port: reply,
            msgh_voucher_port: MACH_PORT_NULL,
            msgh_id: MSG_ID_BASE | Kind::Heartbeat as i32,
        },
        data: [0; 256],
    };
    message.data[..payload.len()].copy_from_slice(payload);
    let size = message.header.msgh_size;
    let kr = unsafe {
        mach_msg(&mut message.header, MACH_SEND_MSG | MACH_SEND_TIMEOUT, size, 0, MACH_PORT_NULL, 1000, MACH_PORT_NULL)
    };
    assert_eq!(kr, 0);
}

/// Random campaign: mutated BUFFER_ADD bytes combined with random handle sets. Whatever
/// gets through the transport and `validate_surface` must really match its message.
#[test]
fn random_handles_campaign() {
    let _serial = PORT_NAMES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let iterations: u64 = std::env::var("MACH_FUZZ_ITERATIONS").ok().and_then(|v| v.parse().ok()).unwrap_or(3000);
    let port = Port::new();
    let plain = Port::new();
    let mut rng = Rng::new(0xfeed);
    let pool: Vec<Surface> = vec![
        surface(64, 32, PIXEL_FORMAT_BGRA, false),
        surface(32, 64, PIXEL_FORMAT_BGRA, false),
        surface(64, 32, PIXEL_FORMAT_RGBA, false),
        surface(64, 32, PIXEL_FORMAT_BGRA, true),
        surface(128, 128, PIXEL_FORMAT_BGRA, false),
    ];
    for object in &pool {
        deallocate(object.make_port());
    }
    let baseline = port_name_count();
    let mut accepted = 0u64;
    let mut reasons = std::collections::BTreeMap::<&'static str, u64>::new();
    let mut leaks = std::collections::BTreeMap::<String, i64>::new();
    for _ in 0..iterations {
        let names_before = port_name_count() as i64;
        let object = &pool[rng.below(pool.len() as u64) as usize];
        let width = rng.pick(&[64u32, 32, 128, 63]);
        let height = rng.pick(&[32u32, 64, 128, 31]);
        let stride = rng.pick(&[256u32, 128, 512, 320]);
        let mut message = add(width, height, stride);
        message.fourcc = rng.pick(&[FOURCC_ARGB8888, FOURCC_ABGR8888, FOURCC_XRGB8888]);
        let mut payload = match encode(1, &Msg::BufferAdd(message)) {
            Ok(encoded) => encoded.as_bytes().to_vec(),
            Err(_) => continue,
        };
        if rng.below(3) == 0 {
            let donor = payload.clone();
            mutate(&mut rng, &mut payload, &donor);
        }
        if payload.len() < 8 {
            continue;
        }
        let rights: Vec<(mach_port_t, u32)> = match rng.below(7) {
            0 => vec![],
            1 => vec![(plain.0, MACH_MSG_TYPE_COPY_SEND)],
            2 => vec![(plain.0, MACH_MSG_TYPE_MAKE_SEND_ONCE)],
            3 => vec![(object.make_port(), MACH_MSG_TYPE_MOVE_SEND), (object.make_port(), MACH_MSG_TYPE_MOVE_SEND)],
            _ => vec![(object.make_port(), MACH_MSG_TYPE_MOVE_SEND)],
        };
        let case = format!("rights{}", rights.len());
        let rights_kind = rights.first().map(|r| r.1).unwrap_or(0);
        let kind = u16::from_le_bytes([payload[4], payload[5]]);
        let kr = send_raw(port.0, MSG_ID_BASE | kind as i32, &payload, &rights, 0, 1000);
        if kr != 0 {
            *leaks.entry(format!("send_failed_{kr:#x}")).or_default() += 1;
            continue;
        }
        let mut buffer = Box::<ReceiveBuffer>::default();
        match receive(port.0, &mut buffer, me(), Direction::HostToShell, 1000) {
            Received::Message { envelope, ports, .. } => match &envelope.msg {
                Msg::BufferAdd(add) => match validate_surface(ports[0], add) {
                    Ok((surface, _)) => {
                        accepted += 1;
                        assert_eq!(surface.width(), add.width as usize);
                        assert_eq!(surface.height(), add.height as usize);
                        assert_eq!(surface.bytes_per_row(), add.planes[0].stride as usize);
                        assert!(!surface.created_global());
                        assert!(surface.alloc_size() as u64 >= add.total_bytes);
                    }
                    Err(reason) => *reasons.entry(reason).or_default() += 1,
                },
                _ => {
                    for port in ports {
                        deallocate(port);
                    }
                    *reasons.entry("other_kind_accepted").or_default() += 1;
                }
            },
            Received::Fatal(reason) | Received::Ignored(reason) => *reasons.entry(reason).or_default() += 1,
            Received::TimedOut => panic!("message lost"),
            Received::DeadName(_) => panic!("dead name"),
        }
        let delta = port_name_count() as i64 - names_before;
        if delta != 0 {
            *leaks.entry(format!("{case}/{rights_kind}/delta{delta}")).or_default() += 1;
        }
    }
    assert!(leaks.is_empty(), "port names leaked by case: {leaks:?}");
    assert_eq!(port_name_count(), baseline, "campaign leaked port names");
    println!(
        "{{\"fuzz\":\"mach_handles\",\"iterations\":{iterations},\"accepted\":{accepted},\"rejected\":{},\"reasons\":{:?}}}",
        reasons.values().sum::<u64>(),
        reasons
    );
}
