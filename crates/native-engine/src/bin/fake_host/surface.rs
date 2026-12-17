//! TEST ONLY: the fake host's end of an engine-surface-v2 channel (M1 item 2). It connects
//! with the token from `init.surface`, registers three content buffers per target at the
//! first TARGET_CONFIG (shm on Linux, IOSurface on macOS), and paints solid frames whose
//! colour names the target and the document generation ([`pixel`]), so a test that reads
//! the compositor's output back knows which document every pixel came from.
//!
//! Requests come from the control thread ([`Request`]); the surface thread never blocks on
//! the shell for more than a few milliseconds and sends a HEARTBEAT every 500 ms.
//!
//! **Remote-layer mode** (`--presentation remote_layer`, contract §17a.1): no buffers and no
//! frames. CONNECT says `REMOTE_LAYER` (and `IME`); every TARGET_CONFIG is answered with
//! `layer_config` on the control channel (after `layer_delay_ms` when the size changed);
//! every input is logged as `{"input": {...}}` on stderr and acked: consumed when it names
//! the target's current document, dropped otherwise (the host's generation check).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use native_surface::state::{Producer, ProducerTarget};
use native_surface::wire::{
    self, AlphaMode, BufferAdd, ColorSpace, Connect, Envelope, Frame, Heartbeat, InputAck, Msg, Plane, Role, Storage,
    TargetConfig, TextMode, Verdict, BEGIN_FRAME_REPAINT, CAP_IME, CAP_REMOTE_LAYER, CONFIG_VISIBLE, FOURCC_ARGB8888,
    MAX_PLANES, VERSION_MAJOR, VERSION_MINOR,
};
use serde_json::{json, Value};

/// Buffers per target.
const RING: u32 = 3;

/// The colour of a frame of `gen` of `target` (BGRA in memory, opaque): red names the
/// target, green the generation, blue is fixed. Spaced so a colour-managed readback still
/// decodes it (`native_compositor::scene::decode_frame_pixel`).
pub fn pixel(target: u64, gen: u64) -> u32 {
    let r = 0x20 + (target as u32 % 6) * 0x20;
    let g = (gen as u32 % 8) * 0x20 + 0x10;
    let b = 0xc0;
    b | (g << 8) | (r << 16) | (0xff << 24)
}

pub enum Request {
    /// Paint `count` frames of `gen` for `target` (as soon as a buffer is free).
    Paint {
        target: u64,
        gen: u64,
        count: u32,
    },
    /// From now on a REPAINT request of `target` paints `gen` (None: paint nothing).
    Current {
        target: u64,
        gen: Option<u64>,
    },
    /// Paint even while the target's config says hidden (a dishonest host).
    PaintHidden(bool),
    Forget {
        target: u64,
    },
    /// Remote layer: answer a size change after this many ms (`None`: never answer).
    LayerDelay(Option<u64>),
    /// Remote layer: report the focused field (TEXT_INPUT) of `gen`.
    TextInput {
        target: u64,
        gen: u64,
        mode: TextMode,
    },
}

pub struct SurfaceHost {
    pub tx: mpsc::Sender<Request>,
}

fn note(value: Value) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{value}");
}

fn token_from_hex(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Starts the surface thread if `init.surface` names a channel. `remote`: the control
/// channel's writer, for a remote-layer host (its `layer_config` answers).
pub fn start(surface: &Value, identity: u32, remote: Option<Arc<super::Out>>) -> Option<SurfaceHost> {
    let token = token_from_hex(surface["token"].as_str()?)?;
    let transport = Transport::connect(surface)?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || run(transport, token, identity, rx, remote));
    Some(SurfaceHost { tx })
}

/// A remote-layer host's state: the control writer, when size changes are answered, and
/// what each target's tree has.
struct Remote {
    out: Arc<super::Out>,
    delay_ms: Option<u64>,
    /// Answers due: (when, target, config).
    due: Vec<(Instant, TargetConfig)>,
    /// The size and scale each target's tree has (as answered).
    size: BTreeMap<u64, (u32, u32, u32)>,
    /// The last input each target received (TEXT_INPUT names it).
    last_input: BTreeMap<u64, u64>,
}

struct Target {
    config: Option<TargetConfig>,
    /// Physical size of the registered ring.
    size: (u32, u32),
    pending: VecDeque<u64>,
    current: Option<u64>,
}

struct Host {
    transport: Transport,
    producer: Producer,
    seq: u64,
    identity: u32,
    targets: BTreeMap<u64, Target>,
    buffers: BTreeMap<(u64, u32), Pixels>,
    paint_hidden: bool,
    heartbeat: u64,
    frames_sent: u64,
    /// Frames are paced to the config's rate (a faster host fails its channel, §7.3).
    next_frame: Instant,
    remote: Option<Remote>,
}

impl Host {
    fn send(&mut self, msg: &Msg, handles: Handles) -> bool {
        self.seq += 1;
        let Ok(encoded) = wire::encode(self.seq, msg) else {
            self.seq -= 1;
            return false;
        };
        if self.transport.send(encoded.as_bytes(), msg, handles) {
            true
        } else {
            self.seq -= 1;
            false
        }
    }

    fn on_message(&mut self, envelope: &Envelope) -> Result<(), &'static str> {
        self.producer.on_message(envelope)?;
        if self.remote.is_some() {
            return self.on_remote(envelope);
        }
        match &envelope.msg {
            Msg::TargetConfig(config) => self.configure(config.clone()),
            Msg::BeginFrame(tick) if tick.flags & BEGIN_FRAME_REPAINT != 0 => {
                if let Some(t) = self.targets.get_mut(&tick.target) {
                    if let Some(gen) = t.current {
                        t.pending.push_back(gen);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Remote layer: configs are answered on the control channel, input is acked.
    fn on_remote(&mut self, envelope: &Envelope) -> Result<(), &'static str> {
        let (target, input_seq, gen, kind, detail) = match &envelope.msg {
            Msg::Connected(_) => return Ok(()),
            Msg::Release(_) | Msg::BeginFrame(_) => return Err("frame_message_in_remote_layer"),
            Msg::TargetConfig(config) => {
                let remote = self.remote.as_mut().unwrap();
                let size = (config.logical_width, config.logical_height, config.scale_120);
                let changed = remote.size.get(&config.target) != Some(&size);
                let visible = config.flags & CONFIG_VISIBLE != 0;
                let wait = if changed && visible { remote.delay_ms } else { Some(0) };
                note(
                    json!({"remote_config": {"target": config.target, "seq": config.config_seq, "w": size.0, "h": size.1,
                                              "flags": config.flags}}),
                );
                if let Some(ms) = wait {
                    remote.due.push((Instant::now() + Duration::from_millis(ms), config.clone()));
                }
                return Ok(());
            }
            Msg::Key(m) => {
                (m.target, m.input_seq, m.document_generation, "key", json!(String::from_utf16_lossy(&m.text)))
            }
            Msg::Pointer(m) => (m.target, m.input_seq, m.document_generation, "pointer", json!([m.x_256, m.y_256])),
            Msg::Wheel(m) => (m.target, m.input_seq, m.document_generation, "wheel", json!([m.dx_256, m.dy_256])),
            Msg::ImeSetComposition(m) => {
                (m.target, m.input_seq, m.document_generation, "ime_set", json!(String::from_utf16_lossy(&m.text)))
            }
            Msg::ImeCommit(m) => {
                (m.target, m.input_seq, m.document_generation, "ime_commit", json!(String::from_utf16_lossy(&m.text)))
            }
            Msg::ImeFinish(m) => (m.target, m.input_seq, m.document_generation, "ime_finish", Value::Null),
            Msg::ImeCancel(m) => (m.target, m.input_seq, m.document_generation, "ime_cancel", Value::Null),
            _ => return Ok(()),
        };
        let current = self.targets.get(&target).and_then(|t| t.current);
        let verdict = if current == Some(gen) { Verdict::Consumed } else { Verdict::Dropped };
        note(json!({"input": {"target": target, "seq": input_seq, "gen": gen, "kind": kind, "detail": detail,
                              "current": current, "verdict": format!("{verdict:?}")}}));
        self.remote.as_mut().unwrap().last_input.insert(target, input_seq);
        self.send(&Msg::InputAck(InputAck { target, input_seq, verdict }), Handles::None);
        Ok(())
    }

    /// Remote layer: the answers that are due.
    fn remote_due(&mut self) {
        let Some(remote) = self.remote.as_mut() else { return };
        let now = Instant::now();
        let (due, later): (Vec<_>, Vec<_>) =
            std::mem::take(&mut remote.due).into_iter().partition(|(at, _)| *at <= now);
        remote.due = later;
        for (_, config) in due {
            let size = (config.logical_width, config.logical_height, config.scale_120);
            remote.size.insert(config.target, size);
            remote.out.event(json!({"event": "layer_config", "target": config.target, "config_seq": config.config_seq,
                                    "w": size.0 as f64, "h": size.1 as f64, "scale": size.2 as f64 / 120.0}));
            note(
                json!({"layer_config": {"target": config.target, "seq": config.config_seq, "w": size.0, "h": size.1}}),
            );
        }
    }

    fn configure(&mut self, config: TargetConfig) {
        let target = config.target;
        let physical = |logical: u32| (logical as u64 * config.scale_120 as u64).div_ceil(120) as u32;
        let size = (physical(config.logical_width).max(1), physical(config.logical_height).max(1));
        let entry = self.targets.entry(target).or_insert(Target {
            config: None,
            size: (0, 0),
            pending: VecDeque::new(),
            current: None,
        });
        entry.config = Some(config);
        if entry.size.0 >= size.0 && entry.size.1 >= size.1 {
            return;
        }
        // (Re)register a ring at the new size once every old buffer is back.
        let old: Vec<u32> =
            self.producer.targets.get(&target).map(|t| t.ring.keys().copied().collect()).unwrap_or_default();
        if self.producer.targets.get(&target).is_some_and(|t| t.ring.values().any(Option::is_some)) {
            note(json!({"surface": "resize_while_in_flight", "target": target}));
            return;
        }
        for buffer_id in old {
            self.send(&Msg::BufferRemove(wire::BufferRemove { target, buffer_id }), Handles::None);
            self.buffers.remove(&(target, buffer_id));
        }
        let base = self.producer.targets.get(&target).map_or(0, |t| t.ring.keys().max().copied().unwrap_or(0));
        let mut ring = BTreeMap::new();
        for n in 1..=RING {
            let buffer_id = base + n;
            let Some(pixels) = Pixels::new(size.0, size.1) else {
                note(json!({"surface": "alloc_failed"}));
                return;
            };
            let add = BufferAdd {
                target,
                total_bytes: pixels.stride() as u64 * size.1 as u64,
                modifier: 0,
                buffer_id,
                width: size.0,
                height: size.1,
                fourcc: FOURCC_ARGB8888,
                role: Role::Content,
                storage: Pixels::STORAGE,
                plane_count: 1,
                color: ColorSpace::Srgb,
                alpha: AlphaMode::Opaque,
                planes: {
                    let mut planes = [Plane::default(); MAX_PLANES];
                    planes[0] = Plane { offset: 0, stride: pixels.stride() };
                    planes
                },
            };
            if self.send(&Msg::BufferAdd(add), pixels.handle()) {
                ring.insert(buffer_id, None);
                self.buffers.insert((target, buffer_id), pixels);
            }
        }
        self.producer.targets.insert(target, ProducerTarget { ring, last_begin_frame: 0, repaint: false });
        if let Some(t) = self.targets.get_mut(&target) {
            t.size = size;
        }
    }

    /// Paints what is pending, as far as free buffers allow.
    fn paint(&mut self) {
        let targets: Vec<u64> = self.targets.keys().copied().collect();
        for target in targets {
            loop {
                let t = &self.targets[&target];
                let (Some(config), Some(&gen)) = (t.config.clone(), t.pending.front()) else { break };
                if config.flags & CONFIG_VISIBLE == 0 && !self.paint_hidden {
                    break;
                }
                let size = t.size;
                if Instant::now() < self.next_frame {
                    break;
                }
                let Some((buffer_id, frame_id)) = self.producer.acquire(target) else { break };
                if let Some(pixels) = self.buffers.get_mut(&(target, buffer_id)) {
                    pixels.fill(pixel(target, gen), frame_id);
                }
                let now = now_ns();
                let frame = Frame {
                    target,
                    frame_id,
                    document_generation: gen,
                    navigation_generation: gen,
                    begin_frame_seq: 0,
                    input_seq: 0,
                    paint_time_ns: now,
                    send_time_ns: now,
                    identity: self.identity,
                    buffer_id,
                    config_seq: config.config_seq,
                    role: Role::Content,
                    flags: wire::FRAME_OPAQUE,
                    content_width: size
                        .0
                        .min((config.logical_width as u64 * config.scale_120 as u64).div_ceil(120) as u32),
                    content_height: size
                        .1
                        .min((config.logical_height as u64 * config.scale_120 as u64).div_ceil(120) as u32),
                    logical_width: config.logical_width,
                    logical_height: config.logical_height,
                    scale_120: config.scale_120,
                    popup_x: 0,
                    popup_y: 0,
                    damage: Vec::new(),
                };
                if self.send(&Msg::Frame(frame), Handles::None) {
                    self.frames_sent += 1;
                    let interval = Duration::from_secs(1) / config.frame_rate.max(1) as u32;
                    self.next_frame = Instant::now() + interval;
                    self.targets.get_mut(&target).unwrap().pending.pop_front();
                    note(json!({"surface": "frame", "target": target, "gen": gen, "frame_id": frame_id}));
                } else {
                    self.producer.cancel(target, buffer_id, frame_id);
                    break;
                }
            }
        }
    }
}

fn now_ns() -> u64 {
    use std::sync::OnceLock;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1
}

fn run(
    transport: Transport,
    token: [u8; 32],
    identity: u32,
    rx: mpsc::Receiver<Request>,
    out: Option<Arc<super::Out>>,
) {
    let capabilities = if out.is_some() { CAP_REMOTE_LAYER | CAP_IME } else { 0 };
    let remote = out.map(|out| Remote {
        out,
        delay_ms: Some(0),
        due: Vec::new(),
        size: BTreeMap::new(),
        last_input: BTreeMap::new(),
    });
    let mut host = Host {
        transport,
        producer: Producer::new(capabilities),
        seq: 0,
        identity,
        targets: BTreeMap::new(),
        buffers: BTreeMap::new(),
        paint_hidden: false,
        heartbeat: 0,
        frames_sent: 0,
        next_frame: Instant::now(),
        remote,
    };
    let connect = Msg::Connect(Connect {
        token,
        host_pid: std::process::id(),
        version_major: VERSION_MAJOR,
        version_minor: VERSION_MINOR,
        capabilities,
    });
    if !host.send(&connect, Handles::Reply) {
        note(json!({"surface": "connect_failed"}));
        return;
    }
    let mut last_beat = Instant::now();
    loop {
        loop {
            match rx.try_recv() {
                Ok(Request::Paint { target, gen, count }) => {
                    let t = host.targets.entry(target).or_insert(Target {
                        config: None,
                        size: (0, 0),
                        pending: VecDeque::new(),
                        current: None,
                    });
                    for _ in 0..count {
                        t.pending.push_back(gen);
                    }
                }
                Ok(Request::Current { target, gen }) => {
                    let t = host.targets.entry(target).or_insert(Target {
                        config: None,
                        size: (0, 0),
                        pending: VecDeque::new(),
                        current: None,
                    });
                    t.current = gen;
                }
                Ok(Request::PaintHidden(on)) => host.paint_hidden = on,
                Ok(Request::Forget { target }) => {
                    host.targets.remove(&target);
                    host.producer.targets.remove(&target);
                    host.buffers.retain(|(t, _), _| *t != target);
                }
                Ok(Request::LayerDelay(ms)) => {
                    if let Some(remote) = host.remote.as_mut() {
                        remote.delay_ms = ms;
                    }
                }
                Ok(Request::TextInput { target, gen, mode }) => {
                    let input_seq = host.remote.as_ref().and_then(|r| r.last_input.get(&target).copied()).unwrap_or(0);
                    let caret = wire::Rect { x: 10, y: 20, width: 2, height: 16 };
                    let text =
                        wire::TextInput { target, document_generation: gen, input_seq, caret, mode, composing: false };
                    host.send(&Msg::TextInput(text), Handles::None);
                    note(json!({"text_input": {"target": target, "gen": gen, "mode": format!("{mode:?}")}}));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        if host.producer.agreed.is_some() && last_beat.elapsed() >= Duration::from_millis(500) {
            host.heartbeat += 1;
            let beat = Msg::Heartbeat(Heartbeat { sequence: host.heartbeat, host_time_ns: now_ns() });
            host.send(&beat, Handles::None);
            last_beat = Instant::now();
        }
        match host.transport.receive(4) {
            Incoming::Message(envelope) => {
                if let Err(reason) = host.on_message(&envelope) {
                    note(json!({"surface": "protocol_error", "reason": reason}));
                    return;
                }
            }
            Incoming::Closed => {
                note(json!({"surface": "closed", "frames_sent": host.frames_sent}));
                return;
            }
            Incoming::Nothing => {}
        }
        if host.producer.agreed.is_some() && host.remote.is_none() {
            host.paint();
        }
        host.remote_due();
    }
}

enum Incoming {
    Message(Envelope),
    Closed,
    Nothing,
}

#[derive(Clone, Copy)]
enum Handles<'a> {
    None,
    /// CONNECT: the reply port (Mach) / nothing (Linux).
    Reply,
    #[allow(dead_code)]
    Buffer(&'a Pixels),
}

// ---------------------------------------------------------------------------------------
// Linux: SOCK_SEQPACKET at fd 4, sealed memfd buffers.

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, OwnedFd};

#[cfg(target_os = "linux")]
struct Transport {
    socket: OwnedFd,
    shell: u32,
}

#[cfg(target_os = "linux")]
impl Transport {
    fn connect(surface: &Value) -> Option<Transport> {
        let fd = surface["fd"].as_i64()? as i32;
        let socket = native_surface::fd::adopt_inherited(fd).ok()?;
        Some(Transport { socket, shell: std::os::unix::process::parent_id() })
    }

    fn send(&mut self, bytes: &[u8], _msg: &Msg, handles: Handles) -> bool {
        let fds: Vec<i32> = match handles {
            Handles::Buffer(pixels) => vec![pixels.fd.as_raw_fd()],
            _ => Vec::new(),
        };
        native_surface::fd::send_timeout(self.socket.as_raw_fd(), bytes, &fds, 1000).is_ok()
    }

    fn receive(&mut self, timeout_ms: u64) -> Incoming {
        use native_surface::fd::Received;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            match native_surface::fd::receive(self.socket.as_raw_fd(), self.shell, wire::Direction::ShellToHost, true) {
                Received::Message { envelope, .. } => return Incoming::Message(envelope),
                Received::Closed => return Incoming::Closed,
                Received::Fatal(reason) => {
                    note(json!({"surface": "receive_fatal", "reason": reason}));
                    return Incoming::Closed;
                }
                Received::Ignored(_) | Received::WouldBlock => {}
            }
            if Instant::now() >= deadline {
                return Incoming::Nothing;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(target_os = "linux")]
struct Pixels {
    fd: OwnedFd,
    map: native_surface::fd::WriteMapping,
    stride: u32,
    height: u32,
}

#[cfg(target_os = "linux")]
impl Pixels {
    const STORAGE: Storage = Storage::Shm;

    fn new(width: u32, height: u32) -> Option<Pixels> {
        let stride = width * 4;
        let size = stride as usize * height as usize;
        let fd = native_surface::fd::memfd("axio-fake-frame", size, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW).ok()?;
        let map = native_surface::fd::WriteMapping::new(fd.as_raw_fd(), size).ok()?;
        Some(Pixels { fd, map, stride, height })
    }
    fn stride(&self) -> u32 {
        self.stride
    }
    fn handle(&self) -> Handles<'_> {
        Handles::Buffer(self)
    }
    fn fill(&mut self, pixel: u32, _stamp: u64) {
        let words = self.stride as usize / 8 * self.height as usize;
        let pair = pixel as u64 | (pixel as u64) << 32;
        for i in 0..words {
            self.map.write_u64(i * 8, pair);
        }
    }
}

// ---------------------------------------------------------------------------------------
// macOS: the checked-in service, then the private port; IOSurface buffers.

#[cfg(target_os = "macos")]
struct Transport {
    /// The shell's service port until CONNECTED, then its private port.
    shell_port: u32,
    reply: u32,
    shell: u32,
    buffer: Box<native_surface::mach::ReceiveBuffer>,
}

#[cfg(target_os = "macos")]
impl Transport {
    fn connect(surface: &Value) -> Option<Transport> {
        let name = surface["service"].as_str()?;
        let shell_port = native_surface::mach::look_up(name).ok()?;
        let reply = native_surface::mach::allocate_receive_port(1024).ok()?;
        Some(Transport { shell_port, reply, shell: std::os::unix::process::parent_id(), buffer: Box::default() })
    }

    fn send(&mut self, bytes: &[u8], _msg: &Msg, handles: Handles) -> bool {
        const MAKE_SEND: u32 = 20; // MACH_MSG_TYPE_MAKE_SEND
        const MOVE_SEND: u32 = 17; // MACH_MSG_TYPE_MOVE_SEND
                                   // The surface's send right moves into the message: a producer that keeps one keeps
                                   // the surface "in use" (IOSurfaceIsInUse) and the compositor never retires it.
        let (ports, moved): (Vec<(u32, u32)>, Option<u32>) = match handles {
            Handles::Reply => (vec![(self.reply, MAKE_SEND)], None),
            Handles::Buffer(pixels) => {
                let port = pixels.surface.make_port();
                (vec![(port, MOVE_SEND)], Some(port))
            }
            Handles::None => (Vec::new(), None),
        };
        let sent = native_surface::mach::send(self.shell_port, bytes, &ports, 1000) == 0;
        if let (false, Some(port)) = (sent, moved) {
            native_surface::mach::deallocate(port);
        }
        sent
    }

    fn receive(&mut self, timeout_ms: u64) -> Incoming {
        use native_surface::mach::Received;
        match native_surface::mach::receive(
            self.reply,
            &mut self.buffer,
            self.shell,
            wire::Direction::ShellToHost,
            timeout_ms as u32,
        ) {
            Received::Message { envelope, ports, .. } => {
                if let Msg::Connected(_) = envelope.msg {
                    if let Some(&private) = ports.first() {
                        native_surface::mach::deallocate(self.shell_port);
                        self.shell_port = private;
                    }
                } else {
                    for port in ports {
                        native_surface::mach::deallocate(port);
                    }
                }
                Incoming::Message(envelope)
            }
            Received::DeadName(_) => Incoming::Closed,
            Received::Fatal(reason) => {
                note(json!({"surface": "receive_fatal", "reason": reason}));
                Incoming::Closed
            }
            Received::Ignored(_) | Received::TimedOut => Incoming::Nothing,
        }
    }
}

#[cfg(target_os = "macos")]
struct Pixels {
    surface: native_surface::mach::Surface,
}

#[cfg(target_os = "macos")]
impl Pixels {
    const STORAGE: Storage = Storage::IoSurface;

    fn new(width: u32, height: u32) -> Option<Pixels> {
        let surface = native_surface::mach::Surface::create(width, height, u32::from_be_bytes(*b"BGRA"), false)?;
        Some(Pixels { surface })
    }
    fn stride(&self) -> u32 {
        self.surface.bytes_per_row() as u32
    }
    fn handle(&self) -> Handles<'_> {
        Handles::Buffer(self)
    }
    fn fill(&mut self, pixel: u32, _stamp: u64) {
        let (w, h) = (self.surface.width(), self.surface.height());
        // `paint` stamps the first 8 bytes; write the pixel pair there too.
        self.surface.paint(pixel as u64 | (pixel as u64) << 32, w, h, pixel);
    }
}
