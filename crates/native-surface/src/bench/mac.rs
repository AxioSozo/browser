//! macOS bench: shell (receiver) and fake engine host (producer) over Mach + IOSurface.
//!
//! `--protocol v2` (default): buffers registered once (BUFFER_ADD with the IOSurface
//! port), then handle-free FRAME messages. `--protocol v1`: the engine-surface-v1 shape,
//! one IOSurface send right per FRAME (232-byte v1 body), looked up and validated per
//! frame, as the Zen endpoint does today. Both use the same authenticated channel: the
//! service name only for CONNECT, then a private port and the pinned audit token.
//!
//! The model compositor "composites" a frame by reading its stamp when it is presented
//! and retires the frame it replaced at that moment (the real shell retires on
//! IOSurfaceIsInUse / CATransaction completion); the receiver sends RELEASE only then.

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mach2::message::{MACH_MSG_PORT_DESCRIPTOR, MACH_MSG_TYPE_MAKE_SEND, MACH_MSG_TYPE_MOVE_SEND};
use mach2::port::mach_port_t;
use native_surface::mach::{self, RawReceived, ReceiveBuffer, Surface};
use native_surface::mach_shell::{self, ShellPort};
use native_surface::outbox::Outbox;
use native_surface::state::{Action, Limits, Producer, ProducerTarget, Receiver};
use native_surface::stats::Samples;
use native_surface::wire::{self, *};
use std::result::Result;

use super::common::*;

const V1_FRAME: i32 = 0x4158_5310;
const V1_RELEASE: i32 = 0x4158_5320;
const V1_MAGIC: u32 = 0x4653_5841;
const V1_FRAME_BODY: usize = 232;
const TARGET: u64 = 1;
const IDENTITY: u32 = 7;
const ORIGIN: u64 = 42;
const TICK_RING: usize = 1024;
/// Real-time threads: computation per period, and the receive thread's CPU cap.
const RT_COMPUTATION_NS: u64 = 500_000;
/// A host waits this long for room in the shell's queue before its send fails.
const HOST_SEND_TIMEOUT_MS: u32 = 1000;

#[derive(Clone)]
struct Config {
    width: u32,
    height: u32,
    scale_120: u32,
    hz: u32,
    seconds: f64,
    warmup: f64,
    buffers: u32,
    v1: bool,
    qos: bool,
    rt: bool,
    crash: bool,
    paint: u32,
}

impl Config {
    fn apply_scheduling(&self) {
        if self.qos {
            mach::set_interactive_qos();
        }
        if self.rt {
            let period = self.period_ns();
            if !mach::set_time_constraint(period, RT_COMPUTATION_NS, period) {
                eprintln!("time-constraint policy refused");
            }
        }
    }
    fn period_ns(&self) -> u64 {
        1_000_000_000 / self.hz as u64
    }
    fn from(args: &Args) -> Config {
        Config {
            width: args.u32("width", 1920),
            height: args.u32("height", 1080),
            scale_120: args.u32("scale", 120),
            hz: args.u32("hz", 120),
            seconds: args.f64("seconds", 20.0),
            warmup: args.f64("warmup", 1.0),
            buffers: args.u32("buffers", 4),
            v1: args.str("protocol", "v2") == "v1",
            qos: args.flag("qos"),
            // --rt: time-constraint policy for shell and host threads; --rt-shell: the
            // shell's receive and pacer threads only (what a CVDisplayLink compositor has).
            rt: args.flag("rt") || args.flag("rt-shell"),
            crash: args.flag("crash"),
            paint: args.u32("paint", 64),
        }
    }
    fn logical(&self) -> (u32, u32) {
        (self.width * 120 / self.scale_120, self.height * 120 / self.scale_120)
    }
}

/// Shell -> host: the library outbox over a zero-timeout Mach send (contract §6.4).
/// CONNECTED went out from [`ShellPort::accept`] on this outbox.
struct Channel {
    host: mach_port_t,
    outbox: Outbox,
}

impl Channel {
    fn send(&mut self, msg: Msg) -> Result<(), &'static str> {
        let host = self.host;
        self.outbox.push(msg, |seq, msg| mach_shell::attempt_with(host, seq, msg, &[])).map_err(|f| f.0)
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        let host = self.host;
        self.outbox.flush(|seq, msg| mach_shell::attempt_with(host, seq, msg, &[])).map_err(|f| f.0)
    }
}

/// What the receive loop and the vsync pacer share (the real shell's compositor state).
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

// ---------------------------------------------------------------------------------------
// Shell

pub fn shell(args: &Args) -> i32 {
    let cfg = Config::from(args);
    cfg.apply_scheduling();
    let token: [u8; 32] = mach::random_bytes();
    let name = format!("dev.axiosozo.surface2.{}", hex(&mach::random_bytes::<16>()));
    let service = match mach::check_in(&name) {
        Ok(port) => port,
        Err(kr) => {
            eprintln!("bootstrap_check_in failed: {kr:#x}");
            return 70;
        }
    };
    let machine_before = machine_json();
    let exe = std::env::current_exe().expect("current exe");
    let mut child = Command::new(exe)
        .arg("producer")
        .args(args.passthrough())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn producer");
    let pid = child.id();
    let mut stdin = child.stdin.take().unwrap();
    // The service name and token travel only over the private pipe (never argv/env).
    writeln!(stdin, "{} {}", hex(&token), name).unwrap();
    stdin.flush().unwrap();

    let mut run = ShellRun::new(service, pid, token, cfg.clone());
    let result = run.run(&mut child);
    let (producer_report, producer_killed) = finish_child(&mut child, stdin, 2000);
    let machine_after = machine_json();
    let producer_report = producer_report.trim();
    let producer_report = if producer_report.is_empty() { "null" } else { producer_report };
    println!(
        "{{\"platform\":\"macos\",\"transport\":\"mach-iosurface\",\"protocol\":\"{}\",\"width\":{},\"height\":{},\"scale_120\":{},\"hz\":{},\"seconds\":{},\"buffers\":{},\"qos\":{},\"rt\":{},\"rt_shell_only\":{},\"result\":\"{}\",{},\"producer_killed\":{},\"machine_before\":{{{}}},\"machine_after\":{{{}}},\"producer\":{}}}",
        if cfg.v1 { "v1" } else { "v2" },
        cfg.width,
        cfg.height,
        cfg.scale_120,
        cfg.hz,
        cfg.seconds,
        cfg.buffers,
        cfg.qos,
        cfg.rt,
        args.flag("rt-shell"),
        result.as_ref().err().copied().unwrap_or("ok"),
        run.report(),
        producer_killed,
        machine_before,
        machine_after,
        producer_report
    );
    run.close_ports();
    if result.is_ok() {
        0
    } else {
        1
    }
}

struct ShellRun {
    /// The channel's ports, handshake and receive-thread CPU cap (library, §3.1, §7.4).
    port: ShellPort,
    cfg: Config,
    shared: Arc<Mutex<Shared>>,
    surfaces: HashMap<(u64, u32), Surface>,
    on_screen: Option<u64>,
    v1_in_flight: Vec<(u64, Surface)>,
    tick_times: Arc<Vec<AtomicU64>>,
    measuring: bool,
    transport: Samples,
    handled: Samples,
    tick_to_frame: Samples,
    handle_cpu: Samples,
    frames: u64,
    stamp_ok: u64,
    stamp_bad: u64,
    frame_bytes: (usize, usize),
    ignored: u64,
    thread_cpu_ns: u64,
    rusage_us: (u64, u64),
    switches: (u64, u64),
    measured_ns: u64,
    crash_detect_ns: Option<u64>,
    frozen_frame_readable: Option<bool>,
    last_presented: Option<(u32, u64)>,
    surface_ids: Vec<u32>,
    pacer_late: Samples,
    cap_throttled: u64,
}

impl ShellRun {
    fn new(service: mach_port_t, pid: u32, token: [u8; 32], cfg: Config) -> ShellRun {
        let rx = Receiver::new(Limits::default(), token, pid, CAPS_MASK & !(CAP_ACQUIRE_FENCES | CAP_RELEASE_FENCES))
            .for_identity(IDENTITY)
            .spawned_at(mach::now_ns());
        // A real-time receive thread may spend RT_COMPUTATION_NS per period on the channel;
        // an ordinary thread is not capped (budget = period).
        let period = cfg.period_ns();
        let budget = if cfg.rt { RT_COMPUTATION_NS } else { period };
        ShellRun {
            port: ShellPort::new(service, pid, period, budget),
            cfg,
            shared: Arc::new(Mutex::new(Shared { rx, channel: None, failed: None })),
            surfaces: HashMap::new(),
            on_screen: None,
            v1_in_flight: Vec::new(),
            tick_times: Arc::new((0..TICK_RING).map(|_| AtomicU64::new(0)).collect()),
            measuring: false,
            transport: Samples::with_capacity(8192),
            handled: Samples::with_capacity(8192),
            tick_to_frame: Samples::with_capacity(8192),
            handle_cpu: Samples::with_capacity(8192),
            frames: 0,
            stamp_ok: 0,
            stamp_bad: 0,
            frame_bytes: (usize::MAX, 0),
            ignored: 0,
            thread_cpu_ns: 0,
            rusage_us: (0, 0),
            switches: (0, 0),
            measured_ns: 0,
            crash_detect_ns: None,
            frozen_frame_readable: None,
            last_presented: None,
            surface_ids: Vec::new(),
            pacer_late: Samples::with_capacity(8192),
            cap_throttled: 0,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn close_ports(&mut self) {
        self.port.close();
    }

    fn run(&mut self, child: &mut std::process::Child) -> Result<(), &'static str> {
        let mut buffer = Box::<ReceiveBuffer>::default();
        // Handshake: CONNECT -> CONNECTED (with the private port), then the shell binds the
        // target (control channel in the real shell) and sends its first TARGET_CONFIG.
        // The connect deadline is the receiver's.
        while self.lock().channel.is_none() {
            self.receive_one(&mut buffer, 100)?;
            let mut actions = Vec::new();
            self.lock().rx.tick(mach::now_ns(), &mut actions).map_err(|f| f.0)?;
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

        // Vsync pacer: BEGIN_FRAME at exact absolute deadlines (CVDisplayLink stand-in).
        // Ticks come from the receiver, which checks every FRAME against them.
        let stop = Arc::new(AtomicBool::new(false));
        let pacer = {
            let shared = self.shared.clone();
            let stop = stop.clone();
            let ticks = self.tick_times.clone();
            let cfg = self.cfg.clone();
            std::thread::spawn(move || {
                cfg.apply_scheduling();
                let interval = cfg.period_ns();
                let mut deadline = mach::now_ns() + interval;
                let mut late = Vec::with_capacity(8192);
                while !stop.load(Ordering::Relaxed) {
                    mach::sleep_until_ns(deadline);
                    let now = mach::now_ns();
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
                    while deadline <= mach::now_ns() {
                        deadline += interval;
                    }
                }
                late
            })
        };

        let warm_end = mach::now_ns() + (self.cfg.warmup * 1e9) as u64;
        let end = warm_end + (self.cfg.seconds * 1e9) as u64;
        let mut cpu_start = 0;
        let mut result = Ok(());
        loop {
            let now = mach::now_ns();
            if !self.measuring && now >= warm_end {
                self.measuring = true;
                cpu_start = mach::thread_cpu_ns();
                self.rusage_us = rusage_self_us();
                self.switches = context_switches();
                self.measured_ns = now;
            }
            if now >= end {
                break;
            }
            if let Err(reason) = self.receive_one(&mut buffer, 50) {
                result = Err(reason);
                break;
            }
            let mut actions = Vec::new();
            let ticked = {
                let mut shared = self.lock();
                let ticked = shared.rx.tick(mach::now_ns(), &mut actions).map_err(|f| f.0);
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
            // The CPU cap (contract §7.4) is charged by the next receive.
            self.apply(actions);
        }
        self.cap_throttled = self.port.throttled();
        let now = mach::now_ns();
        self.measured_ns = now.saturating_sub(self.measured_ns);
        self.thread_cpu_ns = mach::thread_cpu_ns().saturating_sub(cpu_start);
        let (user, system) = rusage_self_us();
        self.rusage_us = (user - self.rusage_us.0, system - self.rusage_us.1);
        let (voluntary, involuntary) = context_switches();
        self.switches = (voluntary - self.switches.0, involuntary - self.switches.1);
        stop.store(true, Ordering::Relaxed);
        for late in pacer.join().unwrap_or_default() {
            self.pacer_late.push(late);
        }
        if result.is_err() {
            // I1: the channel failed; nothing more goes to the host, off-screen buffers go.
            let mut actions = Vec::new();
            self.lock().rx.teardown(&mut actions);
            self.apply(actions);
        }
        if self.cfg.crash && result.is_ok() {
            // I1: kill the engine host and time the kernel's dead-name notification.
            let killed_at = mach::now_ns();
            unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
            let deadline = killed_at + 2_000_000_000;
            while mach::now_ns() < deadline && self.crash_detect_ns.is_none() {
                match self.port.receive_raw(&mut buffer, 100) {
                    RawReceived::DeadName(_) => self.crash_detect_ns = Some(mach::now_ns() - killed_at),
                    RawReceived::Message(raw) => {
                        for port in raw.ports {
                            mach::deallocate(port);
                        }
                    }
                    _ => {}
                }
            }
            let mut actions = Vec::new();
            {
                let mut shared = self.lock();
                shared.rx.transport_failed("host_died");
                shared.rx.teardown(&mut actions);
            }
            self.apply(actions);
            // The last presented surface stays valid after the host died: the shell can
            // keep showing it (frozen, under the crash panel) with its origin.
            if let Some((buffer_id, frame_id)) = self.last_presented {
                let stamp = self.surfaces.get(&(TARGET, buffer_id)).and_then(|s| s.read_stamp());
                self.frozen_frame_readable = Some(stamp == Some(frame_id));
            }
        }
        result
    }

    /// Receives at most one message and applies it.
    fn receive_one(&mut self, buffer: &mut ReceiveBuffer, timeout_ms: u32) -> Result<(), &'static str> {
        let raw = match self.port.receive_raw(buffer, timeout_ms) {
            RawReceived::Message(raw) => raw,
            RawReceived::TimedOut => return Ok(()),
            RawReceived::Ignored(_) => {
                self.ignored += 1;
                return Ok(());
            }
            RawReceived::DeadName(_) => return Err("host_died"),
            RawReceived::Fatal(reason) => return Err(reason),
        };
        let received_at = mach::now_ns();
        let cpu_before = mach::thread_cpu_ns();
        if raw.msgh_id == V1_FRAME {
            if !self.cfg.v1 {
                // A v1 FRAME carries a surface the v2 receiver never validated.
                mach::destroy_received(buffer);
                return Err("v1_frame_in_v2_mode");
            }
            return self.on_v1_frame(buffer, raw, received_at, cpu_before);
        }
        let envelope = mach::decode_raw(buffer, &raw, Direction::HostToShell)?;
        let mut actions = Vec::new();
        let mut is_frame = None;
        match &envelope.msg {
            Msg::Connect(_) => {
                // §3.1 steps 4-5 in the library: token, pinned audit token, private port,
                // CONNECTED, service port destroyed.
                let mut outbox = Outbox::new(256);
                let shared = self.shared.clone();
                let mut shared = shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                self.port
                    .accept(&mut shared.rx, &envelope, raw.ports, received_at, &mut outbox, &mut actions)
                    .map_err(|f| f.0)?;
                shared.channel = Some(Channel { host: self.port.host(), outbox });
            }
            Msg::BufferAdd(add) => {
                let (surface, facts) = mach::validate_surface(raw.ports[0], add)?;
                self.deliver(&envelope, Some(facts), received_at, &mut actions)?;
                self.surface_ids.push(surface.id());
                self.surfaces.insert((add.target, add.buffer_id), surface);
            }
            Msg::Frame(frame) => {
                is_frame = Some((frame.send_time_ns, frame.begin_frame_seq));
                self.frame_bytes = (self.frame_bytes.0.min(raw.size), self.frame_bytes.1.max(raw.size));
                self.deliver(&envelope, None, received_at, &mut actions)?;
            }
            _ => self.deliver(&envelope, None, received_at, &mut actions)?,
        }
        self.apply(actions);
        if let Some((send_time, begin_frame_seq)) = is_frame {
            self.record(received_at, send_time, begin_frame_seq, cpu_before);
        }
        Ok(())
    }

    /// Hands a message to the receiver through the port (a failure closes the port).
    fn deliver(
        &mut self,
        envelope: &Envelope,
        facts: Option<native_surface::state::HandleFacts>,
        now_ns: u64,
        actions: &mut Vec<Action>,
    ) -> Result<(), &'static str> {
        let shared = self.shared.clone();
        let mut shared = shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.port.deliver(&mut shared.rx, envelope, facts, now_ns, actions).map(|_| ()).map_err(|f| f.0)
    }

    fn record(&mut self, received_at: u64, send_time: u64, begin_frame_seq: u64, cpu_before: u64) {
        let done = mach::now_ns();
        let cpu = mach::thread_cpu_ns() - cpu_before;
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

    fn apply(&mut self, mut actions: Vec<Action>) {
        while !actions.is_empty() {
            let mut more = Vec::new();
            for action in actions {
                match action {
                    // CONNECTED is sent only by ShellPort::accept (with the private port).
                    Action::SendConnected { .. } => {
                        self.lock().failed.get_or_insert("connected_outside_accept");
                    }
                    Action::Present { target, role, frame_id, buffer_id, .. } => {
                        // "Composite": read the stamp through the shared mapping.
                        let stamp = self.surfaces.get(&(target, buffer_id)).and_then(|s| s.read_stamp());
                        if stamp == Some(frame_id) {
                            self.stamp_ok += 1;
                        } else {
                            self.stamp_bad += 1;
                        }
                        self.last_presented = Some((buffer_id, frame_id));
                        let replaced = self.on_screen.replace(frame_id);
                        let mut shared = self.lock();
                        shared.rx.displayed(target, role, frame_id, &mut more);
                        // The compositor no longer reads the frame this one replaced.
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
                        self.lock().send(Msg::Release(Release { target, frame_id, buffer_id, flags: 0 }))
                    }
                    Action::RequestRepaint { target } => {
                        let mut shared = self.lock();
                        if let Ok(Some(tick)) =
                            shared.rx.begin_frame(target, mach::now_ns(), self.cfg.period_ns() as u32)
                        {
                            shared.send(Msg::BeginFrame(tick));
                        }
                    }
                    Action::DropBuffer { target, buffer_id } => {
                        self.surfaces.remove(&(target, buffer_id));
                    }
                    _ => {}
                }
            }
            actions = more;
        }
    }

    /// engine-surface-v1 FRAME: one IOSurface send right per frame, validated per frame.
    fn on_v1_frame(
        &mut self,
        buffer: &mut ReceiveBuffer,
        raw: mach::RawMessage,
        received_at: u64,
        cpu_before: u64,
    ) -> Result<(), &'static str> {
        let body = &buffer.0[raw.payload_at..raw.size];
        if raw.ports.len() != 1 || body.len() != V1_FRAME_BODY {
            mach::destroy_received(buffer);
            return Err("v1_frame_structure");
        }
        let u32_at = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(body[at..at + 8].try_into().unwrap());
        let (magic, version) = (u32_at(0), u16::from_le_bytes([body[4], body[5]]));
        let target = u64_at(8);
        let frame_id = u64_at(32);
        let send_time = u64_at(48);
        let begin_frame_seq = u64_at(56);
        let (width, height) = (u32_at(64), u32_at(68));
        let surface_id = u32_at(92);
        let dirty_count = u32_at(100);
        let surface = Surface::from_port(raw.ports[0]);
        let header_ok = magic == V1_MAGIC && version == 1 && dirty_count <= 8 && width >= 1 && height >= 1;
        let Some(surface) = surface.filter(|_| header_ok) else {
            return Err("v1_frame_header");
        };
        // v1 ValidateSurface (AxioEngineEndpoint.mm).
        let valid = surface.width() == width as usize
            && surface.height() == height as usize
            && surface.pixel_format() == mach::PIXEL_FORMAT_BGRA
            && surface.plane_count() == 0
            && surface.bytes_per_element() == 4
            && surface.bytes_per_row() >= width as usize * 4
            && surface.alloc_size() >= surface.bytes_per_row() * height as usize
            && surface.id() == surface_id;
        if !valid {
            return Err("v1_surface_mismatch");
        }
        self.frame_bytes = (self.frame_bytes.0.min(raw.size), self.frame_bytes.1.max(raw.size));
        if surface.read_stamp() == Some(frame_id) {
            self.stamp_ok += 1;
        } else {
            self.stamp_bad += 1;
        }
        // Present-then-release: the previous frame is released once this one is shown.
        if let Some((previous, _surface)) = self.v1_in_flight.pop() {
            self.send_v1_release(target, previous);
        }
        self.v1_in_flight.push((frame_id, surface));
        self.record(received_at, send_time, begin_frame_seq, cpu_before);
        Ok(())
    }

    fn send_v1_release(&self, target: u64, frame_id: u64) {
        let mut body = [0u8; 24];
        body[0..4].copy_from_slice(&V1_MAGIC.to_le_bytes());
        body[4..6].copy_from_slice(&1u16.to_le_bytes());
        body[8..16].copy_from_slice(&target.to_le_bytes());
        body[16..24].copy_from_slice(&frame_id.to_le_bytes());
        if let Some(channel) = &self.lock().channel {
            mach::send_raw(channel.host, V1_RELEASE, &body, &[], MACH_MSG_PORT_DESCRIPTOR as u8, 0);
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
            "\"frames\":{},\"measured_s\":{:.3},\"fps\":{:.2},\"stamp_ok\":{},\"stamp_bad\":{},\"frame_msg_bytes\":[{},{}],\"ignored\":{},\"send_failures\":{},\"sends_coalesced\":{},\"receiver_failure\":\"{}\",\"audit_pinned\":{},\"rt_cap_throttled\":{},\"latency_transport\":{},\"latency_handled\":{},\"latency_tick_to_frame\":{},\"rx_handle_cpu\":{},\"rx_thread_cpu_per_frame_us\":{:.3},\"rx_process_cpu_per_frame_us\":{:.3},\"rx_context_switches\":[{},{}],\"pacer_late\":{},\"surface_ids\":{:?},\"crash_detect_us\":{},\"frozen_frame_readable\":{}",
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
            self.port.audit_pinned(),
            self.cap_throttled,
            self.transport.summary().json_us(),
            self.handled.summary().json_us(),
            self.tick_to_frame.summary().json_us(),
            self.handle_cpu.summary().json_us(),
            self.thread_cpu_ns as f64 / 1000.0 / frames,
            (self.rusage_us.0 + self.rusage_us.1) as f64 / frames,
            self.switches.0,
            self.switches.1,
            self.pacer_late.summary().json_us(),
            self.surface_ids,
            crash,
            self.frozen_frame_readable.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
        )
    }
}

// ---------------------------------------------------------------------------------------
// Producer (fake engine host)

pub fn producer(args: &Args) -> i32 {
    let mut cfg = Config::from(args);
    if args.flag("rt-shell") {
        cfg.rt = false;
    }
    cfg.apply_scheduling();
    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line).is_err() {
        return 64;
    }
    let mut parts = line.split_whitespace();
    let (Some(token_hex), Some(name)) = (parts.next(), parts.next()) else {
        return 64;
    };
    let Some(token) = mach::token_from_hex(token_hex) else {
        return 64;
    };
    let Ok(service) = mach::look_up(name) else {
        return 64;
    };
    let Ok(reply) = mach::allocate_receive_port(1024) else {
        return 70;
    };
    let parent = unsafe { libc::getppid() } as u32;
    let offered = CAPS_MASK & !(CAP_ACQUIRE_FENCES | CAP_RELEASE_FENCES);
    let mut host = Host { service, cfg: cfg.clone(), seq: 0, state: Producer::new(offered), ..Host::default() };
    host.send(
        &Msg::Connect(Connect {
            token,
            host_pid: std::process::id(),
            version_major: VERSION_MAJOR,
            version_minor: VERSION_MINOR,
            capabilities: offered,
        }),
        &[(reply, MACH_MSG_TYPE_MAKE_SEND)],
    );
    // Shutdown = stdin EOF (as on the engine pipe).
    let eof = Arc::new(AtomicBool::new(false));
    {
        let eof = eof.clone();
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut sink);
            eof.store(true, Ordering::Relaxed);
        });
    }
    let mut buffer = Box::<ReceiveBuffer>::default();
    let mut last_heartbeat = mach::now_ns();
    let mut code = 0;
    while !eof.load(Ordering::Relaxed) {
        let now = mach::now_ns();
        if host.connected && now - last_heartbeat >= 1_000_000_000 {
            host.heartbeat += 1;
            let beat = Msg::Heartbeat(Heartbeat { sequence: host.heartbeat, host_time_ns: now });
            host.send(&beat, &[]);
            last_heartbeat = now;
        }
        match mach::receive_raw(reply, &mut buffer, parent, 50) {
            RawReceived::Message(raw) => {
                if raw.msgh_id == V1_RELEASE {
                    let body = &buffer.0[raw.payload_at..raw.size];
                    if body.len() != 24 || !raw.ports.is_empty() {
                        code = 64;
                        break;
                    }
                    let frame_id = u64::from_le_bytes(body[16..24].try_into().unwrap());
                    if let Some(buffer_id) = host.v1_frames.remove(&frame_id) {
                        if let Some(target) = host.state.targets.get_mut(&TARGET) {
                            target.ring.insert(buffer_id, None);
                        }
                    }
                    continue;
                }
                let envelope = match mach::decode_raw(&mut buffer, &raw, Direction::ShellToHost) {
                    Ok(envelope) => envelope,
                    Err(reason) => {
                        eprintln!("producer: protocol error {reason}");
                        code = 64;
                        break;
                    }
                };
                if let Msg::Connected(_) = envelope.msg {
                    // Everything after CONNECT goes to the shell's private port.
                    mach::deallocate(host.service);
                    host.service = raw.ports[0];
                }
                if let Err(reason) = host.on_message(&envelope) {
                    eprintln!("producer: protocol error {reason}");
                    code = 64;
                    break;
                }
            }
            RawReceived::Fatal(reason) => {
                eprintln!("producer: channel error {reason}");
                code = 64;
                break;
            }
            _ => {}
        }
    }
    let (user, system) = rusage_self_us();
    println!(
        "{{\"frames_sent\":{},\"no_free_buffer\":{},\"send_failures\":{},\"frames_cancelled\":{},\"paint_send_cpu\":{},\"send_call\":{},\"rusage_user_us\":{},\"rusage_sys_us\":{},\"surface_ids\":{:?},\"exit\":{}}}",
        host.frames_sent,
        host.no_free_buffer,
        host.send_failures,
        host.frames_cancelled,
        host.paint_send_cpu.summary().json_us(),
        host.send_call.summary().json_us(),
        user,
        system,
        host.surfaces.values().map(|s| s.id()).collect::<Vec<_>>(),
        code
    );
    code
}

#[derive(Default)]
struct Host {
    /// The shell's service port until CONNECTED, then its private port.
    service: mach_port_t,
    cfg: Config,
    seq: u64,
    connected: bool,
    heartbeat: u64,
    state: Producer,
    config: Option<TargetConfig>,
    surfaces: HashMap<u32, Surface>,
    v1_frames: HashMap<u64, u32>,
    frames_sent: u64,
    frames_cancelled: u64,
    no_free_buffer: u64,
    send_failures: u64,
    paint_send_cpu: Samples,
    send_call: Samples,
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
            v1: false,
            qos: false,
            rt: false,
            crash: false,
            paint: 64,
        }
    }
}

impl Host {
    /// Bounded blocking send: a shell that stopped reading fails it after
    /// HOST_SEND_TIMEOUT_MS. The sequence number advances only when the message went out;
    /// a right sent with MOVE_SEND is consumed either way (see `mach::send_raw`).
    fn send(&mut self, msg: &Msg, ports: &[(mach_port_t, u32)]) -> bool {
        let seq = self.seq + 1;
        let encoded = wire::encode(seq, msg).expect("host builds valid messages");
        let ok = mach::send(self.service, encoded.as_bytes(), ports, HOST_SEND_TIMEOUT_MS) == 0;
        if ok {
            self.seq = seq;
        } else {
            self.send_failures += 1;
        }
        ok
    }

    fn on_message(&mut self, envelope: &Envelope) -> Result<(), &'static str> {
        self.state.on_message(envelope)?;
        match &envelope.msg {
            Msg::Connected(_) => self.connected = true,
            Msg::TargetConfig(config) => {
                self.config = Some(config.clone());
                if self.state.targets.contains_key(&config.target) {
                    return Ok(()); // resize: not exercised by the bench
                }
                self.state.targets.insert(config.target, ProducerTarget::default());
                for index in 0..self.cfg.buffers {
                    let buffer_id = index + 1;
                    let surface = Surface::create(self.cfg.width, self.cfg.height, mach::PIXEL_FORMAT_BGRA, false)
                        .ok_or("iosurface_create_failed")?;
                    let stride = surface.bytes_per_row() as u32;
                    if !self.cfg.v1 {
                        let mut planes = [Plane::default(); MAX_PLANES];
                        planes[0] = Plane { offset: 0, stride };
                        let add = Msg::BufferAdd(BufferAdd {
                            target: config.target,
                            total_bytes: stride as u64 * self.cfg.height as u64,
                            modifier: MODIFIER_LINEAR,
                            buffer_id,
                            width: self.cfg.width,
                            height: self.cfg.height,
                            fourcc: FOURCC_ARGB8888,
                            role: Role::Content,
                            storage: Storage::IoSurface,
                            plane_count: 1,
                            color: ColorSpace::Srgb,
                            alpha: AlphaMode::Premultiplied,
                            planes,
                        });
                        let port = surface.make_port();
                        self.send(&add, &[(port, MACH_MSG_TYPE_MOVE_SEND)]);
                    }
                    self.state.targets.get_mut(&config.target).unwrap().ring.insert(buffer_id, None);
                    self.surfaces.insert(buffer_id, surface);
                }
            }
            Msg::BeginFrame(tick) => self.on_begin_frame(tick.sequence),
            _ => {}
        }
        Ok(())
    }

    fn on_begin_frame(&mut self, sequence: u64) {
        let cpu_before = mach::thread_cpu_ns();
        let Some(config) = self.config.clone() else {
            return;
        };
        let Some((buffer_id, frame_id)) = self.state.acquire(TARGET) else {
            self.no_free_buffer += 1;
            return;
        };
        let paint = self.cfg.paint;
        let surface = &self.surfaces[&buffer_id];
        surface.paint(frame_id, paint as usize, paint as usize, 0xff00_0000 | (frame_id as u32 & 0xffffff));
        let paint_time = mach::now_ns();
        let ok = if self.cfg.v1 {
            let mut body = [0u8; V1_FRAME_BODY];
            let mut put = |at: usize, bytes: &[u8]| body[at..at + bytes.len()].copy_from_slice(bytes);
            put(0, &V1_MAGIC.to_le_bytes());
            put(4, &1u16.to_le_bytes());
            put(8, &TARGET.to_le_bytes());
            put(16, &1u64.to_le_bytes());
            put(24, &1u64.to_le_bytes());
            put(32, &frame_id.to_le_bytes());
            put(40, &paint_time.to_le_bytes());
            put(56, &sequence.to_le_bytes());
            put(64, &self.cfg.width.to_le_bytes());
            put(68, &self.cfg.height.to_le_bytes());
            put(72, &config.logical_width.to_le_bytes());
            put(76, &config.logical_height.to_le_bytes());
            put(80, &(config.scale_120 as f64 / 120.0).to_le_bytes());
            put(88, &1u32.to_le_bytes()); // format BGRA8
            put(92, &surface.id().to_le_bytes());
            put(96, &0u32.to_le_bytes()); // flags
            put(100, &1u32.to_le_bytes()); // dirty_count
            put(104, &0i32.to_le_bytes());
            put(108, &0i32.to_le_bytes());
            put(112, &(paint as i32).to_le_bytes());
            put(116, &(paint as i32).to_le_bytes());
            let port = surface.make_port();
            let send_time = mach::now_ns();
            body[48..56].copy_from_slice(&send_time.to_le_bytes());
            self.v1_frames.insert(frame_id, buffer_id);
            let before = mach::now_ns();
            let ok = mach::send_raw(
                self.service,
                V1_FRAME,
                &body,
                &[(port, MACH_MSG_TYPE_MOVE_SEND)],
                MACH_MSG_PORT_DESCRIPTOR as u8,
                HOST_SEND_TIMEOUT_MS,
            ) == 0;
            self.send_call.push(mach::now_ns() - before);
            ok
        } else {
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
                flags: 0,
                content_width: self.cfg.width,
                content_height: self.cfg.height,
                logical_width: config.logical_width,
                logical_height: config.logical_height,
                scale_120: config.scale_120,
                popup_x: 0,
                popup_y: 0,
                damage: vec![Rect { x: 0, y: 0, width: paint as i32, height: paint as i32 }],
            };
            frame.send_time_ns = mach::now_ns();
            let before = mach::now_ns();
            let ok = self.send(&Msg::Frame(frame), &[]);
            self.send_call.push(mach::now_ns() - before);
            ok
        };
        if ok {
            self.frames_sent += 1;
        } else {
            // Never sent: the buffer is free again, the frame id stays used.
            self.state.cancel(TARGET, buffer_id, frame_id);
            self.v1_frames.remove(&frame_id);
            self.frames_cancelled += 1;
        }
        self.paint_send_cpu.push(mach::thread_cpu_ns() - cpu_before);
    }
}
