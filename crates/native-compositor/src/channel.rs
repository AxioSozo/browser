//! One host's surface channel (engine-surface-v2 §3): the receive thread, the receiver
//! state machine, the outbox, and the buffers the receiver accepted.
//!
//! - **One thread per channel** (§7.4): it reads only this host, through the transport's
//!   capped receive call (`mach_shell::ShellPort`, `fd::ShellSocket`), validates every
//!   handle, and hands each message to the receiver under the channel's lock. The actions
//!   of one receiver call are one transaction in [`Shared::queue`].
//! - **The compositor thread** drains the queue once per refresh, applies the actions, and
//!   makes the shell's calls (bind, commit, first_paint, close) on the same receiver under
//!   the same lock, so the queue keeps the order of every call.
//! - **Nothing goes to the host before CONNECTED** (§3.1 step 5: CONNECTED is the shell's
//!   first message): a TARGET_CONFIG for a target bound before the host connected waits in
//!   [`Shared::early`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use native_engine::channel::Wake;
use native_engine::{HostId, SurfaceEnd};
use native_surface::outbox::{Attempt, Outbox};
use native_surface::state::{Action, Ledger, Limits, Receiver};
use native_surface::wire::{Msg, Release};

use crate::buffers::Imported;

/// Most messages queued for a host that does not drain (§3.1 step 7).
pub const OUTBOX_LIMIT: usize = 256;

/// The actions of one receiver call, and when it happened.
pub struct Txn {
    pub actions: Vec<Action>,
    pub at_ns: u64,
}

pub struct Shared {
    pub rx: Receiver,
    pub outbox: Outbox,
    sender: Sender,
    /// Shell messages that wait for CONNECTED.
    early: Vec<Msg>,
    pub queue: Vec<Txn>,
    pub buffers: HashMap<(u64, u32), Arc<Imported>>,
    /// When the receive thread read each FRAME (for presentation timing).
    pub frame_received: HashMap<(u64, u64), u64>,
    /// Frames waiting for their dma-buf fences (Linux): polled, never waited on (§7.5).
    #[cfg(target_os = "linux")]
    pub fences: Vec<(u64, u64, std::os::fd::OwnedFd)>,
    /// The receive thread ended (closed, failed, or stopped).
    pub ended: bool,
}

enum Sender {
    #[cfg(target_os = "macos")]
    Port(u32),
    #[cfg(target_os = "linux")]
    Socket(std::os::fd::OwnedFd),
    None,
}

fn attempt(sender: &Sender, seq: u64, msg: &Msg) -> Attempt {
    match sender {
        #[cfg(target_os = "macos")]
        Sender::Port(port) => native_surface::mach_shell::attempt_with(*port, seq, msg, &[]),
        #[cfg(target_os = "linux")]
        Sender::Socket(socket) => {
            use std::os::fd::AsRawFd;
            let Ok(encoded) = native_surface::wire::encode(seq, msg) else { return Attempt::Failed("shell_encode") };
            match native_surface::fd::send(socket.as_raw_fd(), encoded.as_bytes(), &[], true) {
                Ok(()) => Attempt::Sent,
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => Attempt::Full,
                Err(_) => Attempt::Failed("host_socket_dead"),
            }
        }
        Sender::None => Attempt::Failed("not_connected"),
    }
}

impl Shared {
    /// Sends `msg` in order; before CONNECTED it waits. A host that does not drain fails
    /// the channel (`host_not_draining`).
    pub fn send(&mut self, msg: Msg) {
        if !self.rx.connected() || matches!(self.sender, Sender::None) {
            if self.rx.failure().is_none() {
                self.early.push(msg);
            }
            return;
        }
        if self.rx.failure().is_some() {
            return;
        }
        let sender = &self.sender;
        if let Err(failure) = self.outbox.push(msg, |seq, msg| attempt(sender, seq, msg)) {
            self.rx.transport_failed(failure.0);
        }
    }

    pub fn flush(&mut self) {
        if self.rx.failure().is_some() || matches!(self.sender, Sender::None) {
            return;
        }
        let sender = &self.sender;
        if let Err(failure) = self.outbox.flush(|seq, msg| attempt(sender, seq, msg)) {
            self.rx.transport_failed(failure.0);
        }
    }

    fn connected_now(&mut self) {
        for msg in std::mem::take(&mut self.early) {
            self.send(msg);
        }
    }

    /// Queues the actions of one receiver call (the compositor applies them together).
    ///
    /// A buffer the receiver dropped leaves the map here, at once and under the lock that
    /// registrations take: the map follows the order of the host's messages, so a
    /// BUFFER_REMOVE followed by a BUFFER_ADD of the same id (one refresh or not) leaves the
    /// new buffer in place (§6.2). Frames on screen hold their buffer by `Arc`.
    pub fn push(&mut self, actions: Vec<Action>, at_ns: u64) {
        self.forget_dropped(&actions);
        if !actions.is_empty() {
            self.queue.push(Txn { actions, at_ns });
        }
    }

    /// Takes the buffers the receiver dropped in `actions` out of the map. Every receiver
    /// output goes through here, whether it is queued (`push`) or applied at once (teardown,
    /// a frame retired before it reached a scene, a signalled fence): `apply` itself never
    /// removes a buffer, so a re-registered id is not lost (§6.2).
    pub fn forget_dropped(&mut self, actions: &[Action]) {
        for action in actions {
            if let Action::DropBuffer { target, buffer_id } = action {
                self.buffers.remove(&(*target, *buffer_id));
            }
        }
    }

    /// RELEASE for a frame (the receiver decided it; exactly once per accepted frame).
    pub fn release(&mut self, target: u64, frame_id: u64, buffer_id: u32) {
        #[cfg(target_os = "linux")]
        self.fences.retain(|(t, f, _)| !(*t == target && *f == frame_id));
        self.send(Msg::Release(Release { target, frame_id, buffer_id, flags: 0 }));
    }
}

/// The compositor's clock: nanoseconds since `epoch`.
pub fn ns_since(epoch: Instant) -> u64 {
    epoch.elapsed().as_nanos() as u64
}

pub struct Channel {
    pub host: HostId,
    pub identity: u32,
    pub pid: u32,
    pub shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    thread: Option<JoinHandle<native_surface::mach_shell::ShellPort>>,
    #[cfg(target_os = "linux")]
    thread: Option<JoinHandle<()>>,
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            // The port (macOS) outlives every send from the compositor thread: it is
            // dropped here, after the join, with the channel.
            let _ = thread.join();
        }
    }
}

impl Channel {
    /// Opens the receiver for `end` on the process ledger and starts its receive thread.
    /// `Err`: the ledger has no room for another channel (`shell_budget_exhausted`).
    pub fn open(
        end: SurfaceEnd,
        ledger: &Arc<Ledger>,
        limits: Limits,
        capabilities: u64,
        epoch: Instant,
        wake: Arc<Wake>,
    ) -> Result<Channel, &'static str> {
        let spawned_ns = epoch.elapsed().saturating_sub(end.spawned_at.elapsed()).as_nanos() as u64;
        let rx = match Receiver::open(ledger, limits, end.token, end.pid, capabilities) {
            Ok(rx) => rx
                .for_identity(end.slot.identity)
                .spawned_at(spawned_ns)
                .remote_layer(end.presentation == native_engine::schema::Presentation::RemoteLayer),
            Err(failure) => {
                #[cfg(target_os = "macos")]
                native_surface::mach::destroy_receive_right(end.service);
                return Err(failure.0);
            }
        };
        let shared = Arc::new(Mutex::new(Shared {
            rx,
            outbox: Outbox::new(OUTBOX_LIMIT),
            sender: Sender::None,
            early: Vec::new(),
            queue: Vec::new(),
            buffers: HashMap::new(),
            frame_received: HashMap::new(),
            #[cfg(target_os = "linux")]
            fences: Vec::new(),
            ended: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (host, identity, pid) = (end.host, end.slot.identity, end.pid);
        let thread = {
            let (shared, stop) = (shared.clone(), stop.clone());
            #[cfg(target_os = "macos")]
            {
                let port = native_surface::mach_shell::ShellPort::new(end.service, end.pid, 1_000_000, 1_000_000);
                std::thread::Builder::new()
                    .name(format!("surface-{}", host.0))
                    .spawn(move || mac::run(port, shared, stop, epoch, wake))
                    .map_err(|_| "surface_thread")?
            }
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsFd;
                let sender = end.socket.as_fd().try_clone_to_owned().map_err(|_| "surface_dup")?;
                shared.lock().unwrap().sender = Sender::Socket(sender);
                let socket = native_surface::fd::ShellSocket::new(end.socket, end.pid, 1_000_000, 1_000_000);
                std::thread::Builder::new()
                    .name(format!("surface-{}", host.0))
                    .spawn(move || linux::run(socket, end.pid, shared, stop, epoch, wake))
                    .map_err(|_| "surface_thread")?
            }
        };
        Ok(Channel { host, identity, pid, shared, stop, thread: Some(thread) })
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use native_surface::mach::{self, ReceiveBuffer, Received};
    use native_surface::mach_shell::ShellPort;

    #[cfg(test)]
    mod tests;

    // BUFFER_ADD already owns its send right. The first lookup in a new
    // process can take much longer than a refresh. It only needs the decoded
    // message, so keep the channel usable for input, resize and close. This
    // thread still delivers messages in order, one at a time.
    fn import(
        received: &Received,
    ) -> Option<Result<(mach::Surface, native_surface::state::HandleFacts), &'static str>> {
        let Received::Message { envelope, ports, .. } = received else { return None };
        let Msg::BufferAdd(add) = &envelope.msg else { return None };
        #[cfg(all(feature = "offline-gecko-reopen", debug_assertions))]
        let start = mach::now_ns();
        let result = mach::validate_surface(ports[0], add);
        #[cfg(all(feature = "offline-gecko-reopen", debug_assertions))]
        {
            static FIRST: std::sync::Once = std::sync::Once::new();
            FIRST.call_once(|| {
                let end = mach::now_ns();
                if std::env::var_os("AXIO_LAB_COLD_GRAPHICS").is_some() && result.is_ok() {
                    eprintln!("AXIMPORT start_ns={start} end_ns={end}");
                }
            });
        }
        Some(result)
    }

    fn register(s: &mut Shared, before: usize, imported: Imported, out: &mut Vec<Action>) {
        let key = (imported.add.target, imported.add.buffer_id);
        if s.rx.buffer_count() > before {
            s.buffers.insert(key, Arc::new(imported));
        } else {
            // A close overtook the lookup. DropBuffer now refers to the
            // incoming handle (released here), not a previous presentation
            // with the same id still waiting for the compositor to retire it.
            out.retain(|a| !matches!(a, Action::DropBuffer { target, buffer_id } if (*target, *buffer_id) == key));
        }
    }

    pub fn run(
        mut port: ShellPort,
        shared: Arc<Mutex<Shared>>,
        stop: Arc<AtomicBool>,
        epoch: Instant,
        wake: Arc<Wake>,
    ) -> ShellPort {
        let mut buffer = Box::<ReceiveBuffer>::default();
        while !stop.load(Ordering::Relaxed) {
            let received = port.receive(&mut buffer, 50);
            let quiet = matches!(received, Received::Ignored(_) | Received::TimedOut);
            let imported = import(&received);
            let now = ns_since(epoch);
            let mut out = Vec::new();
            let mut guard = shared.lock().unwrap();
            let s = &mut *guard;
            let failed_before = s.rx.failure().is_some();
            match received {
                Received::Message { envelope, ports, .. } => match &envelope.msg {
                    Msg::Connect(_) => {
                        let accepted = port.accept(&mut s.rx, &envelope, ports, now, &mut s.outbox, &mut out);
                        if accepted.is_ok() {
                            s.sender = Sender::Port(port.host());
                            s.connected_now();
                        }
                    }
                    Msg::BufferAdd(add) => match imported.expect("decoded BUFFER_ADD has one import result") {
                        Ok((surface, facts)) => {
                            let before = s.rx.buffer_count();
                            let delivered = port.deliver(&mut s.rx, &envelope, Some(facts), now, &mut out);
                            if delivered.is_ok() {
                                register(s, before, Imported { add: add.clone(), surface }, &mut out);
                            }
                        }
                        Err(reason) => {
                            port.close();
                            s.rx.transport_failed(reason);
                        }
                    },
                    msg => {
                        if let Msg::Frame(frame) = msg {
                            s.frame_received.insert((frame.target, frame.frame_id), now);
                        }
                        for name in ports {
                            mach::deallocate(name);
                        }
                        let _ = port.deliver(&mut s.rx, &envelope, None, now, &mut out);
                    }
                },
                Received::DeadName(_) => {
                    port.close();
                    s.rx.transport_failed("host_died");
                }
                Received::Fatal(reason) => {
                    port.close();
                    s.rx.transport_failed(reason);
                }
                Received::Ignored(_) | Received::TimedOut => {}
            }
            // A receiver that failed (the CONNECT deadline, a fault the compositor found,
            // the host's exit) closes the channel: the port and the receiver fail together
            // (§3.1), and the service name goes with the port.
            if s.rx.failure().is_some() {
                port.close();
            }
            let news = !quiet || !out.is_empty() || s.rx.failure().is_some() != failed_before;
            s.push(out, now);
            let done = port.closed();
            if done {
                s.ended = true;
            }
            drop(guard);
            // Waiters (the GPUI window's idle loop) wake only for news: a receive timeout
            // with nothing received and nothing changed rings nothing.
            if news || done {
                wake.notify();
            }
            if done {
                break;
            }
        }
        shared.lock().unwrap().ended = true;
        port
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use native_surface::fd::{self, Received, ShellSocket};
    use native_surface::wire::Connected;

    pub fn run(
        mut socket: ShellSocket,
        pid: u32,
        shared: Arc<Mutex<Shared>>,
        stop: Arc<AtomicBool>,
        epoch: Instant,
        wake: Arc<Wake>,
    ) {
        while !stop.load(Ordering::Relaxed) {
            let mut poll = libc::pollfd { fd: socket.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd on this stack frame.
            unsafe { libc::poll(&mut poll, 1, 50) };
            let received = socket.receive(true);
            let quiet = matches!(received, Received::Ignored(_) | Received::WouldBlock);
            let now = ns_since(epoch);
            let mut out = Vec::new();
            let mut guard = shared.lock().unwrap();
            let s = &mut *guard;
            let failed_before = s.rx.failure().is_some();
            let mut done = false;
            match received {
                Received::Message { envelope, fds, .. } => match &envelope.msg {
                    Msg::Connect(_) => {
                        if s.rx.on_message(&envelope, pid, None, now, &mut out).is_ok() {
                            // CONNECTED is the shell's first message (§3.1, §3.2).
                            if let Some(at) = out.iter().position(|a| matches!(a, Action::SendConnected { .. })) {
                                let Action::SendConnected { capabilities, version_minor } = out.remove(at) else {
                                    unreachable!()
                                };
                                let connected = Msg::Connected(Connected {
                                    version_major: native_surface::wire::VERSION_MAJOR,
                                    version_minor,
                                    capabilities,
                                });
                                let sender = &s.sender;
                                match s.outbox.push(connected, |seq, msg| attempt(sender, seq, msg)) {
                                    Ok(()) => s.connected_now(),
                                    Err(failure) => {
                                        s.rx.transport_failed(failure.0);
                                    }
                                }
                            }
                        }
                    }
                    Msg::BufferAdd(add) => match fd::validate_buffer(fds, add) {
                        Ok((buffer, facts)) => {
                            let before = s.rx.buffer_count();
                            let delivered = s.rx.on_message(&envelope, pid, Some(facts), now, &mut out);
                            s.push(std::mem::take(&mut out), now);
                            if delivered.is_ok() && s.rx.buffer_count() > before {
                                let imported = Imported { add: add.clone(), buffer };
                                s.buffers.insert((add.target, add.buffer_id), Arc::new(imported));
                            }
                        }
                        Err(reason) => {
                            s.rx.transport_failed(reason);
                        }
                    },
                    msg => {
                        if let Msg::Frame(frame) = msg {
                            s.frame_received.insert((frame.target, frame.frame_id), now);
                        }
                        drop(fds);
                        let _ = s.rx.on_message(&envelope, pid, None, now, &mut out);
                    }
                },
                Received::Closed => {
                    s.rx.transport_failed("host_died");
                    done = true;
                }
                Received::Fatal(reason) => {
                    s.rx.transport_failed(reason);
                    done = true;
                }
                Received::Ignored(_) | Received::WouldBlock => {}
            }
            done |= s.rx.failure().is_some();
            let news = !quiet || !out.is_empty() || s.rx.failure().is_some() != failed_before;
            s.push(out, now);
            if done {
                s.ended = true;
            }
            drop(guard);
            // Waiters (the GPUI window's idle loop) wake only for news: a poll timeout with
            // nothing received and nothing changed rings nothing.
            if news || done {
                wake.notify();
            }
            if done {
                break;
            }
        }
        shared.lock().unwrap().ended = true;
    }
}
