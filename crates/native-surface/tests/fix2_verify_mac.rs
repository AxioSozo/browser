//! Re-verification of fix round 2 (docs/native/reviews/surface-v2-fix2-verify.md), macOS
//! transport: variations of the library handshake (`ShellPort::accept`) and of the
//! per-channel CPU cap that `tests/fix2_mac.rs` does not cover.
//!
//! Tests marked `#[ignore]` FAIL at 5b2db62c2; the reason names the gap.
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

fn connect(seq: u64) -> Vec<u8> {
    let msg = Msg::Connect(Connect {
        token: TOKEN,
        host_pid: std::process::id(),
        version_major: VERSION_MAJOR,
        version_minor: 0,
        capabilities: CAPS_MASK,
    });
    encode(seq, &msg).unwrap().as_bytes().to_vec()
}

fn beat(seq: u64) -> Vec<u8> {
    encode(seq, &Msg::Heartbeat(Heartbeat { sequence: seq, host_time_ns: 0 })).unwrap().as_bytes().to_vec()
}

struct Shell {
    port: ShellPort,
    rx: Receiver,
    service: mach_port_t,
    buffer: Box<ReceiveBuffer>,
}

impl Shell {
    fn new(budget: u64) -> Shell {
        let me = std::process::id();
        let service = allocate_receive_port(16).unwrap();
        assert_eq!(make_send(service), 0);
        Shell {
            port: ShellPort::new(service, me, PERIOD, budget),
            rx: Receiver::new(Limits::default(), TOKEN, me, CAPS_MASK),
            service,
            buffer: Box::default(),
        }
    }

    fn accept_next(&mut self) -> Result<Vec<Action>, Failure> {
        let Received::Message { envelope, ports, .. } = self.port.receive(&mut self.buffer, 1000) else {
            panic!("CONNECT not received");
        };
        let (mut outbox, mut out) = (Outbox::new(256), Vec::new());
        self.port.accept(&mut self.rx, &envelope, ports, now_ns(), &mut outbox, &mut out)?;
        Ok(out)
    }
}

/// A host that does not take CONNECTED at once (its reply port's queue is full) is not
/// waited for: the handshake fails, the receiver is failed, both receive rights are gone,
/// and nothing leaks, also not the private port and the send right made for CONNECTED.
/// Repeated, so a leak of one port name per attempt shows in the task's name count.
#[test]
fn a_host_that_does_not_take_connected_fails_the_handshake_without_a_leak() {
    let _lock = lock();
    const ROUNDS: usize = 64;
    let names_before = port_name_count();
    for _ in 0..ROUNDS {
        let mut shell = Shell::new(PERIOD);
        let reply = allocate_receive_port(1).unwrap();
        assert_eq!(make_send(reply), 0);
        assert_eq!(send(reply, &beat(1), &[], 0), 0, "fill the reply port's queue of one");
        assert_eq!(send(shell.service, &connect(1), &[(reply, MACH_MSG_TYPE_MAKE_SEND)], 1000), 0);
        assert_eq!(shell.accept_next(), Err(Failure("connected_not_sent")));
        assert_eq!(shell.rx.failure(), Some(Failure("connected_not_sent")));
        assert!(shell.port.closed() && !shell.port.connected());
        assert_ne!(port_refs(shell.service, MACH_PORT_RIGHT_RECEIVE), 1, "the service port outlived the failure");
        assert!(matches!(shell.port.receive(&mut shell.buffer, 0), Received::Fatal("channel_closed")));
        let Shell { port, service, .. } = shell;
        drop(port);
        assert_eq!(port_refs(reply, MACH_PORT_RIGHT_SEND), 1, "the shell's right to the reply port leaked");
        deallocate(service);
        deallocate(reply);
        destroy_receive_right(reply);
    }
    let leaked = port_name_count().saturating_sub(names_before);
    println!("{{\"rounds\":{ROUNDS},\"port_names_before\":{names_before},\"grown_by\":{leaked}}}");
    assert!(leaked < ROUNDS / 4, "{leaked} port names left after {ROUNDS} failed handshakes");
}

/// A CONNECT that carries two rights never reaches `accept`: the transport's handle count
/// refuses it and destroys the message, so both rights are released and nothing is pinned.
#[test]
fn a_connect_with_two_ports_is_refused_and_both_rights_released() {
    let _lock = lock();
    let mut shell = Shell::new(PERIOD);
    let (reply, extra) = (allocate_receive_port(4).unwrap(), allocate_receive_port(4).unwrap());
    let rights = [(reply, MACH_MSG_TYPE_MAKE_SEND), (extra, MACH_MSG_TYPE_MAKE_SEND)];
    assert_eq!(send(shell.service, &connect(1), &rights, 1000), 0);
    assert!(matches!(shell.port.receive(&mut shell.buffer, 1000), Received::Fatal("handle_count")));
    assert!(!shell.port.audit_pinned() && !shell.port.connected() && !shell.rx.connected());
    for port in [reply, extra] {
        assert_eq!(port_refs(port, MACH_PORT_RIGHT_SEND), 0, "a right of the refused CONNECT leaked");
        destroy_receive_right(port);
    }
    let Shell { port, service, .. } = shell;
    drop(port);
    deallocate(service);
}

/// Connected shell plus the host's send right to the private port.
fn connected() -> (Shell, mach_port_t, mach_port_t) {
    let me = std::process::id();
    let mut shell = Shell::new(PERIOD);
    let reply = allocate_receive_port(16).unwrap();
    assert_eq!(send(shell.service, &connect(1), &[(reply, MACH_MSG_TYPE_MAKE_SEND)], 1000), 0);
    shell.accept_next().expect("handshake");
    let Received::Message { ports, .. } = receive(reply, &mut shell.buffer, me, Direction::ShellToHost, 1000) else {
        panic!("CONNECTED not received");
    };
    (shell, reply, ports[0])
}

/// Contract 3.1: "A failure at any step closes the channel." A connected host sends a
/// second CONNECT on the private port and the shell's loop hands it to `accept`, as it
/// does for every CONNECT. The port closes and the second reply right is released; the
/// receiver must be failed too, or the shell keeps treating the host's tabs as live
/// (ticks, input) on a channel it no longer reads.
#[test]
fn a_second_connect_through_accept_fails_the_receiver_too() {
    let _lock = lock();
    let (mut shell, reply, private) = connected();
    let second = allocate_receive_port(4).unwrap();
    assert_eq!(send(private, &connect(2), &[(second, MACH_MSG_TYPE_MAKE_SEND)], 1000), 0);
    assert_eq!(shell.accept_next(), Err(Failure("duplicate_connect")));
    assert!(shell.port.closed());
    assert_eq!(port_refs(second, MACH_PORT_RIGHT_SEND), 0, "the second reply right leaked");
    let failure = shell.rx.failure();
    let Shell { port, service, .. } = shell;
    drop(port);
    deallocate(private);
    deallocate(service);
    destroy_receive_right(reply);
    destroy_receive_right(second);
    assert!(failure.is_some(), "the port is closed and the receiver still counts the channel as live");
}

/// The same second CONNECT through `deliver` (the other path a loop can take) is fatal in
/// the receiver and closes the port.
#[test]
fn a_second_connect_through_deliver_is_fatal() {
    let _lock = lock();
    let (mut shell, reply, private) = connected();
    let second = allocate_receive_port(4).unwrap();
    assert_eq!(send(private, &connect(2), &[(second, MACH_MSG_TYPE_MAKE_SEND)], 1000), 0);
    let Received::Message { envelope, ports, .. } = shell.port.receive(&mut shell.buffer, 1000) else {
        panic!("second CONNECT not received");
    };
    let mut out = Vec::new();
    assert_eq!(
        shell.port.deliver(&mut shell.rx, &envelope, None, now_ns(), &mut out),
        Err(Failure("duplicate_connect"))
    );
    assert!(shell.port.closed() && shell.rx.failure() == Some(Failure("duplicate_connect")));
    for port in ports {
        deallocate(port);
    }
    let Shell { port, service, .. } = shell;
    drop(port);
    deallocate(private);
    deallocate(service);
    destroy_receive_right(reply);
    destroy_receive_right(second);
}

/// Two channels served by one thread, each through its own capped port (contract 7.4:
/// "a thread that serves several channels holds one capped port per channel, so a
/// flooding host spends only its own channel's share"). Channel B is busy (20 receives
/// per loop, each returning at once), channel A is read once per loop and its host sends
/// nothing. Returns (A throttled, B throttled, thread CPU share, longest gap between two
/// reads of A in ns).
fn two_ports_one_thread() -> (u64, u64, f64, u64) {
    const BUDGET: u64 = 200_000; // 2.4% of a 120 Hz period
    let mut a = Shell::new(BUDGET);
    let mut b = Shell::new(BUDGET);
    b.port.close();
    let (start, cpu_start) = (now_ns(), thread_cpu_ns());
    let (mut last_a, mut longest_gap) = (start, 0u64);
    while now_ns() - start < 300_000_000 {
        assert!(matches!(a.port.receive(&mut a.buffer, 0), Received::TimedOut));
        let now = now_ns();
        longest_gap = longest_gap.max(now - last_a);
        last_a = now;
        for _ in 0..20 {
            assert!(matches!(b.port.receive(&mut b.buffer, 0), Received::Fatal("channel_closed")));
        }
    }
    let share = (thread_cpu_ns() - cpu_start) as f64 / (now_ns() - start) as f64;
    let result = (a.port.throttled(), b.port.throttled(), share, longest_gap);
    println!(
        "{{\"a_throttled\":{},\"b_throttled\":{},\"thread_share\":{share:.4},\"cap_share_each\":{:.4},\"longest_gap_between_reads_of_a_us\":{}}}",
        result.0,
        result.1,
        a.port.cap_share(),
        longest_gap / 1000
    );
    for shell in [a, b] {
        let Shell { port, service, .. } = shell;
        drop(port);
        deallocate(service);
    }
    result
}

/// What holds: however many capped ports one thread reads, the thread stays near one
/// budget (the caps charge the same thread clock, they do not add up). Which of the two
/// caps sleeps is arbitrary (both read the same clock), so the test asks only that one did.
#[test]
#[cfg_attr(
    not(feature = "timing-tests"),
    ignore = "timing-sensitive (thread CPU share against the wall clock): cargo test -p native-surface --features timing-tests"
)]
fn two_capped_ports_on_one_thread_stay_within_one_budget() {
    let _lock = lock();
    let (a_throttled, b_throttled, share, _) = two_ports_one_thread();
    assert!(a_throttled + b_throttled > 0, "neither cap engaged");
    assert!(share < 0.10, "two capped ports let one thread use {:.1}% of a core", share * 100.0);
}

/// What the contract claims and does not hold: a cap throttles by putting the thread to
/// sleep, so when the busy channel's cap runs out, the idle channel on the same thread is
/// not read until the next period either. Its frames wait up to a period (and longer under
/// load), exactly what "one cap per channel" was meant to prevent.
#[test]
#[ignore = "records a limit (contract §7.4): a capped port sleeps the whole thread, so the shell reads each channel on its own thread"]
fn a_busy_channel_does_not_delay_its_neighbour_on_the_same_thread() {
    let _lock = lock();
    let (a_throttled, b_throttled, _, longest_gap) = two_ports_one_thread();
    assert!(
        longest_gap < PERIOD / 4,
        "channel A (idle, 5% of the loop's work) waited {} us between two reads while B's cap slept the thread (throttled: A {a_throttled}, B {b_throttled})",
        longest_gap / 1000
    );
}
