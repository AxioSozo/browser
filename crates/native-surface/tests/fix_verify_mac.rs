//! Verification review of the surface-v2 fix round, macOS transport (F9): the fix round
//! has no test for the pinned audit token or for the service name going away; these two
//! exercise the library pieces the bench's handshake is built from.
#![cfg(target_os = "macos")]

use native_surface::mach::*;
use native_surface::wire::*;

fn beat(seq: u64) -> Vec<u8> {
    encode(seq, &Msg::Heartbeat(Heartbeat { sequence: seq, host_time_ns: 0 })).unwrap().as_bytes().to_vec()
}

/// F9.2. After CONNECT the whole audit token is pinned: a message from the same pid with
/// another pid version (a recycled pid, or the pid after exec) is a stranger's.
#[test]
fn a_pinned_audit_token_rejects_the_same_pid_with_another_pid_version() {
    let port = allocate_receive_port(16).unwrap();
    assert_eq!(make_send(port), 0);
    let me = std::process::id();
    let mut buffer = Box::<ReceiveBuffer>::default();

    assert_eq!(send(port, &beat(1), &[], 1000), 0);
    let RawReceived::Message(first) = receive_raw(port, &mut buffer, me, 1000) else {
        panic!("the first message is accepted by pid alone");
    };
    assert_eq!(first.audit[5], me, "audit token val[5] is the sender's pid");

    // The real token passes.
    assert_eq!(send(port, &beat(2), &[], 1000), 0);
    assert!(matches!(receive_raw(port, &mut buffer, Peer::pinned(first.audit), 1000), RawReceived::Message(_)));

    // Same pid, every other field equal, another pid version: not the host.
    let mut recycled = first.audit;
    recycled[7] = recycled[7].wrapping_add(1);
    assert_eq!(send(port, &beat(3), &[], 1000), 0);
    assert!(matches!(
        receive_raw(port, &mut buffer, Peer::pinned(recycled), 1000),
        RawReceived::Ignored("wrong_sender")
    ));
    // By pid alone (before the fix) the same message was the host's.
    assert_eq!(send(port, &beat(4), &[], 1000), 0);
    assert!(matches!(receive_raw(port, &mut buffer, me, 1000), RawReceived::Message(_)));

    deallocate(port);
    destroy_receive_right(port);
}

/// F9.1. Once the shell destroys the bootstrap-registered port (after CONNECTED went out),
/// the service name no longer resolves, and a send right looked up earlier is dead: no
/// other process can reach the channel through the name.
#[test]
fn the_service_name_is_unreachable_after_the_shell_destroys_it() {
    let name = format!("dev.axiosozo.surface2.verify{:032x}", u128::from_le_bytes(random_bytes::<16>()));
    let service = check_in(&name).expect("bootstrap_check_in");
    let early = look_up(&name).expect("the name resolves while the shell waits for CONNECT");
    assert_eq!(send(early, &beat(1), &[], 1000), 0, "a stranger can send before CONNECT");
    destroy_receive_right(service);
    // The right looked up earlier is dead at once: nothing reaches the channel through it.
    assert_ne!(send(early, &beat(2), &[], 100), 0, "a right looked up earlier still reaches a queue");
    // launchd drops the name when it handles the port-destroyed notification, which on a
    // loaded machine can take a moment. Until then a lookup may still succeed, but what it
    // returns must be dead too; the name must be gone within the deadline.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match look_up(&name) {
            Err(_) => break,
            Ok(late) => {
                assert_ne!(send(late, &beat(3), &[], 100), 0, "a lookup after the destroy reaches a queue");
                deallocate(late);
                assert!(
                    std::time::Instant::now() < deadline,
                    "the name still resolves 5 s after the port was destroyed"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
    deallocate(early);
}
