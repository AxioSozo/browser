//! Fix round 2 (docs/native/reviews/surface-v2-fix-verify.md, "private-port handshake is
//! bench code" and the CPU cap left to callers): the §3.1 handshake and the per-channel
//! CPU cap live in the library's `ShellPort`. These tests drive it as a shell would.
//! Leak checks look at the rights involved, not the task's name count, so the tests also
//! hold under the parallel harness (other test threads change the name count).
#![cfg(target_os = "macos")]

use mach2::message::MACH_MSG_TYPE_MAKE_SEND;
use mach2::port::{mach_port_t, MACH_PORT_RIGHT_RECEIVE, MACH_PORT_RIGHT_SEND};
use native_surface::mach::*;
use native_surface::mach_shell::ShellPort;
use native_surface::outbox::Outbox;
use native_surface::state::{Action, Failure, Limits, Receiver};
use native_surface::wire::*;
use std::result::Result;

const TOKEN: [u8; 32] = [9; 32];
const PERIOD: u64 = 8_333_333;

fn lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn connect(token: [u8; 32]) -> Vec<u8> {
    let msg = Msg::Connect(Connect {
        token,
        host_pid: std::process::id(),
        version_major: VERSION_MAJOR,
        version_minor: 0,
        capabilities: CAPS_MASK,
    });
    encode(1, &msg).unwrap().as_bytes().to_vec()
}

fn beat(seq: u64) -> Vec<u8> {
    encode(seq, &Msg::Heartbeat(Heartbeat { sequence: seq, host_time_ns: 0 })).unwrap().as_bytes().to_vec()
}

struct Shell {
    port: ShellPort,
    rx: Receiver,
    service: mach_port_t,
    reply: mach_port_t,
    buffer: Box<ReceiveBuffer>,
}

impl Shell {
    /// A service port with a send right for the "host" (this process), the host's reply port.
    fn new(host_pid: u32, budget: u64) -> Shell {
        let service = allocate_receive_port(16).unwrap();
        assert_eq!(make_send(service), 0);
        let reply = allocate_receive_port(16).unwrap();
        Shell {
            port: ShellPort::new(service, host_pid, PERIOD, budget),
            rx: Receiver::new(Limits::default(), TOKEN, host_pid, CAPS_MASK),
            service,
            reply,
            buffer: Box::default(),
        }
    }

    fn send_connect(&self, token: [u8; 32]) {
        assert_eq!(send(self.service, &connect(token), &[(self.reply, MACH_MSG_TYPE_MAKE_SEND)], 1000), 0);
    }

    fn accept_next(&mut self) -> Result<Vec<Action>, Failure> {
        let Received::Message { envelope, ports, .. } = self.port.receive(&mut self.buffer, 1000) else {
            panic!("CONNECT not received");
        };
        let (mut outbox, mut out) = (Outbox::new(256), Vec::new());
        self.port.accept(&mut self.rx, &envelope, ports, now_ns(), &mut outbox, &mut out)?;
        assert_eq!(outbox.last_seq(), 1, "CONNECTED is the shell's first message");
        Ok(out)
    }

    /// Tears down the host side; the shell side goes with `self.port`.
    fn finish(self) {
        let (service, reply) = (self.service, self.reply);
        drop(self.port);
        deallocate(service);
        destroy_receive_right(reply);
    }
}

/// §3.1 steps 4-5 in one call: the whole audit token is pinned, CONNECTED carries the
/// private port, the service port is gone, messages on the private port reach the
/// receiver, and nothing leaks.
#[test]
fn accept_pins_the_audit_token_and_moves_to_the_private_port() {
    let _lock = lock();
    let me = std::process::id();
    let mut shell = Shell::new(me, PERIOD);
    shell.send_connect(TOKEN);
    assert!(!shell.port.audit_pinned());
    let out = shell.accept_next().expect("handshake");
    assert!(out.iter().all(|a| !matches!(a, Action::SendConnected { .. })), "CONNECTED left to the caller");
    assert!(shell.port.audit_pinned() && shell.port.connected());
    let audit = shell.port.peer().audit.unwrap();
    assert_eq!(audit[5], me);
    assert_eq!(port_refs(shell.service, MACH_PORT_RIGHT_RECEIVE), 0, "the service port outlived CONNECTED");

    let Received::Message { envelope, ports, .. } =
        receive(shell.reply, &mut shell.buffer, me, Direction::ShellToHost, 1000)
    else {
        panic!("CONNECTED not received");
    };
    assert!(matches!(envelope.msg, Msg::Connected(_)));
    // Host and shell are one task here, so the host's send right has the same name as the
    // shell's private receive right (ShellPort::port is private to the crate).
    assert_eq!(ports.len(), 1);
    assert_ne!(ports[0], shell.service);
    assert_eq!(port_refs(ports[0], MACH_PORT_RIGHT_RECEIVE), 1, "CONNECTED carries a send right to the private port");
    assert_eq!(send(ports[0], &beat(2), &[], 1000), 0);
    let Received::Message { envelope, .. } = shell.port.receive(&mut shell.buffer, 1000) else {
        panic!("heartbeat on the private port not received");
    };
    let mut out = Vec::new();
    assert!(shell.port.deliver(&mut shell.rx, &envelope, None, now_ns(), &mut out).is_ok());
    // The host's send right to the private port: one reference, released by the host.
    assert_eq!(port_refs(ports[0], MACH_PORT_RIGHT_SEND), 1);
    deallocate(ports[0]);
    let (private, reply) = (ports[0], shell.reply);
    assert_eq!(port_refs(reply, MACH_PORT_RIGHT_SEND), 1, "the shell holds one right to the reply port");
    let Shell { port, service, .. } = shell;
    drop(port);
    assert_eq!(port_refs(reply, MACH_PORT_RIGHT_SEND), 0, "the reply port's send right leaked");
    assert_ne!(port_refs(private, MACH_PORT_RIGHT_RECEIVE), 1, "the private port outlived the ShellPort");
    deallocate(service);
    destroy_receive_right(reply);
}

/// A CONNECT with the wrong token: the receiver refuses it, nothing is pinned, no private
/// port exists, the reply right is released and the port is closed.
#[test]
fn a_bad_token_pins_nothing_and_closes_the_port() {
    let _lock = lock();
    let mut shell = Shell::new(std::process::id(), PERIOD);
    shell.send_connect([1; 32]);
    assert_eq!(shell.accept_next(), Err(Failure("bad_token")));
    assert!(!shell.port.audit_pinned() && !shell.port.connected() && shell.port.closed());
    assert_eq!(shell.rx.failure(), Some(Failure("bad_token")));
    assert_eq!(port_refs(shell.reply, MACH_PORT_RIGHT_SEND), 0, "the reply port's send right leaked");
    assert!(matches!(shell.port.receive(&mut shell.buffer, 0), Received::Fatal("channel_closed")));
    assert_ne!(send(shell.service, &beat(2), &[], 0), 0, "the closed port still takes messages");
    assert_ne!(port_refs(shell.service, MACH_PORT_RIGHT_RECEIVE), 1, "the service port outlived the failure");
    shell.finish();
}

/// CONNECT cannot reach the receiver around `accept` (which is what would skip the pin
/// and the private port), and a CONNECT from another pid never reaches either.
#[test]
fn connect_goes_through_accept_only() {
    let _lock = lock();
    let mut shell = Shell::new(std::process::id(), PERIOD);
    shell.send_connect(TOKEN);
    let Received::Message { envelope, ports, .. } = shell.port.receive(&mut shell.buffer, 1000) else {
        panic!("CONNECT not received");
    };
    let mut out = Vec::new();
    assert_eq!(
        shell.port.deliver(&mut shell.rx, &envelope, None, now_ns(), &mut out),
        Err(Failure("connect_needs_accept"))
    );
    assert!(shell.port.closed() && !shell.rx.connected());
    for port in ports {
        deallocate(port);
    }
    shell.finish();

    let mut shell = Shell::new(std::process::id() + 1, PERIOD);
    shell.send_connect(TOKEN);
    assert!(matches!(shell.port.receive(&mut shell.buffer, 1000), Received::Ignored("wrong_sender")));
    assert!(!shell.rx.connected());
    shell.finish();
}

/// The cap is the port's, not the caller's: a loop that calls `receive` as fast as it can
/// on a closed port (each call returns at once) uses about the budget's share of a core.
#[test]
#[cfg_attr(
    not(feature = "timing-tests"),
    ignore = "timing-sensitive (thread CPU share against the wall clock): cargo test -p native-surface --features timing-tests"
)]
fn receive_enforces_the_cpu_cap() {
    let _lock = lock();
    const BUDGET: u64 = 200_000; // 2.4% of a 120 Hz period
    let mut shell = Shell::new(std::process::id(), BUDGET);
    shell.port.close();
    let (start, cpu_start) = (now_ns(), thread_cpu_ns());
    let mut calls = 0u64;
    while now_ns() - start < 300_000_000 {
        assert!(matches!(shell.port.receive(&mut shell.buffer, 0), Received::Fatal("channel_closed")));
        calls += 1;
    }
    let share = (thread_cpu_ns() - cpu_start) as f64 / (now_ns() - start) as f64;
    println!(
        "{{\"calls\":{calls},\"share\":{share:.4},\"cap_share\":{:.4},\"throttled\":{}}}",
        shell.port.cap_share(),
        shell.port.throttled()
    );
    assert!(shell.port.throttled() > 0, "the cap never throttled a busy loop");
    assert!(
        share < 0.10,
        "a busy receive loop used {:.1}% of a core against a {:.1}% cap",
        share * 100.0,
        shell.port.cap_share() * 100.0
    );
    shell.finish();
}
