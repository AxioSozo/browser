//! Linux bench: shell (receiver) and fake engine host (producer) over a SOCK_SEQPACKET
//! socketpair with SCM_RIGHTS / SCM_CREDENTIALS.
//!
//! `--storage shm` (default): sealed memfd buffers, registered once, handle-free frames.
//! `--storage dmabuf`: udmabuf dma-bufs over memfds (the closest a GPU-less box gets to
//! a GPU exporter); `--fences` adds an exported sync_file acquire fence per frame.
//! `--copy`: the copy baseline (WPE-shm / v1 pipe shape): the receiver copies the whole
//! frame out of shared memory before compositing it.
//!
//! The shell never waits on a fence: a dma-buf frame's fences (the explicit acquire fence
//! and the buffer's exported pending writes) join the receive loop's poll set, and the
//! frame is presented when they signal (the receiver fails the channel at 100 ms). The
//! model compositor reads the stamp at present and retires the frame it replaced then.

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use native_surface::fd::{self, Buffer, Received, WriteMapping};
use native_surface::outbox::{Attempt, Outbox};
use native_surface::state::{Action, Limits, Producer, ProducerTarget, Receiver};
use native_surface::stats::Samples;
use native_surface::wire::{self, *};
use std::result::Result;

use super::common::*;

const TARGET: u64 = 1;
const IDENTITY: u32 = 7;
const ORIGIN: u64 = 42;
const TICK_RING: usize = 1024;
/// The host end of the socketpair in the producer (dup'ed away to CLOEXEC at once).
const CHANNEL_FD: RawFd = 3;
/// A host waits this long for room in the socket before its send fails.
const HOST_SEND_TIMEOUT_MS: i32 = 1000;
/// CPU cap of a real-time receive thread per period.
const RT_BUDGET_NS: u64 = 500_000;

#[derive(Clone)]
struct Config {
    width: u32,
    height: u32,
    scale_120: u32,
    hz: u32,
    seconds: f64,
    warmup: f64,
    buffers: u32,
    storage: Storage,
    fences: bool,
    copy: bool,
    rt: bool,
    crash: bool,
    paint: u32,
}

impl Config {
    fn from(args: &Args) -> Config {
        Config {
            width: args.u32("width", 1920),
            height: args.u32("height", 1080),
            scale_120: args.u32("scale", 120),
            hz: args.u32("hz", 120),
            seconds: args.f64("seconds", 20.0),
            warmup: args.f64("warmup", 1.0),
            buffers: args.u32("buffers", 4),
            storage: if args.str("storage", "shm") == "dmabuf" { Storage::DmaBuf } else { Storage::Shm },
            fences: args.flag("fences"),
            copy: args.flag("copy"),
            rt: args.flag("rt"),
            crash: args.flag("crash"),
            paint: args.u32("paint", 64),
        }
    }
    fn logical(&self) -> (u32, u32) {
        (self.width * 120 / self.scale_120, self.height * 120 / self.scale_120)
    }
    fn stride(&self) -> u32 {
        (self.width * 4).div_ceil(64) * 64
    }
    fn bytes(&self) -> usize {
        (self.stride() as usize * self.height as usize).div_ceil(4096) * 4096
    }
    fn period_ns(&self) -> u64 {
        1_000_000_000 / self.hz as u64
    }
    fn capabilities(&self) -> u64 {
        if self.fences {
            CAPS_MASK
        } else {
            CAPS_MASK & !(CAP_ACQUIRE_FENCES | CAP_RELEASE_FENCES)
        }
    }
    /// SCHED_FIFO when allowed (RLIMIT_RTPRIO); a no-op otherwise.
    fn apply_scheduling(&self) -> bool {
        if !self.rt {
            return false;
        }
        let param = libc::sched_param { sched_priority: 10 };
        unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) == 0 }
    }
}

/// Shell -> host: the library outbox over MSG_DONTWAIT sends (contract §6.4).
struct Channel {
    socket: RawFd,
    outbox: Outbox,
}

impl Channel {
    fn attempt(socket: RawFd, seq: u64, msg: &Msg) -> Attempt {
        let Ok(encoded) = wire::encode(seq, msg) else {
            return Attempt::Failed("shell_encode");
        };
        match fd::send(socket, encoded.as_bytes(), &[], true) {
            Ok(()) => Attempt::Sent,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Attempt::Full,
            Err(_) => Attempt::Failed("host_socket_closed"),
        }
    }
    fn send(&mut self, msg: Msg) -> Result<(), &'static str> {
        let socket = self.socket;
        self.outbox.push(msg, |seq, msg| Channel::attempt(socket, seq, msg)).map_err(|f| f.0)
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        let socket = self.socket;
        self.outbox.flush(|seq, msg| Channel::attempt(socket, seq, msg)).map_err(|f| f.0)
    }
}

struct Shared {
    rx: Receiver,
    channel: Option<Channel>,
    failed: Option<&'static str>,
}

impl Shared {
    fn send(&mut self, msg: Msg) {
        if let Some(channel) = &mut self.channel {
            if let Err(reason) = channel.send(msg) {
                self.failed.get_or_insert(reason);
            }
        }
    }
}

/// A frame waiting for its fences.
struct Pending {
    target: u64,
    frame_id: u64,
    fences: Vec<OwnedFd>,
    since: u64,
}

// ---------------------------------------------------------------------------------------
// Shell

pub fn shell(args: &Args) -> i32 {
    let cfg = Config::from(args);
    let rt_granted = cfg.apply_scheduling();
    let token: [u8; 32] = fd::random_bytes();
    let (shell_end, host_end) = fd::socketpair().expect("socketpair");
    let machine_before = machine_json();
    let exe = std::env::current_exe().expect("current exe");
    let host_raw = host_end.as_raw_fd();
    let mut command = Command::new(exe);
    command.arg("producer").args(args.passthrough()).stdin(Stdio::piped()).stdout(Stdio::piped());
    unsafe {
        // Only the channel crosses exec (dup2 clears CLOEXEC on the copy).
        command.pre_exec(move || {
            if libc::dup2(host_raw, CHANNEL_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().expect("spawn producer");
    drop(host_end);
    let pid = child.id();
    let pidfd = fd::pidfd_open(pid).ok();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}", hex(&token)).unwrap();
    stdin.flush().unwrap();

    let mut run = ShellRun::new(shell_end, pidfd, pid, token, cfg.clone());
    let result = run.run(&mut child);
    let (producer_report, producer_killed) = finish_child(&mut child, stdin, 2000);
    let machine_after = machine_json();
    let producer_report = producer_report.trim();
    let producer_report = if producer_report.is_empty() { "null" } else { producer_report };
    println!(
        "{{\"platform\":\"linux\",\"transport\":\"seqpacket-scm\",\"storage\":\"{}\",\"fences\":{},\"copy\":{},\"width\":{},\"height\":{},\"scale_120\":{},\"hz\":{},\"seconds\":{},\"buffers\":{},\"rt\":{},\"rt_granted\":{},\"result\":\"{}\",{},\"producer_killed\":{},\"machine_before\":{{{}}},\"machine_after\":{{{}}},\"producer\":{}}}",
        if cfg.storage == Storage::DmaBuf { "dmabuf" } else { "shm" },
        cfg.fences,
        cfg.copy,
        cfg.width,
        cfg.height,
        cfg.scale_120,
        cfg.hz,
        cfg.seconds,
        cfg.buffers,
        cfg.rt,
        rt_granted,
        result.as_ref().err().copied().unwrap_or("ok"),
        run.report(),
        producer_killed,
        machine_before,
        machine_after,
        producer_report
    );
    if result.is_ok() {
        0
    } else {
        1
    }
}

struct ShellRun {
    /// The channel's socket with the receive thread's CPU cap (library, §7.4).
    socket: fd::ShellSocket,
    pidfd: Option<OwnedFd>,
    pid: u32,
    cfg: Config,
    shared: Arc<Mutex<Shared>>,
    buffers: HashMap<(u64, u32), Buffer>,
    on_screen: Option<u64>,
    /// The explicit acquire fence of the FRAME being handled.
    incoming_fence: Option<OwnedFd>,
    pending: Vec<Pending>,
    copy_target: Vec<u8>,
    tick_times: Arc<Vec<AtomicU64>>,
    measuring: bool,
    transport: Samples,
    handled: Samples,
    tick_to_frame: Samples,
    handle_cpu: Samples,
    fence_wait: Samples,
    frames: u64,
    stamp_ok: u64,
    stamp_bad: u64,
    frame_bytes: (usize, usize),
    ignored: u64,
    fences_seen: u64,
    thread_cpu_ns: u64,
    rusage_us: (u64, u64),
    switches: (u64, u64),
    measured_ns: u64,
    crash_detect_ns: Option<u64>,
    frozen_frame_readable: Option<bool>,
    last_presented: Option<(u32, u64)>,
    inodes: Vec<u64>,
    pacer_late: Samples,
    fds_at_start: usize,
    fds_at_end: usize,
    cap_throttled: u64,
}

impl ShellRun {
    fn new(socket: OwnedFd, pidfd: Option<OwnedFd>, pid: u32, token: [u8; 32], cfg: Config) -> ShellRun {
        let rx = Receiver::new(Limits::default(), token, pid, cfg.capabilities())
            .for_identity(IDENTITY)
            .spawned_at(fd::now_ns());
        ShellRun {
            socket: fd::ShellSocket::new(
                socket,
                pid,
                cfg.period_ns(),
                if cfg.rt { RT_BUDGET_NS } else { cfg.period_ns() },
            ),
            pidfd,
            pid,
            shared: Arc::new(Mutex::new(Shared { rx, channel: None, failed: None })),
            copy_target: if cfg.copy { vec![0u8; cfg.bytes()] } else { Vec::new() },
            cfg,
            buffers: HashMap::new(),
            on_screen: None,
            incoming_fence: None,
            pending: Vec::new(),
            tick_times: Arc::new((0..TICK_RING).map(|_| AtomicU64::new(0)).collect()),
            measuring: false,
            transport: Samples::with_capacity(8192),
            handled: Samples::with_capacity(8192),
            tick_to_frame: Samples::with_capacity(8192),
            handle_cpu: Samples::with_capacity(8192),
            fence_wait: Samples::with_capacity(8192),
            frames: 0,
            stamp_ok: 0,
            stamp_bad: 0,
            frame_bytes: (usize::MAX, 0),
            ignored: 0,
            fences_seen: 0,
            thread_cpu_ns: 0,
            rusage_us: (0, 0),
            switches: (0, 0),
            measured_ns: 0,
            crash_detect_ns: None,
            frozen_frame_readable: None,
            last_presented: None,
            inodes: Vec::new(),
            pacer_late: Samples::with_capacity(8192),
            fds_at_start: fd::open_fd_count(),
            fds_at_end: 0,
            cap_throttled: 0,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Waits at most `timeout_ms` for the socket, the host's death or a pending fence;
    /// presents frames whose fences all signalled. Returns (socket readable, host died).
    fn wait(&mut self, timeout_ms: i32) -> Result<(bool, bool), &'static str> {
        let mut polls = vec![
            libc::pollfd { fd: self.socket.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: self.pidfd.as_ref().map_or(-1, |p| p.as_raw_fd()), events: libc::POLLIN, revents: 0 },
        ];
        for pending in &self.pending {
            for fence in &pending.fences {
                polls.push(libc::pollfd { fd: fence.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            }
        }
        let n = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, timeout_ms) };
        if n <= 0 {
            return Ok((false, false));
        }
        if polls[2..].iter().any(|p| p.revents != 0) {
            let mut ready = Vec::new();
            let mut index = 2;
            for pending in &mut self.pending {
                let mut keep = Vec::new();
                for fence in pending.fences.drain(..) {
                    let revents = polls[index].revents;
                    index += 1;
                    if revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
                        return Err("fence_error");
                    }
                    if revents & libc::POLLIN == 0 {
                        keep.push(fence);
                    }
                }
                pending.fences = keep;
                if pending.fences.is_empty() {
                    ready.push((pending.target, pending.frame_id, pending.since));
                }
            }
            self.pending.retain(|pending| !pending.fences.is_empty());
            for (target, frame_id, since) in ready {
                self.fence_done(target, frame_id, since);
            }
        }
        Ok((polls[0].revents != 0, polls[1].revents != 0))
    }

    fn fence_done(&mut self, target: u64, frame_id: u64, since: u64) {
        self.fences_seen += 1;
        if self.measuring {
            self.fence_wait.push(fd::now_ns() - since);
        }
        let mut actions = Vec::new();
        self.lock().rx.fence_signalled(target, frame_id, &mut actions);
        self.apply(actions);
    }

    fn run(&mut self, child: &mut std::process::Child) -> Result<(), &'static str> {
        while self.lock().channel.is_none() {
            self.receive_one(100)?;
            let mut actions = Vec::new();
            self.lock().rx.tick(fd::now_ns(), &mut actions).map_err(|f| f.0)?;
        }
        let (logical_width, logical_height) = self.cfg.logical();
        let config = TargetConfig {
            target: TARGET,
            config_seq: 1,
            logical_width,
            logical_height,
            scale_120: self.cfg.scale_120,
            color: ColorSpace::Srgb,
            flags: CONFIG_VISIBLE | CONFIG_FOCUSED,
            frame_rate: self.cfg.hz as u16,
        };
        {
            let mut shared = self.lock();
            shared.rx.bind_target(TARGET, IDENTITY, (1, 1), ORIGIN).map_err(|f| f.0)?;
            shared.rx.note_config(&config).map_err(|f| f.0)?;
            shared.send(Msg::TargetConfig(config));
        }

        let stop = Arc::new(AtomicBool::new(false));
        let pacer = {
            let shared = self.shared.clone();
            let stop = stop.clone();
            let ticks = self.tick_times.clone();
            let cfg = self.cfg.clone();
            std::thread::spawn(move || {
                cfg.apply_scheduling();
                let interval = cfg.period_ns();
                let mut deadline = fd::now_ns() + interval;
                let mut late = Vec::with_capacity(8192);
                while !stop.load(Ordering::Relaxed) {
                    fd::sleep_until_ns(deadline);
                    let now = fd::now_ns();
                    late.push(now.saturating_sub(deadline));
                    {
                        let mut shared = shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        match shared.rx.begin_frame(TARGET, deadline, interval as u32) {
                            Ok(Some(tick)) => {
                                ticks[tick.sequence as usize % TICK_RING].store(now, Ordering::Relaxed);
                                shared.send(Msg::BeginFrame(tick));
                            }
                            Ok(None) => {}
                            Err(_) => break,
                        }
                    }
                    deadline += interval;
                    while deadline <= fd::now_ns() {
                        deadline += interval;
                    }
                }
                late
            })
        };

        let warm_end = fd::now_ns() + (self.cfg.warmup * 1e9) as u64;
        let end = warm_end + (self.cfg.seconds * 1e9) as u64;
        let mut cpu_start = 0;
        let mut result = Ok(());
        loop {
            let now = fd::now_ns();
            if !self.measuring && now >= warm_end {
                self.measuring = true;
                cpu_start = fd::thread_cpu_ns();
                self.rusage_us = rusage_self_us();
                self.switches = context_switches();
                self.measured_ns = now;
            }
            if now >= end {
                break;
            }
            if let Err(reason) = self.receive_one(10) {
                result = Err(reason);
                break;
            }
            // The CPU cap (contract §7.4) is charged by the library on every receive.
            let mut actions = Vec::new();
            let ticked = {
                let mut shared = self.lock();
                let ticked = shared.rx.tick(fd::now_ns(), &mut actions).map_err(|f| f.0);
                let flushed = match &mut shared.channel {
                    Some(channel) => channel.flush(),
                    None => Ok(()),
                };
                ticked.and(flushed).and(shared.failed.map_or(Ok(()), Err))
            };
            if let Err(reason) = ticked {
                result = Err(reason);
                break;
            }
            self.apply(actions);
        }
        self.cap_throttled = self.socket.throttled();
        let now = fd::now_ns();
        self.measured_ns = now.saturating_sub(self.measured_ns);
        self.thread_cpu_ns = fd::thread_cpu_ns().saturating_sub(cpu_start);
        let (user, system) = rusage_self_us();
        self.rusage_us = (user - self.rusage_us.0, system - self.rusage_us.1);
        let (voluntary, involuntary) = context_switches();
        self.switches = (voluntary - self.switches.0, involuntary - self.switches.1);
        stop.store(true, Ordering::Relaxed);
        for late in pacer.join().unwrap_or_default() {
            self.pacer_late.push(late);
        }
        // Expected: the start count plus one descriptor per registered dma-buf plane (shm
        // descriptors are closed after mapping).
        self.fds_at_end = fd::open_fd_count();
        if result.is_err() {
            let mut actions = Vec::new();
            self.lock().rx.teardown(&mut actions);
            self.apply(actions);
        }
        if self.cfg.crash && result.is_ok() {
            // I1: SIGKILL the host; pidfd readability (and the socket's EOF) report it.
            let killed_at = fd::now_ns();
            unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
            let deadline = killed_at + 2_000_000_000;
            while fd::now_ns() < deadline && self.crash_detect_ns.is_none() {
                let (readable, died) = self.wait(100).unwrap_or((false, false));
                if died {
                    self.crash_detect_ns = Some(fd::now_ns() - killed_at);
                } else if readable {
                    if let Received::Closed = self.socket.receive(true) {
                        self.crash_detect_ns = Some(fd::now_ns() - killed_at);
                    }
                }
            }
            let mut actions = Vec::new();
            {
                let mut shared = self.lock();
                shared.rx.transport_failed("host_died");
                shared.rx.teardown(&mut actions);
            }
            self.apply(actions);
            if let Some((buffer_id, frame_id)) = self.last_presented {
                let stamp = self.buffers.get(&(TARGET, buffer_id)).and_then(|b| b.read_stamp());
                self.frozen_frame_readable = Some(stamp == Some(frame_id));
            }
        }
        result
    }

    fn receive_one(&mut self, timeout_ms: i32) -> Result<(), &'static str> {
        let (readable, died) = self.wait(timeout_ms)?;
        if !readable {
            return if died { Err("host_died") } else { Ok(()) };
        }
        let received_at = fd::now_ns();
        let cpu_before = fd::thread_cpu_ns();
        let (envelope, mut fds, size) = match self.socket.receive(true) {
            Received::Message { envelope, fds, bytes } => (envelope, fds, bytes),
            Received::WouldBlock => return Ok(()),
            Received::Ignored(_) => {
                self.ignored += 1;
                return Ok(());
            }
            Received::Closed => return Err("host_died"),
            Received::Fatal(reason) => return Err(reason),
        };
        let mut actions = Vec::new();
        let mut is_frame = None;
        let pid = self.pid;
        match &envelope.msg {
            Msg::BufferAdd(add) => {
                let (buffer, facts) = fd::validate_buffer(fds, add)?;
                self.lock().rx.on_message(&envelope, pid, Some(facts), received_at, &mut actions).map_err(|f| f.0)?;
                self.inodes.push(facts.key.1);
                self.buffers.insert((add.target, add.buffer_id), buffer);
            }
            Msg::Frame(frame) => {
                is_frame = Some((frame.send_time_ns, frame.begin_frame_seq));
                self.frame_bytes = (self.frame_bytes.0.min(size), self.frame_bytes.1.max(size));
                if let Some(fence) = fds.pop() {
                    // Validated before the state machine sees the frame; watched (never
                    // waited on) if the frame waits for fences.
                    fd::validate_fence(&fence)?;
                    self.incoming_fence = Some(fence);
                }
                let accepted = self.lock().rx.on_message(&envelope, pid, None, received_at, &mut actions);
                if let Err(failure) = accepted {
                    self.incoming_fence = None;
                    return Err(failure.0);
                }
            }
            Msg::Connect(_) => {
                self.lock().rx.on_message(&envelope, pid, None, received_at, &mut actions).map_err(|f| f.0)?;
                let socket = self.socket.as_raw_fd();
                self.lock().channel = Some(Channel { socket, outbox: Outbox::new(256) });
            }
            _ => {
                self.lock().rx.on_message(&envelope, pid, None, received_at, &mut actions).map_err(|f| f.0)?;
            }
        }
        self.apply(actions);
        self.incoming_fence = None;
        if let Some((send_time, begin_frame_seq)) = is_frame {
            self.record(received_at, send_time, begin_frame_seq, cpu_before);
        }
        Ok(())
    }

    fn record(&mut self, received_at: u64, send_time: u64, begin_frame_seq: u64, cpu_before: u64) {
        let done = fd::now_ns();
        let cpu = fd::thread_cpu_ns() - cpu_before;
        if !self.measuring {
            return;
        }
        self.frames += 1;
        self.transport.push(received_at.saturating_sub(send_time));
        self.handled.push(done.saturating_sub(send_time));
        self.handle_cpu.push(cpu);
        let tick = self.tick_times[begin_frame_seq as usize % TICK_RING].load(Ordering::Relaxed);
        if tick != 0 && received_at > tick {
            self.tick_to_frame.push(received_at - tick);
        }
    }

    /// Collects a frame's fences: the explicit acquire fence and, for a dma-buf, the
    /// writes queued on it. Signals the receiver at once if all have signalled already.
    fn await_fence(
        &mut self,
        target: u64,
        frame_id: u64,
        buffer_id: u32,
        more: &mut Vec<Action>,
    ) -> Result<(), &'static str> {
        let mut fences: Vec<OwnedFd> = self.incoming_fence.take().into_iter().collect();
        if let Some(buffer) = self.buffers.get(&(target, buffer_id)) {
            if let Some(writes) = buffer.pending_writes().map_err(|_| "fence_export_failed")? {
                fences.push(writes);
            }
        }
        let mut waiting = Vec::new();
        for fence in fences {
            if !fd::fence_signalled(&fence)? {
                waiting.push(fence);
            }
        }
        if waiting.is_empty() {
            self.fences_seen += 1;
            if self.measuring {
                self.fence_wait.push(0);
            }
            self.lock().rx.fence_signalled(target, frame_id, more);
        } else {
            self.pending.push(Pending { target, frame_id, fences: waiting, since: fd::now_ns() });
        }
        Ok(())
    }

    fn apply(&mut self, mut actions: Vec<Action>) {
        while !actions.is_empty() {
            let mut more = Vec::new();
            for action in actions {
                match action {
                    Action::SendConnected { capabilities, version_minor } => self
                        .lock()
                        .send(Msg::Connected(Connected { version_major: VERSION_MAJOR, version_minor, capabilities })),
                    Action::AwaitFence { target, frame_id, buffer_id, .. } => {
                        if let Err(reason) = self.await_fence(target, frame_id, buffer_id, &mut more) {
                            let mut shared = self.lock();
                            shared.rx.transport_failed(reason);
                            shared.failed.get_or_insert(reason);
                        }
                    }
                    Action::Present { target, role, frame_id, buffer_id, .. } => {
                        let stamp = match self.buffers.get(&(target, buffer_id)) {
                            // Copy baseline: the whole frame leaves shared memory first.
                            Some(buffer) if self.cfg.copy => buffer.mapping.as_ref().and_then(|mapping| {
                                let length = self.copy_target.len().min(mapping.len());
                                mapping.copy_into(0, &mut self.copy_target[..length]).then_some(())?;
                                Some(u64::from_le_bytes(self.copy_target[..8].try_into().unwrap()))
                            }),
                            Some(buffer) => buffer.read_stamp(),
                            None => None,
                        };
                        if stamp == Some(frame_id) {
                            self.stamp_ok += 1;
                        } else {
                            self.stamp_bad += 1;
                        }
                        self.last_presented = Some((buffer_id, frame_id));
                        let replaced = self.on_screen.replace(frame_id);
                        let mut shared = self.lock();
                        shared.rx.displayed(target, role, frame_id, &mut more);
                        if let Some(old) = replaced {
                            shared.rx.retired(target, old, &mut more);
                        }
                    }
                    Action::Remove { target, frame_id, .. } => {
                        if self.on_screen == Some(frame_id) {
                            self.on_screen = None;
                        }
                        self.lock().rx.retired(target, frame_id, &mut more);
                    }
                    Action::Release { target, frame_id, buffer_id } => {
                        // A superseded (or stale) waiting frame: its fences are closed now,
                        // not when they signal (V2), so they never pile up.
                        self.pending.retain(|p| (p.target, p.frame_id) != (target, frame_id));
                        self.lock().send(Msg::Release(Release { target, frame_id, buffer_id, flags: 0 }))
                    }
                    Action::RequestRepaint { target } => {
                        let period = self.cfg.period_ns() as u32;
                        let mut shared = self.lock();
                        if let Ok(Some(tick)) = shared.rx.begin_frame(target, fd::now_ns(), period) {
                            shared.send(Msg::BeginFrame(tick));
                        }
                    }
                    Action::DropBuffer { target, buffer_id } => {
                        self.buffers.remove(&(target, buffer_id));
                    }
                    _ => {}
                }
            }
            actions = more;
        }
    }

    fn report(&self) -> String {
        let frames = self.frames.max(1) as f64;
        let (deferred, coalesced, failure) = {
            let shared = self.lock();
            let (deferred, coalesced) =
                shared.channel.as_ref().map_or((0, 0), |c| (c.outbox.deferred, c.outbox.coalesced));
            (deferred, coalesced, shared.rx.failure().map(|f| f.0).unwrap_or(""))
        };
        let crash = match self.crash_detect_ns {
            Some(ns) => format!("{:.1}", ns as f64 / 1000.0),
            None => "null".into(),
        };
        format!(
            "\"frames\":{},\"measured_s\":{:.3},\"fps\":{:.2},\"stamp_ok\":{},\"stamp_bad\":{},\"frame_msg_bytes\":[{},{}],\"ignored\":{},\"send_failures\":{},\"sends_coalesced\":{},\"receiver_failure\":\"{}\",\"rt_cap_throttled\":{},\"fences_waited\":{},\"latency_transport\":{},\"latency_handled\":{},\"latency_tick_to_frame\":{},\"rx_handle_cpu\":{},\"fence_wait\":{},\"rx_thread_cpu_per_frame_us\":{:.3},\"rx_process_cpu_per_frame_us\":{:.3},\"rx_context_switches\":[{},{}],\"pacer_late\":{},\"inodes\":{:?},\"open_fds\":[{},{},{}],\"crash_detect_us\":{},\"frozen_frame_readable\":{}",
            self.frames,
            self.measured_ns as f64 / 1e9,
            self.frames as f64 / (self.measured_ns as f64 / 1e9).max(1e-9),
            self.stamp_ok,
            self.stamp_bad,
            if self.frame_bytes.0 == usize::MAX { 0 } else { self.frame_bytes.0 },
            self.frame_bytes.1,
            self.ignored,
            deferred,
            coalesced,
            failure,
            self.cap_throttled,
            self.fences_seen,
            self.transport.summary().json_us(),
            self.handled.summary().json_us(),
            self.tick_to_frame.summary().json_us(),
            self.handle_cpu.summary().json_us(),
            self.fence_wait.summary().json_us(),
            self.thread_cpu_ns as f64 / 1000.0 / frames,
            (self.rusage_us.0 + self.rusage_us.1) as f64 / frames,
            self.switches.0,
            self.switches.1,
            self.pacer_late.summary().json_us(),
            self.inodes,
            self.fds_at_start,
            self.fds_at_end,
            self.buffers.len(),
            crash,
            self.frozen_frame_readable.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
        )
    }
}

// ---------------------------------------------------------------------------------------
// Producer (fake engine host)

struct HostBuffer {
    /// The memfd (shm) or the udmabuf (dmabuf) that was registered.
    exported: OwnedFd,
    _backing: Option<OwnedFd>,
    mapping: WriteMapping,
}

pub fn producer(args: &Args) -> i32 {
    let cfg = Config::from(args);
    cfg.apply_scheduling();
    let Ok(socket) = fd::adopt_inherited(CHANNEL_FD) else {
        return 64;
    };
    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line).is_err() {
        return 64;
    }
    let token_hex = line.trim();
    if token_hex.len() != 64 {
        return 64;
    }
    let mut token = [0u8; 32];
    for (index, byte) in token.iter_mut().enumerate() {
        let Ok(value) = u8::from_str_radix(&token_hex[index * 2..index * 2 + 2], 16) else {
            return 64;
        };
        *byte = value;
    }
    let parent = unsafe { libc::getppid() } as u32;
    let mut host = Host {
        socket: socket.as_raw_fd(),
        cfg: cfg.clone(),
        state: Producer::new(cfg.capabilities()),
        ..Host::default()
    };
    host.send(
        &Msg::Connect(Connect {
            token,
            host_pid: std::process::id(),
            version_major: VERSION_MAJOR,
            version_minor: VERSION_MINOR,
            capabilities: cfg.capabilities(),
        }),
        &[],
    );
    let eof = Arc::new(AtomicBool::new(false));
    {
        let eof = eof.clone();
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut sink);
            eof.store(true, Ordering::Relaxed);
        });
    }
    let mut last_heartbeat = fd::now_ns();
    let mut code = 0;
    while !eof.load(Ordering::Relaxed) {
        let now = fd::now_ns();
        if host.connected && now - last_heartbeat >= 1_000_000_000 {
            host.heartbeat += 1;
            let beat = Msg::Heartbeat(Heartbeat { sequence: host.heartbeat, host_time_ns: now });
            host.send(&beat, &[]);
            last_heartbeat = now;
        }
        let mut poll = libc::pollfd { fd: socket.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut poll, 1, 50) } <= 0 {
            continue;
        }
        match fd::receive(socket.as_raw_fd(), parent, Direction::ShellToHost, true) {
            Received::Message { envelope, .. } => {
                if let Err(reason) = host.on_message(&envelope) {
                    eprintln!("producer: protocol error {reason}");
                    code = 64;
                    break;
                }
            }
            Received::Fatal(reason) => {
                eprintln!("producer: channel error {reason}");
                code = 64;
                break;
            }
            Received::Closed => break,
            _ => {}
        }
    }
    let (user, system) = rusage_self_us();
    println!(
        "{{\"frames_sent\":{},\"no_free_buffer\":{},\"send_failures\":{},\"frames_cancelled\":{},\"sync_errors\":{},\"paint_send_cpu\":{},\"send_call\":{},\"fence_export\":{},\"rusage_user_us\":{},\"rusage_sys_us\":{},\"inodes\":{:?},\"setup_error\":{:?},\"exit\":{}}}",
        host.frames_sent,
        host.no_free_buffer,
        host.send_failures,
        host.frames_cancelled,
        host.sync_errors,
        host.paint_send_cpu.summary().json_us(),
        host.send_call.summary().json_us(),
        host.fence_export.summary().json_us(),
        user,
        system,
        host.inodes,
        host.setup_error,
        code
    );
    code
}

#[derive(Default)]
struct Host {
    socket: RawFd,
    cfg: Config,
    seq: u64,
    connected: bool,
    heartbeat: u64,
    state: Producer,
    config: Option<TargetConfig>,
    buffers: HashMap<u32, HostBuffer>,
    inodes: Vec<u64>,
    frames_sent: u64,
    frames_cancelled: u64,
    sync_errors: u64,
    no_free_buffer: u64,
    send_failures: u64,
    paint_send_cpu: Samples,
    send_call: Samples,
    fence_export: Samples,
    setup_error: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            width: 1920,
            height: 1080,
            scale_120: 120,
            hz: 120,
            seconds: 20.0,
            warmup: 1.0,
            buffers: 4,
            storage: Storage::Shm,
            fences: false,
            copy: false,
            rt: false,
            crash: false,
            paint: 64,
        }
    }
}

impl Host {
    /// Bounded blocking send; the sequence number advances only when the message went out.
    fn send(&mut self, msg: &Msg, fds: &[RawFd]) -> bool {
        let seq = self.seq + 1;
        let encoded = wire::encode(seq, msg).expect("host builds valid messages");
        let ok = fd::send_timeout(self.socket, encoded.as_bytes(), fds, HOST_SEND_TIMEOUT_MS).is_ok();
        if ok {
            self.seq = seq;
        } else {
            self.send_failures += 1;
        }
        ok
    }

    fn make_buffer(&self) -> std::io::Result<HostBuffer> {
        let bytes = self.cfg.bytes();
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW;
        if self.cfg.storage == Storage::DmaBuf {
            // udmabuf requires F_SEAL_SHRINK and refuses F_SEAL_WRITE.
            let backing = fd::memfd("axs2-dmabuf", bytes, libc::F_SEAL_SHRINK)?;
            let exported = fd::udmabuf(&backing, bytes)?;
            let mapping = WriteMapping::new(exported.as_raw_fd(), bytes)?;
            Ok(HostBuffer { exported, _backing: Some(backing), mapping })
        } else {
            let memfd = fd::memfd("axs2-shm", bytes, seals)?;
            let mapping = WriteMapping::new(memfd.as_raw_fd(), bytes)?;
            Ok(HostBuffer { exported: memfd, _backing: None, mapping })
        }
    }

    fn on_message(&mut self, envelope: &Envelope) -> Result<(), &'static str> {
        self.state.on_message(envelope)?;
        match &envelope.msg {
            Msg::Connected(_) => self.connected = true,
            Msg::TargetConfig(config) => {
                self.config = Some(config.clone());
                if self.state.targets.contains_key(&config.target) {
                    return Ok(());
                }
                self.state.targets.insert(config.target, ProducerTarget::default());
                for index in 0..self.cfg.buffers {
                    let buffer_id = index + 1;
                    let buffer = match self.make_buffer() {
                        Ok(buffer) => buffer,
                        Err(error) => {
                            self.setup_error = format!("{error}");
                            return Err("buffer_create_failed");
                        }
                    };
                    let mut planes = [Plane::default(); MAX_PLANES];
                    planes[0] = Plane { offset: 0, stride: self.cfg.stride() };
                    let add = Msg::BufferAdd(BufferAdd {
                        target: config.target,
                        total_bytes: self.cfg.stride() as u64 * self.cfg.height as u64,
                        modifier: MODIFIER_LINEAR,
                        buffer_id,
                        width: self.cfg.width,
                        height: self.cfg.height,
                        fourcc: FOURCC_ARGB8888,
                        role: Role::Content,
                        storage: self.cfg.storage,
                        plane_count: 1,
                        color: ColorSpace::Srgb,
                        alpha: AlphaMode::Premultiplied,
                        planes,
                    });
                    let raw = buffer.exported.as_raw_fd();
                    let mut info: libc::stat = unsafe { std::mem::zeroed() };
                    unsafe { libc::fstat(raw, &mut info) };
                    self.inodes.push(info.st_ino);
                    self.send(&add, &[raw]);
                    self.state.targets.get_mut(&config.target).unwrap().ring.insert(buffer_id, None);
                    self.buffers.insert(buffer_id, buffer);
                }
            }
            Msg::BeginFrame(tick) => self.on_begin_frame(tick.sequence),
            _ => {}
        }
        Ok(())
    }

    /// Returns false when a DMA_BUF_IOCTL_SYNC bracket failed (the frame is not sent).
    fn paint(&self, buffer: &HostBuffer, frame_id: u64) -> bool {
        let dmabuf = self.cfg.storage == Storage::DmaBuf;
        let raw = buffer.exported.as_raw_fd();
        if dmabuf && fd::dmabuf_sync(raw, fd::DMA_BUF_SYNC_START | fd::DMA_BUF_SYNC_WRITE).is_err() {
            return false;
        }
        let stride = self.cfg.stride() as usize;
        let paint = (self.cfg.paint as usize).min(self.cfg.width as usize).min(self.cfg.height as usize);
        let colour = 0xff00_0000u32 | (frame_id as u32 & 0xff_ffff);
        let base = buffer.mapping.as_mut_ptr();
        for row in 0..paint {
            let line = unsafe { base.add(row * stride) as *mut u32 };
            for column in 0..paint {
                unsafe { line.add(column).write_volatile(colour) };
            }
        }
        // The stamp last: the receiver reads byte 0 of the frame it was told about.
        let stamped = buffer.mapping.write_u64(0, frame_id);
        let synced = !dmabuf || fd::dmabuf_sync(raw, fd::DMA_BUF_SYNC_END | fd::DMA_BUF_SYNC_WRITE).is_ok();
        stamped && synced
    }

    fn on_begin_frame(&mut self, sequence: u64) {
        let cpu_before = fd::thread_cpu_ns();
        let Some(config) = self.config.clone() else {
            return;
        };
        let Some((buffer_id, frame_id)) = self.state.acquire(TARGET) else {
            self.no_free_buffer += 1;
            return;
        };
        let buffer = &self.buffers[&buffer_id];
        if !self.paint(buffer, frame_id) {
            self.sync_errors += 1;
            self.state.cancel(TARGET, buffer_id, frame_id);
            return;
        }
        let paint_time = fd::now_ns();
        let fence = if self.cfg.fences {
            let before = fd::now_ns();
            let fence = fd::export_sync_file(&buffer.exported, true).ok();
            self.fence_export.push(fd::now_ns() - before);
            fence
        } else {
            None
        };
        let mut frame = Frame {
            target: TARGET,
            frame_id,
            document_generation: 1,
            navigation_generation: 1,
            begin_frame_seq: sequence,
            input_seq: 0,
            paint_time_ns: paint_time,
            send_time_ns: 0,
            identity: IDENTITY,
            buffer_id,
            config_seq: config.config_seq,
            role: Role::Content,
            flags: if fence.is_some() { FRAME_ACQUIRE_FENCE } else { 0 },
            content_width: self.cfg.width,
            content_height: self.cfg.height,
            logical_width: config.logical_width,
            logical_height: config.logical_height,
            scale_120: config.scale_120,
            popup_x: 0,
            popup_y: 0,
            damage: vec![Rect { x: 0, y: 0, width: self.cfg.paint as i32, height: self.cfg.paint as i32 }],
        };
        let fds: Vec<RawFd> = fence.iter().map(|f| f.as_raw_fd()).collect();
        frame.send_time_ns = fd::now_ns();
        let before = fd::now_ns();
        let ok = self.send(&Msg::Frame(frame), &fds);
        self.send_call.push(fd::now_ns() - before);
        drop(fence);
        if ok {
            self.frames_sent += 1;
        } else {
            // Never sent: the buffer is free again, the frame id stays used.
            self.state.cancel(TARGET, buffer_id, frame_id);
            self.frames_cancelled += 1;
        }
        self.paint_send_cpu.push(fd::thread_cpu_ns() - cpu_before);
    }
}
