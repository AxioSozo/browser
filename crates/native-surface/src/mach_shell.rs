//! Shell side of one macOS channel (contracts/engine-surface-v2.md §3.1, §7.4).
//!
//! [`ShellPort`] owns the channel's receive rights and is the only way the shell reads a
//! host. It does two things a caller must not be able to forget:
//!
//! - **The handshake (§3.1 steps 4–5)** in one call, [`ShellPort::accept`], in the order
//!   the contract requires: the receiver checks token, pid and version; the whole audit
//!   token of that CONNECT is pinned; a private port is allocated and the host's reply port
//!   watched for death; CONNECTED goes out carrying the private port; only then is the
//!   bootstrap-registered service port destroyed. Before `accept` only the spawned pid is
//!   read; after it only the pinned audit token.
//! - **The CPU cap (§7.4)** in every receive: [`ShellPort::receive_raw`] charges the calling
//!   thread's CPU time since the previous call to the channel's [`CpuCap`] and sleeps to the
//!   next period once the period's budget is spent, before it reads the next message. A
//!   loop that reads this port therefore cannot spend more than `budget / period` of a core
//!   on it, whatever the host sends, and whatever the loop does with the messages. One cap
//!   per channel, read on its own thread (contract §7.4): the cap sleeps the thread, so
//!   two `ShellPort`s on one thread share each other's sleeps, and a busy host would
//!   delay its neighbour's frames (the thread as a whole still stays within one budget).
//!
//! After the receiver failed the channel, [`ShellPort::close`] (called by
//! [`ShellPort::deliver`] on a failure) destroys the receive rights: the host's sends fail,
//! and a loop that keeps calling `receive_raw` gets `Fatal("channel_closed")`, still capped.

use mach2::message::MACH_MSG_TYPE_MAKE_SEND;
use mach2::port::{mach_port_t, MACH_PORT_NULL};

use crate::cap::CpuCap;
use crate::mach::{self, Peer, RawReceived, ReceiveBuffer, Received};
use crate::outbox::{Attempt, Outbox};
use crate::state::{Action, Disposition, Failure, HandleFacts, Receiver};
use crate::wire::{self, Connected, Direction, Envelope, Msg, VERSION_MAJOR};

/// Queue limit of the service port and the private port (§3.1).
pub const QUEUE_LIMIT: u32 = 1024;

#[derive(Debug)]
pub struct ShellPort {
    /// The bootstrap-registered receive right; NULL once CONNECTED went out.
    service: mach_port_t,
    /// The channel's private receive right; NULL before CONNECT.
    private: mach_port_t,
    /// Send right to the host's reply port (from CONNECT); NULL before.
    host: mach_port_t,
    peer: Peer,
    /// Audit token of the message `receive_raw` returned last.
    last_audit: Option<[u32; 8]>,
    period_ns: u64,
    budget_ns: u64,
    /// Started on the first receive, on the receiving thread (thread CPU clocks are per
    /// thread).
    cap: Option<CpuCap>,
    closed: bool,
}

impl ShellPort {
    /// `service`: the receive right from [`mach::check_in`] (owned from now on);
    /// `host_pid`: the pid the shell spawned; the receive thread may use `budget_ns` of CPU
    /// per `period_ns` on this channel (a thread that is not real-time passes
    /// `budget_ns == period_ns`).
    pub fn new(service: mach_port_t, host_pid: u32, period_ns: u64, budget_ns: u64) -> ShellPort {
        assert!(period_ns > 0 && budget_ns <= period_ns, "CPU cap: budget must fit the period");
        ShellPort {
            service,
            private: MACH_PORT_NULL,
            host: MACH_PORT_NULL,
            peer: Peer::from(host_pid),
            last_audit: None,
            period_ns,
            budget_ns,
            cap: None,
            closed: false,
        }
    }

    /// The port messages are read from: the service port until CONNECTED went out, then
    /// the private port. Private to the crate: [`ShellPort::receive_raw`] is the only way
    /// the shell reads a host, so every read is capped and checked against the pinned token.
    fn port(&self) -> mach_port_t {
        if self.private != MACH_PORT_NULL && self.service == MACH_PORT_NULL {
            self.private
        } else {
            self.service
        }
    }

    /// Send right to the host's reply port (NULL before [`ShellPort::accept`]).
    pub fn host(&self) -> mach_port_t {
        self.host
    }

    pub fn peer(&self) -> Peer {
        self.peer
    }

    pub fn audit_pinned(&self) -> bool {
        self.peer.audit.is_some()
    }

    pub fn connected(&self) -> bool {
        self.private != MACH_PORT_NULL && self.service == MACH_PORT_NULL
    }

    pub fn closed(&self) -> bool {
        self.closed
    }

    /// Periods in which the cap ran out and the receive thread slept early.
    pub fn throttled(&self) -> u64 {
        self.cap.map_or(0, |cap| cap.throttled)
    }

    /// Largest share of a core this port lets its receive thread spend.
    pub fn cap_share(&self) -> f64 {
        self.budget_ns as f64 / self.period_ns as f64
    }

    fn charge(&mut self) {
        let (now, cpu) = (mach::now_ns(), mach::thread_cpu_ns());
        let cap = self.cap.get_or_insert_with(|| CpuCap::new(self.period_ns, self.budget_ns, now, cpu));
        if let Some(deadline) = cap.charge(now, cpu) {
            mach::sleep_until_ns(deadline);
        }
    }

    /// Charges the CPU cap, then receives one message authenticated against the spawned
    /// pid (before CONNECT) or the pinned audit token (after).
    pub fn receive_raw(&mut self, buffer: &mut ReceiveBuffer, timeout_ms: u32) -> RawReceived {
        self.charge();
        self.last_audit = None;
        if self.closed {
            return RawReceived::Fatal("channel_closed");
        }
        let received = mach::receive_raw(self.port(), buffer, self.peer, timeout_ms);
        if let RawReceived::Message(raw) = &received {
            self.last_audit = Some(raw.audit);
        }
        received
    }

    /// [`ShellPort::receive_raw`] plus the engine-surface-v2 decode (host to shell).
    pub fn receive(&mut self, buffer: &mut ReceiveBuffer, timeout_ms: u32) -> Received {
        let raw = match self.receive_raw(buffer, timeout_ms) {
            RawReceived::Message(raw) => raw,
            RawReceived::DeadName(name) => return Received::DeadName(name),
            RawReceived::Ignored(reason) => return Received::Ignored(reason),
            RawReceived::Fatal(reason) => return Received::Fatal(reason),
            RawReceived::TimedOut => return Received::TimedOut,
        };
        match mach::decode_raw(buffer, &raw, Direction::HostToShell) {
            Ok(envelope) => Received::Message { envelope, ports: raw.ports, bytes: raw.size },
            Err(reason) => Received::Fatal(reason),
        }
    }

    /// §3.1 steps 4–5 for the CONNECT that [`ShellPort::receive`] (or `receive_raw` plus
    /// [`mach::decode_raw`]) just returned, with its `ports` (owned from here on):
    ///
    /// 1. the receiver checks pid, token (constant time, then zeroed) and version;
    /// 2. the whole audit token of this message is pinned;
    /// 3. a private receive right is allocated and the reply port watched for death;
    /// 4. CONNECTED goes out first on `outbox` with `MAKE_SEND` of the private port;
    /// 5. the service port is destroyed; from now on only the private port is read.
    ///
    /// Any failure closes the port and fails the receiver (§3.1: a failure at any step
    /// closes the channel). The receiver's other actions go to `out`.
    pub fn accept(
        &mut self,
        rx: &mut Receiver,
        envelope: &Envelope,
        ports: Vec<mach_port_t>,
        now_ns: u64,
        outbox: &mut Outbox,
        out: &mut Vec<Action>,
    ) -> Result<(), Failure> {
        let audit = self.last_audit.take();
        let fail = |port: &mut ShellPort, rx: &mut Receiver, ports: &[mach_port_t], reason: &'static str| {
            for name in ports {
                mach::deallocate(*name);
            }
            port.close();
            Err(rx.transport_failed(reason))
        };
        if !matches!(envelope.msg, Msg::Connect(_)) || ports.len() != 1 {
            return fail(self, rx, &ports, "not_connect");
        }
        if self.host != MACH_PORT_NULL || self.closed {
            return fail(self, rx, &ports, "duplicate_connect");
        }
        let Some(audit) = audit.filter(|audit| audit[5] == self.peer.pid) else {
            return fail(self, rx, &ports, "unauthenticated_connect");
        };
        let mut actions = Vec::new();
        if let Err(failure) = rx.on_message(envelope, self.peer.pid, None, now_ns, &mut actions) {
            return fail(self, rx, &ports, failure.0);
        }
        self.host = ports[0];
        self.peer = Peer::pinned(audit);
        let private = match mach::private_port(QUEUE_LIMIT) {
            Ok(right) => right.into_raw(),
            Err(_) => return Err(self.fail_after_connect(rx, "private_port")),
        };
        self.private = private;
        if mach::watch_dead_name(self.host, private).is_err() {
            return Err(self.fail_after_connect(rx, "host_died"));
        }
        let Some(at) = actions.iter().position(|a| matches!(a, Action::SendConnected { .. })) else {
            return Err(self.fail_after_connect(rx, "connected_missing"));
        };
        let Action::SendConnected { capabilities, version_minor } = actions.remove(at) else { unreachable!() };
        let connected = Msg::Connected(Connected { version_major: VERSION_MAJOR, version_minor, capabilities });
        if outbox.last_seq() != 0 || outbox.queued() != 0 {
            return Err(self.fail_after_connect(rx, "connected_not_first"));
        }
        let host = self.host;
        let sent =
            outbox.push(connected, |seq, msg| attempt_with(host, seq, msg, &[(private, MACH_MSG_TYPE_MAKE_SEND)]));
        if sent.is_err() || outbox.queued() != 0 {
            // A host that does not take CONNECTED at once is not waited for.
            return Err(self.fail_after_connect(rx, "connected_not_sent"));
        }
        // The service name is visible to every process of the user: gone from now on.
        mach::destroy_receive_right(self.service);
        self.service = MACH_PORT_NULL;
        out.append(&mut actions);
        Ok(())
    }

    fn fail_after_connect(&mut self, rx: &mut Receiver, reason: &'static str) -> Failure {
        self.close();
        rx.transport_failed(reason)
    }

    /// Hands an authenticated, decoded message to the receiver as the host's. If the
    /// receiver fails the channel, the port is closed (nothing more is read from it).
    pub fn deliver(
        &mut self,
        rx: &mut Receiver,
        envelope: &Envelope,
        facts: Option<HandleFacts>,
        now_ns: u64,
        out: &mut Vec<Action>,
    ) -> Result<Disposition, Failure> {
        if matches!(envelope.msg, Msg::Connect(_)) && !self.connected() {
            // CONNECT goes through `accept`, never straight to the receiver.
            self.close();
            return Err(rx.transport_failed("connect_needs_accept"));
        }
        let result = rx.on_message(envelope, self.peer.pid, facts, now_ns, out);
        if result.is_err() {
            self.close();
        }
        result
    }

    /// One non-blocking send to the host (the outbox's transport, §3.1 step 7).
    pub fn attempt(&self, seq: u64, msg: &Msg) -> Attempt {
        attempt_with(self.host, seq, msg, &[])
    }

    /// The channel failed or ended: destroy every receive right. Senders find a dead
    /// port; the reply port's send right is kept until drop (the crash panel may still
    /// show the last frame).
    pub fn close(&mut self) {
        for port in [&mut self.service, &mut self.private] {
            if *port != MACH_PORT_NULL {
                mach::destroy_receive_right(*port);
                *port = MACH_PORT_NULL;
            }
        }
        self.closed = true;
    }
}

impl Drop for ShellPort {
    fn drop(&mut self) {
        self.close();
        if self.host != MACH_PORT_NULL {
            mach::deallocate(self.host);
            self.host = MACH_PORT_NULL;
        }
    }
}

/// One zero-timeout send of `msg` to `host` with `ports` attached.
pub fn attempt_with(host: mach_port_t, seq: u64, msg: &Msg, ports: &[(mach_port_t, u32)]) -> Attempt {
    let Ok(encoded) = wire::encode(seq, msg) else {
        return Attempt::Failed("shell_encode");
    };
    match mach::send(host, encoded.as_bytes(), ports, 0) {
        0 => Attempt::Sent,
        mach2::message::MACH_SEND_TIMED_OUT => Attempt::Full,
        _ => Attempt::Failed("host_port_dead"),
    }
}
