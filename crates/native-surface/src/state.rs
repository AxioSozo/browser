//! Shell-side receiver state machine (contracts/engine-surface-v2.md §6–§11, §15, §16).
//!
//! Platform-neutral: the transport layer authenticates the sender, checks handle counts
//! and handle types, then hands the decoded envelope plus the facts it established about
//! the handle ([`HandleFacts`]) to [`Receiver::on_message`]. Everything that decides
//! which pixels may appear in which tab, with which origin in the address bar, lives here
//! so it can be property-tested without a kernel.
//!
//! # Who decides what is on screen
//!
//! The **navigation record** of a target (generation + origin) is written only by the
//! shell, from the commit the engine's *parent* process reports on the control channel
//! ([`Receiver::bind_target`], [`Receiver::commit`]). Frames refer to it and never define
//! it. The generation check therefore defends against *stale* frames of an honest host;
//! it cannot prove which origin a *compromised* host painted (contract §16).
//!
//! # The cover
//!
//! From a bind or a commit the content is covered (a placeholder showing the address
//! bar's origin) until [`Receiver::first_paint`] of the committed generation and a content
//! frame of that generation are both in ([`Action::Uncover`]). Frames presented before go
//! under the cover, input is dropped and popups wait. Nothing else lifts it: no frame, no
//! repaint, no recovery, no same-origin commit (contract §16).
//!
//! # One call, one UI transaction
//!
//! Every action a single call appends to `out` belongs to one UI transaction: the shell
//! applies them together (one `CATransaction`, one Wayland commit), so the address bar
//! ([`Action::Navigate`]), the content and the overlays change at once.
//!
//! # Frame lifetime
//!
//! accepted → (held | waiting for fences) → presented → displayed → retired → RELEASE.
//! A frame that was never presented is released at once when it goes stale. A presented
//! frame is released only after the compositor reports its last read finished
//! ([`Receiver::retired`]); replacing it, removing it, closing its tab or failing the
//! channel never releases it early.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use crate::latest::{Offer, Paced};
use crate::wire::{
    self, AlphaMode, BeginFrame, BufferAdd, ColorSpace, Envelope, Frame, Msg, Rect, Role, Storage, TargetConfig,
    TextMode, Verdict, BEGIN_FRAME_REPAINT, CAPS_MASK, CAP_ACQUIRE_FENCES, CAP_CUSTOM_CURSOR, CAP_DRAG,
    CAP_EXTERNAL_BEGIN_FRAME, CAP_IME, CAP_POPUP_SURFACES, CAP_RELEASE_FENCES, CAP_REMOTE_LAYER, CONFIG_FOCUSED,
    CONFIG_OCCLUDED, CONFIG_VISIBLE, FRAME_ACQUIRE_FENCE, MAX_DAMAGE, MAX_PLANES, TOKEN_LEN, VERSION_MAJOR,
    VERSION_MINOR,
};

/// The generation of a target bound before its first document committed
/// ([`Receiver::bind_target`] with [`NO_DOCUMENT`]): covered, every frame of a document
/// waits for its commit, and nothing of generation zero is ever shown.
pub const NO_DOCUMENT: Generation = (0, 0);

/// Shell-side id of a committed origin (an index into the shell's origin table).
pub type OriginId = u64;
/// (document_generation, navigation_generation); both advance together (engine-stream §3).
pub type Generation = (u64, u64);

/// Descriptors one message can carry (4 planes + 1 fence); every channel reserves room for
/// them on top of its registered buffers, so receiving never runs the process out.
pub const IN_FLIGHT_DESCRIPTORS: usize = MAX_PLANES + 1;

/// Descriptors the transport keeps for one frame that waits for its fences: the explicit
/// acquire fence and the buffer's exported write fence (Linux sync_files; none on macOS).
/// At most one frame per role and target waits (a newer one supersedes it, and the
/// transport closes the superseded frame's fences), so a channel's fences are bounded by
/// `max_targets × 2 × FENCE_DESCRIPTORS_PER_WAITING_FRAME` and reserved in the ledger.
pub const FENCE_DESCRIPTORS_PER_WAITING_FRAME: usize = 2;

/// Default process-wide byte budget for registered buffers across all hosts (contract
/// §6.2). Every channel reserves its whole `max_channel_bytes` (1 GiB) when it opens, so
/// this number is the count of hosts the shell runs at once: 8.
pub const DEFAULT_PROCESS_BYTES: u64 = 8 << 30;

/// Descriptors the shell keeps for itself (windows, fonts, files, sockets) out of the
/// ledger's descriptor budget (contract §6.2).
pub const DEFAULT_RESERVED_DESCRIPTORS: usize = 1024;

/// Damage records kept per slot for frames presented and not yet reported displayed.
const MAX_UNSEEN: usize = 16;

/// A registered object may be at most this much larger than its declared `total_bytes`
/// (allocator rounding: 16 KiB pages on Apple silicon, IOSurface row/plane alignment).
pub const SIZE_SLACK: u64 = 64 << 10;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_targets: usize,
    pub content_buffers: usize,
    pub popup_buffers: usize,
    pub cursor_buffers: usize,
    /// Real bytes of all buffers registered on one channel.
    pub max_channel_bytes: u64,
    /// Descriptors the shell keeps open for one channel's buffers (dma-buf planes; shm
    /// descriptors are closed right after mapping and cost none).
    pub max_channel_descriptors: usize,
    /// A frame for a not-yet-committed generation (or a popup waiting for its content)
    /// is held at most this long.
    pub hold_timeout_ns: u64,
    pub heartbeat_timeout_ns: u64,
    /// From spawn to CONNECT.
    pub connect_timeout_ns: u64,
    /// From the first frame of a run of waiting frames (one role, newer frames replacing
    /// older ones) to a frame of the run being ready (contract §7.5).
    pub fence_timeout_ns: u64,
    /// Token bucket for host-driven messages that no credit bounds (HEARTBEAT, and FRAME
    /// or INPUT_ACK naming a closed target). FRAME for a live target is bounded by ticks or
    /// the frame budget, INPUT_ACK by inputs sent, and a SURFACE_HIDE that removes a popup
    /// by the popup frames before it (one that removes nothing costs nothing). Over it is
    /// fatal (`flood`).
    pub messages_per_second: u32,
    pub message_burst: u32,
    /// Page-driven latest-state messages (CURSOR, TEXT_INPUT) delivered at once, per
    /// channel. Over it they are deferred to the next [`Receiver::tick`], never fatal
    /// (contract §7.4, [`crate::latest`]).
    pub latest_state_per_second: u32,
    pub latest_state_burst: u32,
    /// Token bucket for BUFFER_ADD and BUFFER_REMOVE (each costs a kernel lookup or mmap).
    pub registrations_per_second: u32,
    pub registration_burst: u32,
    /// Without EXTERNAL_BEGIN_FRAME: frames above the config's frame_rate, as a burst, per
    /// role. The burst used is at least the role's ring (`content_buffers`,
    /// `popup_buffers`), so a host that queued a full ring while the shell was late is
    /// never failed for delivering it.
    pub frame_burst: u32,
    /// Without EXTERNAL_BEGIN_FRAME: the frame budget refills this many percent faster
    /// than the config's frame_rate (clock drift between host and shell).
    pub frame_rate_tolerance_percent: u32,
    /// An unconsumed key falls back to a shell shortcut only if its ack came this fast.
    pub input_ack_window_ns: u64,
    /// Inputs remembered per target for acks (older acks get no fallback).
    pub remembered_inputs: usize,
    /// TARGET_CONFIGs remembered per target; a frame for an older one is stale.
    pub remembered_configs: usize,
}

impl Limits {
    /// Descriptors one channel reserves from the [`Ledger`]: its registered buffers, one
    /// message in flight, and the fences of every frame that may wait at once.
    pub fn channel_descriptors(&self) -> usize {
        self.max_channel_descriptors
            + IN_FLIGHT_DESCRIPTORS
            + self.max_targets * 2 * FENCE_DESCRIPTORS_PER_WAITING_FRAME
    }

    /// Self-paced frame budget of one role: (frames per second, burst).
    fn frame_budget(&self, frame_rate: u32, role: Role) -> (u32, u32) {
        let rate = frame_rate + (frame_rate * self.frame_rate_tolerance_percent).div_ceil(100);
        let ring = match role {
            Role::Popup => self.popup_buffers,
            _ => self.content_buffers,
        };
        (rate, self.frame_burst.max(ring as u32))
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_targets: 64,
            content_buffers: 6,
            popup_buffers: 3,
            cursor_buffers: 2,
            max_channel_bytes: 1 << 30,
            max_channel_descriptors: 128,
            hold_timeout_ns: 1_000_000_000,
            heartbeat_timeout_ns: 5_000_000_000,
            connect_timeout_ns: 5_000_000_000,
            fence_timeout_ns: 100_000_000,
            messages_per_second: 2_000,
            message_burst: 256,
            latest_state_per_second: 2_000,
            latest_state_burst: 256,
            registrations_per_second: 128,
            registration_burst: 128,
            frame_burst: 4,
            frame_rate_tolerance_percent: 5,
            input_ack_window_ns: 500_000_000,
            remembered_inputs: 256,
            remembered_configs: 8,
        }
    }
}

/// Identity of the kernel object behind a handle: IOSurfaceID on macOS, (st_dev, st_ino)
/// of the dmabuf or memfd on Linux. Two registrations with the same key alias pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HandleKey(pub u64, pub u64);

/// What the transport proved about a BUFFER_ADD handle before calling the state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandleFacts {
    /// Plane 0's object.
    pub key: HandleKey,
    /// Further distinct objects (multi-plane dma-bufs), if any.
    pub more_keys: [Option<HandleKey>; MAX_PLANES - 1],
    /// Bytes the handles really pin, each distinct object counted once
    /// (IOSurfaceGetAllocSize, fstat size, dma-buf fdinfo size).
    pub bytes: u64,
    /// Descriptors the shell keeps open for this buffer after import.
    pub descriptors: u32,
}

impl HandleFacts {
    /// One object, no descriptor kept open (IOSurface, shm after mmap).
    pub fn new(key: HandleKey, bytes: u64) -> HandleFacts {
        HandleFacts { key, more_keys: [None; MAX_PLANES - 1], bytes, descriptors: 0 }
    }
    fn keys(&self) -> impl Iterator<Item = HandleKey> + '_ {
        std::iter::once(self.key).chain(self.more_keys.iter().flatten().copied())
    }
}

/// Damage relative to the frame the compositor displayed last in this slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Damage {
    Full,
    Rects(Vec<Rect>),
}

impl Damage {
    fn union(&self, other: &Damage) -> Damage {
        match (self, other) {
            (Damage::Rects(a), Damage::Rects(b)) if a.len() + b.len() <= MAX_DAMAGE => {
                Damage::Rects(a.iter().chain(b).copied().collect())
            }
            _ => Damage::Full,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    // ---- Outgoing to the host. Never emitted after the channel failed.
    SendConnected {
        capabilities: u64,
        version_minor: u16,
    },
    /// Send RELEASE for this frame (exactly once per accepted frame).
    Release {
        target: u64,
        frame_id: u64,
        buffer_id: u32,
    },
    /// The target needs a full repaint: send it a BEGIN_FRAME from
    /// [`Receiver::begin_frame`] now (it carries [`BEGIN_FRAME_REPAINT`]).
    RequestRepaint {
        target: u64,
    },

    // ---- To the compositor and the UI: one call's actions are one UI transaction.
    /// The address bar of `target` shows `origin` from now on. Every frame of an older
    /// generation leaves the screen in the same transaction (the matching [`Action::Remove`]s
    /// follow), and the content area is covered: a placeholder showing `origin`, the cover
    /// of contract §16, until [`Action::Uncover`]. Frames of `generation` presented
    /// meanwhile go under the cover. The cursor resets to the arrow, the IME candidate
    /// window closes. Every commit covers, also one that keeps the origin.
    Navigate {
        target: u64,
        generation: Generation,
        origin: OriginId,
    },
    /// Lift the cover of `target`: the host reported `first_paint` of the committed
    /// `generation` ([`Receiver::first_paint`]) and a content frame of it is presented (in
    /// this transaction or before). Nothing else lifts the cover (contract §16).
    Uncover {
        target: u64,
        generation: Generation,
    },
    /// Show this frame. `generation` is the committed generation and `origin` the address
    /// bar's origin for it. Popups are clipped to `clip` (the target's content rect, logical
    /// px). When the compositor stops reading the buffer it MUST call
    /// [`Receiver::retired`] (exactly once per Present).
    Present {
        target: u64,
        role: Role,
        frame_id: u64,
        buffer_id: u32,
        identity: u32,
        generation: Generation,
        origin: OriginId,
        input_seq: u64,
        config_seq: u32,
        content_size: (u32, u32),
        logical_size: (u32, u32),
        scale_120: u32,
        popup_position: (i32, i32),
        clip: Rect,
        damage: Damage,
    },
    /// Take this frame off screen now (the compositor then retires it).
    Remove {
        target: u64,
        role: Role,
        frame_id: u64,
    },
    /// The transport watches this frame's fences (the explicit acquire fence and, for a
    /// dma-buf, the buffer's exported write fence) without blocking, and calls
    /// [`Receiver::fence_signalled`]. [`Receiver::tick`] fails the channel at the deadline.
    AwaitFence {
        target: u64,
        frame_id: u64,
        buffer_id: u32,
        deadline_ns: u64,
    },
    /// Unmap / CFRelease the transport's handle for this buffer (local; no message).
    DropBuffer {
        target: u64,
        buffer_id: u32,
    },
    /// `buffer_id` 0: CSS keyword `kind`. Otherwise the shell copies the cursor buffer's
    /// pixels while applying this action and shows the bitmap only while its whole image
    /// rectangle (pointer − hotspot, `size`) lies inside the target's content rect.
    SetCursor {
        target: u64,
        kind: u16,
        buffer_id: u32,
        hotspot: (u16, u16),
        size: (u32, u32),
        scale_120: u32,
    },
    ResetCursor {
        target: u64,
    },
    /// `caret` is clamped to the target's content rect (logical px).
    TextInput {
        target: u64,
        mode: TextMode,
        caret: Rect,
        composing: bool,
    },
    /// Turn secure keyboard entry on or off for this target (macOS EnableSecureEventInput).
    SecureInput {
        target: u64,
        enabled: bool,
    },
    /// A page-driven message about this target was impossible (a cursor naming a buffer it
    /// does not have, a hotspot outside its image, a text input for an input never sent).
    /// The receiver has closed the target (the Remove, Release and DropBuffer actions of
    /// the close follow in this transaction); the shell closes it on the control channel
    /// and shows that tab's panel. The channel and every other tab stay up (contract §7.4).
    EndTarget {
        target: u64,
        reason: &'static str,
    },
    /// `fallback`: an unconsumed key may run a shell shortcut *lookup* (never a replay
    /// into the responder chain). False when the ack came late, the target lost focus, or
    /// the input was aimed at a document that is no longer current.
    InputVerdict {
        target: u64,
        input_seq: u64,
        verdict: Verdict,
        fallback: bool,
    },
}

/// Why the channel failed. The shell closes the channel, kills the host and shows the
/// crash panel for that engine's tabs only (I1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure(pub &'static str);

/// Outcome of a message that did not fail the channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Accepted,
    /// From a sender that is not the authenticated host (dropped, never fatal: on macOS
    /// any same-user process can find the service name).
    Ignored(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    AwaitConnect,
    Connected,
    Failed(&'static str),
}

// ---------------------------------------------------------------------------------------
// Process-wide budget (F4): every channel reserves its whole per-channel budget when it
// opens, so one host's exhaustion can never take descriptors or bytes from another.

#[derive(Debug)]
struct LedgerState {
    bytes_free: u64,
    descriptors_free: usize,
    /// Live target id -> channel. Target ids are unique across channels.
    targets: HashMap<u64, u64>,
    /// Every target id ever bound (never reused, on any channel).
    ever: HashSet<u64>,
    next_channel: u64,
}

#[derive(Debug)]
pub struct Ledger {
    state: Mutex<LedgerState>,
}

impl Ledger {
    pub fn new(max_bytes: u64, max_descriptors: usize) -> Arc<Ledger> {
        Arc::new(Ledger {
            state: Mutex::new(LedgerState {
                bytes_free: max_bytes,
                descriptors_free: max_descriptors,
                targets: HashMap::new(),
                ever: HashSet::new(),
                next_channel: 1,
            }),
        })
    }

    /// The shell process's budget: raises RLIMIT_NOFILE's soft limit to its hard limit,
    /// keeps `reserved_descriptors` for everything else the shell opens, and budgets the
    /// rest for hosts' buffers; `max_bytes` of registered buffers across all hosts.
    pub fn for_process(max_bytes: u64, reserved_descriptors: usize) -> Arc<Ledger> {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return Ledger::new(max_bytes, 0);
        }
        // macOS reports an infinite hard limit but refuses more than kern.maxfilesperproc.
        let wanted = limit.rlim_max.min(1 << 20);
        if wanted > limit.rlim_cur {
            let raised = libc::rlimit { rlim_cur: wanted, rlim_max: limit.rlim_max };
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
                limit.rlim_cur = wanted;
            }
        }
        let soft = usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX);
        Ledger::new(max_bytes, soft.saturating_sub(reserved_descriptors))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LedgerState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// (bytes, descriptors) not reserved by any open channel.
    pub fn free(&self) -> (u64, usize) {
        let state = self.lock();
        (state.bytes_free, state.descriptors_free)
    }

    /// Reserves one channel's whole budget, or refuses to open it (the shell then does not
    /// spawn that host: a shell-side error for the new tab, never another host's failure).
    pub fn open_channel(self: &Arc<Self>, limits: &Limits) -> Result<Reservation, Failure> {
        let mut state = self.lock();
        let descriptors = limits.channel_descriptors();
        if state.bytes_free < limits.max_channel_bytes || state.descriptors_free < descriptors {
            return Err(Failure("shell_budget_exhausted"));
        }
        state.bytes_free -= limits.max_channel_bytes;
        state.descriptors_free -= descriptors;
        let channel = state.next_channel;
        state.next_channel += 1;
        Ok(Reservation { ledger: self.clone(), channel, bytes: limits.max_channel_bytes, descriptors })
    }
}

/// One channel's reserved share of the [`Ledger`]; returned when dropped.
#[derive(Debug)]
pub struct Reservation {
    ledger: Arc<Ledger>,
    channel: u64,
    bytes: u64,
    descriptors: usize,
}

impl Reservation {
    pub fn channel(&self) -> u64 {
        self.channel
    }
    fn claim_target(&self, target: u64) -> Result<(), Failure> {
        let mut state = self.ledger.lock();
        if !state.ever.insert(target) {
            return Err(Failure("shell_reused_target_id"));
        }
        state.targets.insert(target, self.channel);
        Ok(())
    }
    fn release_target(&self, target: u64) {
        let mut state = self.ledger.lock();
        if state.targets.get(&target) == Some(&self.channel) {
            state.targets.remove(&target);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut state = self.ledger.lock();
        state.bytes_free += self.bytes;
        state.descriptors_free += self.descriptors;
        let channel = self.channel;
        state.targets.retain(|_, owner| *owner != channel);
    }
}

// ---------------------------------------------------------------------------------------
// Token bucket (F5)

#[derive(Clone, Copy, Debug)]
pub(crate) struct Bucket {
    /// Tokens × 10^9 (one token per 10^9 units), so refill is exact in integers.
    units: u128,
    last_ns: u64,
    per_second: u64,
    burst: u64,
}

impl Bucket {
    pub(crate) fn new(per_second: u32, burst: u32, now_ns: u64) -> Bucket {
        Bucket {
            units: burst as u128 * 1_000_000_000,
            last_ns: now_ns,
            per_second: per_second as u64,
            burst: burst as u64,
        }
    }
    pub(crate) fn take(&mut self, now_ns: u64) -> bool {
        let elapsed = now_ns.saturating_sub(self.last_ns) as u128;
        self.last_ns = self.last_ns.max(now_ns);
        let cap = self.burst as u128 * 1_000_000_000;
        self.units = (self.units + elapsed * self.per_second as u128).min(cap);
        if self.units >= 1_000_000_000 {
            self.units -= 1_000_000_000;
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------------------
// Per-target state

#[derive(Clone, Debug)]
struct Buffer {
    role: Role,
    width: u32,
    height: u32,
    bytes: u64,
    descriptors: u32,
    keys: Vec<HandleKey>,
    storage: Storage,
    /// Frame accepted on this buffer and not yet released.
    in_flight: Option<u64>,
    _color: ColorSpace,
    _alpha: AlphaMode,
}

#[derive(Clone, Debug)]
struct FrameRec {
    frame_id: u64,
    buffer_id: u32,
    role: Role,
    generation: Generation,
    config_seq: u32,
    content: (u32, u32),
    logical: (u32, u32),
    scale_120: u32,
    popup_position: (i32, i32),
    damage: Damage,
    input_seq: u64,
    since_ns: u64,
}

#[derive(Clone, Debug)]
struct Slot {
    /// Waiting for its commit (future generation) or, for a popup, for content of its
    /// generation.
    held: Option<FrameRec>,
    /// Waiting for its fences.
    fenced: Option<FrameRec>,
    /// When the unbroken run of frames waiting in `fenced` began: a newer waiting frame
    /// supersedes the older one but keeps its deadline (contract §7.5).
    fenced_since: u64,
    /// Last presented frame (pending or on screen) and not removed.
    latest: Option<FrameRec>,
    /// Damage since the frame the compositor displayed last.
    damage: Damage,
    /// Each frame presented since the frame the compositor displayed last, oldest first,
    /// with its own damage: a `displayed` that lags behind the newest Present still
    /// yields exact damage (the union of the frames after it).
    unseen: VecDeque<(u64, Damage)>,
    /// Highest BEGIN_FRAME this role answered.
    tick_answered: u64,
}

impl Default for Slot {
    fn default() -> Self {
        Slot {
            held: None,
            fenced: None,
            fenced_since: 0,
            latest: None,
            damage: Damage::Full,
            unseen: VecDeque::new(),
            tick_answered: 0,
        }
    }
}

impl Slot {
    /// The next Present repaints everything (what the compositor shows is unknown).
    fn reset_damage(&mut self) {
        self.damage = Damage::Full;
        self.unseen.clear();
    }
}

/// A presented frame the compositor has not retired yet.
#[derive(Clone, Copy, Debug)]
struct Shown {
    buffer_id: u32,
    role: Role,
    generation: Generation,
}

#[derive(Clone, Copy, Debug)]
struct SentInput {
    input_seq: u64,
    sent_ns: u64,
    document_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CursorState {
    kind: u16,
    buffer_id: u32,
    hotspot: (u16, u16),
    scale_120: u32,
}

/// The page-driven latest-state kinds of the surface channel (contract §7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Latest {
    Cursor,
    TextInput,
}

/// A CURSOR or TEXT_INPUT that passed every fatal check and waits to be applied
/// (deferred to the next tick, or held for its document's commit).
#[derive(Clone, Debug)]
enum LatestMsg {
    Cursor(wire::Cursor),
    Text(wire::TextInput),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TextState {
    mode: TextMode,
    caret: Rect,
    composing: bool,
}

#[derive(Clone, Debug)]
struct Target {
    committed: Generation,
    origin: OriginId,
    buffers: BTreeMap<u32, Buffer>,
    content: Slot,
    popup: Slot,
    configs: VecDeque<TargetConfig>,
    ticks_sent: u64,
    repaint: bool,
    /// Self-paced frame budgets, content and popup (one each, like one tick per role).
    frame_buckets: [Option<Bucket>; 2],
    input_sent: u64,
    input_acked: u64,
    inputs: VecDeque<SentInput>,
    /// Generation of the content frame the compositor displayed last.
    displayed: Option<Generation>,
    /// Presented and not retired.
    presented: BTreeMap<u64, Shown>,
    cursor: Option<CursorState>,
    text: Option<TextState>,
    secure: bool,
    /// The content is covered (contract §16): from the bind or a commit until
    /// `first_paint` of the committed generation and a content frame of it.
    covered: bool,
    /// The host reported `first_paint` of the committed generation.
    painted: bool,
}

impl Target {
    fn new(generation: Generation, origin: OriginId) -> Target {
        Target {
            committed: generation,
            origin,
            buffers: BTreeMap::new(),
            content: Slot::default(),
            popup: Slot::default(),
            configs: VecDeque::new(),
            ticks_sent: 0,
            repaint: false,
            frame_buckets: [None, None],
            input_sent: 0,
            input_acked: 0,
            inputs: VecDeque::new(),
            displayed: None,
            presented: BTreeMap::new(),
            cursor: None,
            text: None,
            secure: false,
            covered: true,
            painted: false,
        }
    }
    fn slot(&mut self, role: Role) -> &mut Slot {
        match role {
            Role::Popup => &mut self.popup,
            _ => &mut self.content,
        }
    }
    fn config(&self) -> Option<&TargetConfig> {
        self.configs.back()
    }
    fn focused(&self) -> bool {
        self.config().is_some_and(|c| c.flags & CONFIG_FOCUSED != 0 && c.flags & CONFIG_VISIBLE != 0)
    }
    fn visible(&self) -> bool {
        self.config().is_some_and(|c| c.flags & CONFIG_VISIBLE != 0 && c.flags & CONFIG_OCCLUDED == 0)
    }
    fn presents(&self, buffer_id: u32) -> bool {
        self.presented.values().any(|shown| shown.buffer_id == buffer_id)
    }
    /// Secure keyboard entry belongs on: focused, visible, a password field, app active.
    fn wants_secure(&self, app_active: bool) -> bool {
        app_active && self.focused() && self.text.as_ref().is_some_and(|text| text.mode == TextMode::Password)
    }
    fn content_rect(&self) -> Rect {
        match self.config() {
            Some(c) => Rect { x: 0, y: 0, width: c.logical_width as i32, height: c.logical_height as i32 },
            None => Rect::default(),
        }
    }
}

/// A closed target whose presented frames the compositor still reads.
#[derive(Clone, Debug, Default)]
struct Closing {
    buffers: BTreeMap<u32, Buffer>,
    presented: BTreeMap<u64, Shown>,
}

impl Closing {
    fn presents(&self, buffer_id: u32) -> bool {
        self.presented.values().any(|shown| shown.buffer_id == buffer_id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gen {
    Current,
    Stale,
    Future,
    Skew,
}

fn classify(frame: Generation, committed: Generation) -> Gen {
    use std::cmp::Ordering::*;
    match (frame.0.cmp(&committed.0), frame.1.cmp(&committed.1)) {
        (Equal, Equal) => Gen::Current,
        (Less, Less) => Gen::Stale,
        (Greater, Greater) => Gen::Future,
        _ => Gen::Skew,
    }
}

/// Why a custom CURSOR cannot be shown on this target, if it cannot: its buffer is not a
/// registered cursor buffer, the image is larger than the buffer, or the hotspot lies
/// outside the image.
fn custom_cursor_fault(state: &Target, cursor: &wire::Cursor) -> Option<&'static str> {
    let Some(buffer) = state.buffers.get(&cursor.buffer_id) else {
        return Some("unknown_buffer");
    };
    if buffer.role != Role::Cursor {
        return Some("role_mismatch");
    }
    if cursor.width as u32 > buffer.width || cursor.height as u32 > buffer.height {
        return Some("cursor_exceeds_buffer");
    }
    if cursor.hotspot_x >= cursor.width || cursor.hotspot_y >= cursor.height {
        return Some("bad_hotspot");
    }
    None
}

/// The target a host message names, if it names one.
fn message_target(msg: &Msg) -> Option<u64> {
    match msg {
        Msg::BufferAdd(add) => Some(add.target),
        Msg::BufferRemove(remove) => Some(remove.target),
        Msg::Frame(frame) => Some(frame.target),
        Msg::SurfaceHide(hide) => Some(hide.target),
        Msg::Cursor(cursor) => Some(cursor.target),
        Msg::TextInput(text) => Some(text.target),
        Msg::InputAck(ack) => Some(ack.target),
        _ => None,
    }
}

fn clamp_rect(rect: Rect, to: Rect) -> Rect {
    let x0 = (rect.x as i64).clamp(to.x as i64, (to.x + to.width) as i64);
    let y0 = (rect.y as i64).clamp(to.y as i64, (to.y + to.height) as i64);
    let x1 = (rect.x as i64 + rect.width as i64).clamp(x0, (to.x + to.width) as i64);
    let y1 = (rect.y as i64 + rect.height as i64).clamp(y0, (to.y + to.height) as i64);
    Rect { x: x0 as i32, y: y0 as i32, width: (x1 - x0) as i32, height: (y1 - y0) as i32 }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    // Keep the comparison from being short-circuited.
    std::hint::black_box(diff) == 0
}

pub struct Receiver {
    limits: Limits,
    reservation: Reservation,
    token: [u8; TOKEN_LEN],
    host_pid: u32,
    /// The one identity this host serves (F10); fixed at spawn or by the first bind.
    identity: Option<u32>,
    shell_capabilities: u64,
    agreed: u64,
    version_minor: u16,
    phase: Phase,
    spawned_ns: u64,
    last_seq: u64,
    last_frame_id: u64,
    last_heartbeat: u64,
    last_heartbeat_ns: u64,
    messages: Option<Bucket>,
    registrations: Option<Bucket>,
    /// CURSOR and TEXT_INPUT: held for their commit, or deferred to the next tick.
    latest: Paced<Latest, LatestMsg>,
    /// The target the failing message or deadline named, if any (contract §15:
    /// attribution, so the restart leaves that tab on its panel).
    failed_target: Option<u64>,
    targets: BTreeMap<u64, Target>,
    closing: BTreeMap<u64, Closing>,
    bound: BTreeSet<u64>,
    keys: HashMap<HandleKey, (u64, u32)>,
    registered_bytes: u64,
    registered_descriptors: usize,
    app_active: bool,
    /// Remote-layer mode (contract §17a.1): the host publishes a layer tree; this channel
    /// carries size, input and text-input state only.
    remote_layer: bool,
    pub ignored: u64,
}

impl Receiver {
    /// A receiver with a private ledger holding exactly one channel's budget (tests, and a
    /// shell with a single host). A real shell opens every channel from one shared
    /// [`Ledger`] with [`Receiver::open`].
    pub fn new(limits: Limits, token: [u8; TOKEN_LEN], host_pid: u32, shell_capabilities: u64) -> Self {
        let ledger = Ledger::new(limits.max_channel_bytes, limits.channel_descriptors());
        let reservation = ledger.open_channel(&limits).expect("a private ledger fits one channel");
        Self::with_reservation(limits, reservation, token, host_pid, shell_capabilities)
    }

    pub fn open(
        ledger: &Arc<Ledger>,
        limits: Limits,
        token: [u8; TOKEN_LEN],
        host_pid: u32,
        shell_capabilities: u64,
    ) -> Result<Self, Failure> {
        let reservation = ledger.open_channel(&limits)?;
        Ok(Self::with_reservation(limits, reservation, token, host_pid, shell_capabilities))
    }

    fn with_reservation(
        limits: Limits,
        reservation: Reservation,
        token: [u8; TOKEN_LEN],
        host_pid: u32,
        shell_capabilities: u64,
    ) -> Self {
        Receiver {
            limits,
            reservation,
            token,
            host_pid,
            identity: None,
            shell_capabilities: shell_capabilities & CAPS_MASK,
            agreed: 0,
            version_minor: 0,
            phase: Phase::AwaitConnect,
            spawned_ns: 0,
            last_seq: 0,
            last_frame_id: 0,
            last_heartbeat: 0,
            last_heartbeat_ns: 0,
            messages: None,
            registrations: None,
            latest: Paced::new(limits.latest_state_per_second, limits.latest_state_burst),
            failed_target: None,
            targets: BTreeMap::new(),
            closing: BTreeMap::new(),
            bound: BTreeSet::new(),
            keys: HashMap::new(),
            registered_bytes: 0,
            registered_descriptors: 0,
            app_active: true,
            remote_layer: false,
            ignored: 0,
        }
    }

    /// The slot this host serves is in remote-layer mode (contract §17a.1): its CONNECT must
    /// carry [`CAP_REMOTE_LAYER`] (and a frame-mode host's must not: `wrong_presentation`),
    /// it may send no buffer, frame or hide (`frame_in_remote_layer`), it gets no
    /// BEGIN_FRAME, and input opens only through [`Receiver::remote_shown`].
    pub fn remote_layer(mut self, remote: bool) -> Self {
        self.remote_layer = remote;
        self
    }

    pub fn is_remote_layer(&self) -> bool {
        self.remote_layer
    }

    /// The identity the shell spawned this host for (one host serves one identity).
    pub fn for_identity(mut self, identity: u32) -> Self {
        self.identity = Some(identity);
        self
    }

    /// When the shell spawned the host; CONNECT must arrive within
    /// `connect_timeout_ns` of it. Without this call the deadline counts from clock zero,
    /// which fails closed.
    pub fn spawned_at(mut self, now_ns: u64) -> Self {
        self.spawned_ns = now_ns;
        self
    }

    pub fn connected(&self) -> bool {
        self.phase == Phase::Connected
    }

    pub fn failure(&self) -> Option<Failure> {
        match self.phase {
            Phase::Failed(reason) => Some(Failure(reason)),
            _ => None,
        }
    }

    /// After a failure: the target the failing message or deadline named (a frame, buffer,
    /// cursor, text input, hide or ack for that target, or its fence deadline). `None` for
    /// a failure no target caused (a crash, a hang, a channel-wide message). The restart
    /// leaves this tab on its panel until the user reloads it (contract §15).
    pub fn failed_target(&self) -> Option<u64> {
        self.failed_target.filter(|_| !self.live())
    }

    /// CURSOR and TEXT_INPUT values kept: deferred to the next tick or held for a commit.
    /// At most two per target.
    pub fn latest_state_kept(&self) -> usize {
        self.latest.kept()
    }

    /// Capabilities agreed at CONNECT (0 before).
    pub fn agreed_capabilities(&self) -> u64 {
        self.agreed
    }

    pub fn registered_bytes(&self) -> u64 {
        self.registered_bytes
    }

    pub fn registered_descriptors(&self) -> usize {
        self.registered_descriptors
    }

    pub fn buffer_count(&self) -> usize {
        self.targets.values().map(|target| target.buffers.len()).sum::<usize>()
            + self.closing.values().map(|closing| closing.buffers.len()).sum::<usize>()
    }

    /// Frames waiting for their fences (each holds up to
    /// [`FENCE_DESCRIPTORS_PER_WAITING_FRAME`] descriptors in the transport).
    pub fn waiting_frames(&self) -> usize {
        self.targets
            .values()
            .map(|target| target.content.fenced.is_some() as usize + target.popup.fenced.is_some() as usize)
            .sum()
    }

    /// Ledger channel id (diagnostics).
    pub fn channel(&self) -> u64 {
        self.reservation.channel()
    }

    /// The transport saw the channel break (dead name, EOF, pidfd, a transport-level
    /// protocol error): the receiver fails like on a protocol error. Returns the first
    /// failure.
    pub fn transport_failed(&mut self, reason: &'static str) -> Failure {
        self.fail(reason)
    }

    fn live(&self) -> bool {
        !matches!(self.phase, Phase::Failed(_))
    }

    fn check_live(&self) -> Result<(), Failure> {
        match self.phase {
            Phase::Failed(reason) => Err(Failure(reason)),
            _ => Ok(()),
        }
    }

    fn fail(&mut self, reason: &'static str) -> Failure {
        if let Phase::Failed(first) = self.phase {
            return Failure(first);
        }
        self.phase = Phase::Failed(reason);
        Failure(reason)
    }

    fn agreed(&self, capability: u64) -> bool {
        self.agreed & capability != 0
    }

    // -----------------------------------------------------------------------------------
    // Shell-side bookkeeping (control channel events and the shell's own sends)

    /// A target the shell created on the control channel, at the navigation the engine's
    /// parent process reported. Ids are assigned by the shell, unique across every
    /// channel of the process and never reused. The target starts covered, like after a
    /// commit; so does every target of a restarted channel.
    ///
    /// A shell that must bind before the engine reports the first commit (the host may
    /// register buffers as soon as it learns of the target) binds with [`NO_DOCUMENT`]:
    /// frames of later documents are held for their commit, frames of generation zero are
    /// released unseen, and no `first_paint` counts until a commit.
    pub fn bind_target(
        &mut self,
        target: u64,
        identity: u32,
        generation: Generation,
        origin: OriginId,
    ) -> Result<(), Failure> {
        self.check_live()?;
        if target == 0 || ((generation.0 == 0 || generation.1 == 0) && generation != NO_DOCUMENT) {
            return Err(Failure("shell_bad_target"));
        }
        if self.identity.is_some_and(|bound| bound != identity) {
            return Err(Failure("shell_identity_mismatch"));
        }
        if self.targets.len() >= self.limits.max_targets {
            return Err(Failure("shell_too_many_targets"));
        }
        self.reservation.claim_target(target)?;
        self.identity = Some(identity);
        self.bound.insert(target);
        self.targets.insert(target, Target::new(generation, origin));
        Ok(())
    }

    /// The control channel reported a committed navigation: new generation, new origin.
    /// Emits one UI transaction: the address bar changes, every frame of an older
    /// generation leaves the screen and the content is covered (also when the origin is
    /// unchanged: the old pixels are not the new document's), the cursor resets, secure
    /// input ends, and held frames of the new generation are presented under the cover.
    /// Without a held content frame the host is asked to repaint. Only
    /// [`Receiver::first_paint`] of this generation lifts the cover.
    pub fn commit(
        &mut self,
        target: u64,
        generation: Generation,
        origin: OriginId,
        out: &mut Vec<Action>,
    ) -> Result<(), Failure> {
        self.check_live()?;
        let identity = self.identity.unwrap_or(0);
        let Some(state) = self.targets.get_mut(&target) else {
            return Err(Failure("shell_unknown_target"));
        };
        if generation.0 <= state.committed.0 || generation.1 <= state.committed.1 {
            return Err(Failure("shell_generation_not_increasing"));
        }
        state.committed = generation;
        state.origin = origin;
        state.displayed = None;
        state.covered = true;
        state.painted = false;
        out.push(Action::Navigate { target, generation, origin });
        // Nothing of an older document survives a commit, whatever its origin (§7.2, §16).
        for role in [Role::Popup, Role::Content] {
            let slot = state.slot(role);
            if let Some(latest) = slot.latest.take() {
                slot.reset_damage();
                out.push(Action::Remove { target, role, frame_id: latest.frame_id });
            }
        }
        if state.cursor.take().is_some() {
            out.push(Action::ResetCursor { target });
        }
        state.text = None;
        if state.secure {
            state.secure = false;
            out.push(Action::SecureInput { target, enabled: false });
        }
        // CURSOR and TEXT_INPUT the host sent for this document before its commit arrived
        // (the two channels are not ordered against each other, contract §4): applied in
        // this transaction, after the resets. A password field focused while the page
        // loaded turns secure keyboard entry on here, not at the next caret move.
        let app_active = self.app_active;
        for (_, msg) in self.latest.commit(target, generation.0) {
            Self::apply_latest(state, target, msg, app_active, out);
        }
        // Waiting frames: stale ones go back to the host, current ones show.
        for role in [Role::Content, Role::Popup] {
            let slot = state.slot(role);
            let fenced = slot.fenced.take_if(|rec| classify(rec.generation, generation) == Gen::Stale);
            let held = slot.held.take_if(|rec| classify(rec.generation, generation) != Gen::Future);
            for rec in fenced.into_iter().chain(held.clone().filter(|rec| rec.generation != generation)) {
                Self::release_now(state, target, &rec, out);
            }
            if let Some(rec) = held.filter(|rec| rec.generation == generation) {
                Self::route_current(state, target, identity, rec, out);
            }
        }
        if !self.remote_layer
            && state.content.latest.as_ref().is_none_or(|latest| latest.generation != generation)
            && state.content.fenced.is_none()
        {
            state.repaint = true;
            out.push(Action::RequestRepaint { target });
        }
        Ok(())
    }

    /// The control channel reported `first_paint`: the document of `generation` has
    /// painted. For the committed generation this lifts the cover, in this transaction if
    /// a content frame of it is presented already, else with the first one. A report for
    /// an older generation (a document already replaced) changes nothing. Neither a frame,
    /// a repaint, a hide nor a recovery lifts the cover: only this call (contract §16).
    /// After a failure the cover stays under the crash panel (`Err` with the first reason).
    pub fn first_paint(&mut self, target: u64, generation: Generation, out: &mut Vec<Action>) -> Result<(), Failure> {
        self.check_live()?;
        let identity = self.identity.unwrap_or(0);
        let Some(state) = self.targets.get_mut(&target) else {
            return Err(Failure("shell_unknown_target"));
        };
        match classify(generation, state.committed) {
            Gen::Current if state.committed != NO_DOCUMENT => {}
            Gen::Stale => return Ok(()),
            _ => return Err(Failure("shell_first_paint_not_committed")),
        }
        state.painted = true;
        if state.content.latest.as_ref().is_some_and(|latest| latest.generation == generation) {
            Self::uncover(state, target, identity, out);
        }
        Ok(())
    }

    /// Whether the content of `target` is covered now (`None`: no such target). The cover
    /// state outlives every recovery: a GPU-process restart in the host (new buffers,
    /// repainted frames of the same generation) does not change it, a compositor restart
    /// re-applies it from here, a failed channel keeps it under the crash panel, and the
    /// targets of a new channel start covered (contract §16).
    pub fn covered(&self, target: u64) -> Option<bool> {
        self.targets.get(&target).map(|state| state.covered)
    }

    /// Remote-layer mode (contract §17a.1 item 3): the compositor committed a transaction
    /// that shows `target`'s published tree **uncovered** while the committed document is
    /// `generation`. No frame passes through the shell in this mode, so this stands in for
    /// [`Receiver::displayed`]: input to the committed document opens from here, and only
    /// after its `first_paint` (the shell's cover never lifts before it). Any other
    /// generation, or a document that has not painted, changes nothing (`Ok(false)`). A
    /// commit closes input again until the next call.
    pub fn remote_shown(&mut self, target: u64, generation: Generation) -> Result<bool, Failure> {
        self.check_live()?;
        if !self.remote_layer {
            return Err(Failure("shell_not_remote_layer"));
        }
        let Some(state) = self.targets.get_mut(&target) else {
            return Err(Failure("shell_unknown_target"));
        };
        if state.committed == NO_DOCUMENT || generation != state.committed || !state.painted {
            return Ok(false);
        }
        state.covered = false;
        state.displayed = Some(state.committed);
        Ok(true)
    }

    /// The control channel reported a same-document navigation (a fragment, `pushState`)
    /// of `target`. `Ok(true)`: the address bar may show the new address. `Ok(false)`:
    /// refused, the address bar keeps the committed address, because the address leaves
    /// the committed document's origin or names another document than the committed one
    /// (contract §16). The cover and the frames are unchanged either way.
    pub fn same_document(&mut self, target: u64, generation: Generation, origin: OriginId) -> Result<bool, Failure> {
        self.check_live()?;
        let Some(state) = self.targets.get(&target) else {
            return Err(Failure("shell_unknown_target"));
        };
        Ok(generation == state.committed && state.committed != NO_DOCUMENT && origin == state.origin)
    }

    /// The shell sent TARGET_CONFIG (size, scale, colour, visibility, focus).
    pub fn note_config(&mut self, config: &TargetConfig) -> Result<Vec<Action>, Failure> {
        self.check_live()?;
        let limits = self.limits;
        let app_active = self.app_active;
        let Some(state) = self.targets.get_mut(&config.target) else {
            return Err(Failure("shell_unknown_target"));
        };
        let expected = state.config().map_or(1, |previous| previous.config_seq + 1);
        if config.config_seq != expected {
            return Err(Failure("shell_config_seq"));
        }
        state.configs.push_back(config.clone());
        while state.configs.len() > limits.remembered_configs {
            state.configs.pop_front();
        }
        for (index, role) in [Role::Content, Role::Popup].into_iter().enumerate() {
            let (rate, burst) = limits.frame_budget(config.frame_rate as u32, role);
            state.frame_buckets[index] = Some(match state.frame_buckets[index] {
                Some(bucket) => Bucket { per_second: rate as u64, ..bucket },
                None => Bucket::new(rate, burst, 0),
            });
        }
        // A text-input state deferred over budget applies now, so focus never waits a
        // refresh for secure entry (fail closed).
        let mut out = Vec::new();
        if let Some(msg) = self.latest.take(config.target, Latest::TextInput) {
            Self::apply_latest(state, config.target, msg, app_active, &mut out);
        }
        // Secure input follows focus both ways: off on blur, on again when a focused
        // password field regains focus (fail closed, contract §11).
        let wanted = state.wants_secure(app_active);
        if wanted != state.secure {
            state.secure = wanted;
            out.push(Action::SecureInput { target: config.target, enabled: wanted });
        }
        Ok(out)
    }

    /// The shell's display link wants to tick `target`. Returns the BEGIN_FRAME to send,
    /// or `None` if this target gets no tick now (hidden or occluded, or the host paces
    /// itself, and no repaint is pending).
    pub fn begin_frame(
        &mut self,
        target: u64,
        frame_time_ns: u64,
        interval_ns: u32,
    ) -> Result<Option<BeginFrame>, Failure> {
        self.check_live()?;
        // Remote-layer mode: the host paces itself; the shell sends no BEGIN_FRAME (§17a.1).
        if self.remote_layer {
            return Ok(None);
        }
        let external = self.agreed(CAP_EXTERNAL_BEGIN_FRAME);
        let Some(state) = self.targets.get_mut(&target) else {
            return Err(Failure("shell_unknown_target"));
        };
        let first_frame_pending = state.content.latest.is_none();
        let wanted = state.repaint || (external && (state.visible() || first_frame_pending));
        if !wanted || state.config().is_none() {
            return Ok(None);
        }
        state.ticks_sent += 1;
        let flags = if std::mem::take(&mut state.repaint) { BEGIN_FRAME_REPAINT } else { 0 };
        Ok(Some(BeginFrame { target, sequence: state.ticks_sent, frame_time_ns, interval_ns, flags }))
    }

    /// The shell wants to send input to `target`. Returns the document generation to stamp
    /// on it, or `None`: drop the input, because the screen does not yet show the committed
    /// document (between a commit and the first displayed frame of it, or while the
    /// content is covered).
    pub fn note_input(&mut self, target: u64, input_seq: u64, now_ns: u64) -> Result<Option<u64>, Failure> {
        self.check_live()?;
        let limits = self.limits;
        let Some(state) = self.targets.get_mut(&target) else {
            return Err(Failure("shell_unknown_target"));
        };
        if input_seq <= state.input_sent {
            return Err(Failure("shell_input_seq"));
        }
        if state.covered || state.displayed != Some(state.committed) {
            return Ok(None);
        }
        state.input_sent = input_seq;
        state.inputs.push_back(SentInput { input_seq, sent_ns: now_ns, document_generation: state.committed.0 });
        while state.inputs.len() > limits.remembered_inputs {
            state.inputs.pop_front();
        }
        Ok(Some(state.committed.0))
    }

    /// Input that ends what a document already got (a key or button release, the end of a
    /// composition), sent when the route it began on changed (contract §17a.1 item 3). Unlike
    /// [`Receiver::note_input`] it does not need the target shown: only the document the
    /// beginning went to (`generation`) must still be the target's committed one. `false`:
    /// that document is gone, nothing is sent.
    pub fn note_ending_input(
        &mut self,
        target: u64,
        input_seq: u64,
        now_ns: u64,
        generation: u64,
    ) -> Result<bool, Failure> {
        self.check_live()?;
        let limits = self.limits;
        let Some(state) = self.targets.get_mut(&target) else {
            return Ok(false);
        };
        if input_seq <= state.input_sent {
            return Err(Failure("shell_input_seq"));
        }
        if state.committed.0 != generation {
            return Ok(false);
        }
        state.input_sent = input_seq;
        state.inputs.push_back(SentInput { input_seq, sent_ns: now_ns, document_generation: generation });
        while state.inputs.len() > limits.remembered_inputs {
            state.inputs.pop_front();
        }
        Ok(true)
    }

    /// The app lost (or regained) key focus: secure input follows it. A failed channel's
    /// targets never get it back (contract §11: off when the channel fails).
    pub fn set_app_active(&mut self, active: bool, out: &mut Vec<Action>) {
        self.app_active = active;
        let live = self.live();
        for (id, state) in self.targets.iter_mut() {
            let wanted = live && state.wants_secure(active);
            if wanted != state.secure {
                state.secure = wanted;
                out.push(Action::SecureInput { target: *id, enabled: wanted });
            }
        }
    }

    /// The tab was closed. Frames on screen are removed, waiting frames released; each
    /// buffer is dropped once the compositor retired every frame that reads it.
    pub fn close_target(&mut self, target: u64, out: &mut Vec<Action>) {
        let Some(mut state) = self.targets.remove(&target) else {
            return;
        };
        self.reservation.release_target(target);
        self.latest.close(target);
        let live = self.live();
        for role in [Role::Content, Role::Popup] {
            let slot = state.slot(role);
            if let Some(latest) = slot.latest.take() {
                out.push(Action::Remove { target, role, frame_id: latest.frame_id });
            }
            for rec in [slot.held.take(), slot.fenced.take()].into_iter().flatten() {
                if let Some(buffer) = state.buffers.get_mut(&rec.buffer_id) {
                    buffer.in_flight = None;
                }
                if live {
                    out.push(Action::Release { target, frame_id: rec.frame_id, buffer_id: rec.buffer_id });
                }
            }
        }
        if state.cursor.is_some() {
            out.push(Action::ResetCursor { target });
        }
        if state.secure {
            out.push(Action::SecureInput { target, enabled: false });
        }
        let mut closing = Closing { buffers: BTreeMap::new(), presented: state.presented };
        for (buffer_id, buffer) in state.buffers {
            if closing.presents(buffer_id) {
                closing.buffers.insert(buffer_id, buffer);
            } else {
                self.unregister(&buffer);
                out.push(Action::DropBuffer { target, buffer_id });
            }
        }
        if !closing.presented.is_empty() {
            self.closing.insert(target, closing);
        }
    }

    /// The compositor put `frame_id` on screen. It may report a frame after newer ones
    /// were presented (a compositor one or more refreshes behind): the generation is the
    /// reported frame's own, and the damage of the next Present is the union of the
    /// frames presented after it.
    pub fn displayed(&mut self, target: u64, role: Role, frame_id: u64, _out: &mut Vec<Action>) {
        let Some(state) = self.targets.get_mut(&target) else {
            return;
        };
        // Only a frame presented and not yet retired can reach the screen.
        let Some(shown) = state.presented.get(&frame_id).copied() else {
            return;
        };
        if shown.role != role {
            return;
        }
        let committed = state.committed;
        let slot = state.slot(role);
        if let Some(at) = slot.unseen.iter().position(|(id, _)| *id == frame_id) {
            slot.unseen.drain(..=at);
            slot.damage = slot.unseen.iter().fold(Damage::Rects(Vec::new()), |sum, (_, damage)| sum.union(damage));
        }
        // Otherwise a report older than one already handled (or past MAX_UNSEEN): the
        // accumulated damage stays, a superset of the truth.
        if role == Role::Content && shown.generation == committed {
            // The committed document is on screen: input may reach it (§7.2, §11).
            state.displayed = Some(committed);
        }
    }

    /// The compositor finished its last read of `frame_id` (replaced or removed, GPU work
    /// done, `IOSurfaceIsInUse` false / Wayland buffer release). Only now does the host
    /// get the buffer back. After a failure nothing goes to the host; buffers of closed
    /// tabs are dropped here.
    pub fn retired(&mut self, target: u64, frame_id: u64, out: &mut Vec<Action>) {
        let live = self.live();
        if let Some(state) = self.targets.get_mut(&target) {
            let Some(Shown { buffer_id, .. }) = state.presented.remove(&frame_id) else {
                return;
            };
            for role in [Role::Content, Role::Popup] {
                let slot = state.slot(role);
                if slot.latest.as_ref().is_some_and(|latest| latest.frame_id == frame_id) {
                    slot.latest = None;
                    slot.reset_damage();
                }
            }
            if let Some(buffer) = state.buffers.get_mut(&buffer_id) {
                if buffer.in_flight == Some(frame_id) {
                    buffer.in_flight = None;
                }
            }
            if live {
                out.push(Action::Release { target, frame_id, buffer_id });
            } else if state.buffers.contains_key(&buffer_id) && !state.presents(buffer_id) {
                // After a failure only on-screen buffers were kept.
                let buffer = state.buffers.remove(&buffer_id).unwrap();
                self.unregister(&buffer);
                out.push(Action::DropBuffer { target, buffer_id });
            }
            return;
        }
        let Some(closing) = self.closing.get_mut(&target) else {
            return;
        };
        let Some(Shown { buffer_id, .. }) = closing.presented.remove(&frame_id) else {
            return;
        };
        if live {
            // Every accepted frame is released exactly once, closed tab or not (the host
            // ignores releases for targets it already dropped).
            out.push(Action::Release { target, frame_id, buffer_id });
        }
        if !closing.presents(buffer_id) {
            if let Some(buffer) = closing.buffers.remove(&buffer_id) {
                out.push(Action::DropBuffer { target, buffer_id });
                let empty = closing.presented.is_empty();
                self.unregister(&buffer);
                if empty {
                    self.closing.remove(&target);
                }
            }
        }
    }

    /// Every fence of `frame_id` signalled (polled by the transport, never waited on). A
    /// frame that a newer ready frame of its role overtook meanwhile (presented, or held
    /// for its commit or its content) is released, never shown: frames appear in the order
    /// the host sent them (`frame_id` increases on a channel).
    pub fn fence_signalled(&mut self, target: u64, frame_id: u64, out: &mut Vec<Action>) {
        if !self.live() {
            return;
        }
        let identity = self.identity.unwrap_or(0);
        let Some(state) = self.targets.get_mut(&target) else {
            return;
        };
        for role in [Role::Content, Role::Popup] {
            let slot = state.slot(role);
            if slot.fenced.as_ref().is_some_and(|rec| rec.frame_id == frame_id) {
                let rec = slot.fenced.take().unwrap();
                let overtaken = [&slot.latest, &slot.held]
                    .into_iter()
                    .any(|newer| newer.as_ref().is_some_and(|newer| newer.frame_id > rec.frame_id));
                if overtaken {
                    Self::release_now(state, target, &rec, out);
                } else {
                    Self::route_ready(state, target, identity, rec, out);
                }
                return;
            }
        }
    }

    /// Timers: connect deadline, silent host, fence deadline, hold expiry.
    pub fn tick(&mut self, now_ns: u64, out: &mut Vec<Action>) -> Result<(), Failure> {
        self.check_live()?;
        match self.phase {
            Phase::AwaitConnect if now_ns.saturating_sub(self.spawned_ns) > self.limits.connect_timeout_ns => {
                return Err(self.fail("connect_timeout"));
            }
            Phase::Connected if now_ns.saturating_sub(self.last_heartbeat_ns) > self.limits.heartbeat_timeout_ns => {
                return Err(self.fail("host_unresponsive"));
            }
            _ => {}
        }
        let (hold, fence) = (self.limits.hold_timeout_ns, self.limits.fence_timeout_ns);
        // The deadline runs from the first frame of an unbroken run of waiting frames, so
        // a host cannot postpone it by sending newer frames (contract §7.5).
        let late: Vec<u64> = self
            .targets
            .iter()
            .filter(|(_, state)| {
                [&state.content, &state.popup]
                    .iter()
                    .any(|slot| slot.fenced.is_some() && now_ns.saturating_sub(slot.fenced_since) > fence)
            })
            .map(|(id, _)| *id)
            .collect();
        if !late.is_empty() {
            // Tabs of one host share its GPU: a late frame may wait behind another tab's
            // job. Only a single late tab is named (contract §15.3).
            self.failed_target = (late.len() == 1).then(|| late[0]);
            return Err(self.fail("fence_timeout"));
        }
        for (id, state) in self.targets.iter_mut() {
            for role in [Role::Content, Role::Popup] {
                let slot = state.slot(role);
                if let Some(rec) = slot.held.take_if(|rec| now_ns.saturating_sub(rec.since_ns) > hold) {
                    Self::release_now(state, *id, &rec, out);
                }
            }
        }
        // Latest-state values deferred over budget: each kind and target once, the newest.
        let app_active = self.app_active;
        for (target, _, msg) in self.latest.flush() {
            if let Some(state) = self.targets.get_mut(&target) {
                Self::apply_latest(state, target, msg, app_active, out);
            }
        }
        Ok(())
    }

    /// After the channel failed: keep only what is on screen (the crash panel shows it
    /// frozen) and drop every other buffer now. Emits local actions only.
    pub fn teardown(&mut self, out: &mut Vec<Action>) {
        self.latest = Paced::new(self.limits.latest_state_per_second, self.limits.latest_state_burst);
        let mut dropped = Vec::new();
        for (id, state) in self.targets.iter_mut() {
            for slot in [&mut state.content, &mut state.popup] {
                slot.held = None;
                slot.fenced = None;
            }
            let keep: BTreeSet<u32> = state.presented.values().map(|shown| shown.buffer_id).collect();
            let drop_ids: Vec<u32> = state.buffers.keys().copied().filter(|b| !keep.contains(b)).collect();
            for buffer_id in drop_ids {
                dropped.push(state.buffers.remove(&buffer_id).unwrap());
                out.push(Action::DropBuffer { target: *id, buffer_id });
            }
            if state.secure {
                state.secure = false;
                out.push(Action::SecureInput { target: *id, enabled: false });
            }
        }
        for buffer in &dropped {
            self.unregister(buffer);
        }
    }

    fn unregister(&mut self, buffer: &Buffer) {
        for key in &buffer.keys {
            self.keys.remove(key);
        }
        self.registered_bytes -= buffer.bytes;
        self.registered_descriptors -= buffer.descriptors as usize;
    }

    // -----------------------------------------------------------------------------------
    // Host messages

    pub fn on_message(
        &mut self,
        envelope: &Envelope,
        sender_pid: u32,
        handle: Option<HandleFacts>,
        now_ns: u64,
        out: &mut Vec<Action>,
    ) -> Result<Disposition, Failure> {
        self.check_live()?;
        if sender_pid != self.host_pid {
            self.ignored += 1;
            return Ok(Disposition::Ignored("wrong_sender"));
        }
        if envelope.msg.kind().direction() != wire::Direction::HostToShell {
            return Err(self.fail("wrong_direction"));
        }
        if Some(envelope.seq) != self.last_seq.checked_add(1) {
            return Err(self.fail("bad_seq"));
        }
        let wants_handle = matches!(envelope.msg, Msg::BufferAdd(_));
        if wants_handle != handle.is_some() {
            return Err(self.fail("handle_mismatch"));
        }
        // Message budgets: FRAME for a live target is bounded by ticks (or the self-paced
        // frame budget), INPUT_ACK by inputs sent; for a closed target nothing bounds them,
        // so they draw from the message bucket like the rest (F5, V3). CURSOR and
        // TEXT_INPUT are page-driven: their rate is never fatal, they are coalesced
        // (contract §7.4, `latest`). Over any other budget is fatal.
        if self.phase == Phase::Connected {
            let budget_ok = match &envelope.msg {
                Msg::Frame(wire::Frame { target, .. }) | Msg::InputAck(wire::InputAck { target, .. })
                    if self.targets.contains_key(target) =>
                {
                    true
                }
                Msg::Cursor(_) | Msg::TextInput(_) | Msg::SurfaceHide(_) => true,
                Msg::BufferAdd(_) | Msg::BufferRemove(_) => self.registrations.as_mut().is_none_or(|b| b.take(now_ns)),
                _ => self.messages.as_mut().is_none_or(|b| b.take(now_ns)),
            };
            if !budget_ok {
                self.failed_target = self.live_target(&envelope.msg);
                return Err(self.fail("flood"));
            }
        }
        // Local actions of a message that fails the channel are discarded (inert).
        let mut actions = Vec::new();
        let remote_frame = self.remote_layer
            && matches!(envelope.msg, Msg::BufferAdd(_) | Msg::BufferRemove(_) | Msg::Frame(_) | Msg::SurfaceHide(_));
        let result = match (&self.phase, &envelope.msg) {
            (Phase::Connected, _) if remote_frame => Err("frame_in_remote_layer"),
            (Phase::AwaitConnect, Msg::Connect(connect)) => self.on_connect(connect, now_ns, &mut actions),
            (Phase::AwaitConnect, _) => Err("not_connected"),
            (Phase::Connected, Msg::Connect(_)) => Err("duplicate_connect"),
            (Phase::Connected, Msg::Heartbeat(beat)) => {
                if beat.sequence <= self.last_heartbeat {
                    Err("heartbeat_order")
                } else {
                    self.last_heartbeat = beat.sequence;
                    self.last_heartbeat_ns = now_ns;
                    Ok(())
                }
            }
            (Phase::Connected, Msg::BufferAdd(add)) => self.on_buffer_add(add, handle.unwrap(), &mut actions),
            (Phase::Connected, Msg::BufferRemove(remove)) => {
                self.on_buffer_remove(remove.target, remove.buffer_id, &mut actions)
            }
            (Phase::Connected, Msg::Frame(frame)) => self.on_frame(frame, now_ns, &mut actions),
            (Phase::Connected, Msg::SurfaceHide(hide)) => self.on_hide(hide.target, &mut actions),
            (Phase::Connected, Msg::Cursor(cursor)) => self.on_cursor(cursor, now_ns, &mut actions),
            (Phase::Connected, Msg::TextInput(text)) => self.on_text_input(text, now_ns, &mut actions),
            (Phase::Connected, Msg::InputAck(ack)) => self.on_input_ack(ack, now_ns, &mut actions),
            (Phase::Connected, _) => Err("unexpected_kind"),
            (Phase::Failed(reason), _) => Err(*reason),
        };
        match result {
            Ok(()) => {
                self.last_seq = envelope.seq;
                out.append(&mut actions);
                Ok(Disposition::Accepted)
            }
            Err(reason) => {
                if self.live() {
                    self.failed_target = self.live_target(&envelope.msg);
                }
                Err(self.fail(reason))
            }
        }
    }

    /// The open target a host message names, if any. Attribution names only this channel's
    /// open tabs: an id it never had, or a closed one, names nobody.
    fn live_target(&self, msg: &Msg) -> Option<u64> {
        message_target(msg).filter(|target| self.targets.contains_key(target))
    }

    /// A page-driven message about `target` was impossible: end that tab only.
    fn end_target(&mut self, target: u64, reason: &'static str, out: &mut Vec<Action>) {
        out.push(Action::EndTarget { target, reason });
        self.close_target(target, out);
    }

    fn on_connect(&mut self, connect: &wire::Connect, now_ns: u64, out: &mut Vec<Action>) -> Result<(), &'static str> {
        if connect.host_pid != self.host_pid {
            return Err("connect_pid_mismatch");
        }
        if !constant_time_eq(&connect.token, &self.token) {
            return Err("bad_token");
        }
        if connect.version_major != VERSION_MAJOR {
            return Err("bad_version");
        }
        // The presentation is the slot's, not the host's to choose (§17a.1).
        if (connect.capabilities & CAP_REMOTE_LAYER != 0) != self.remote_layer {
            return Err("wrong_presentation");
        }
        // The token is single use.
        self.token = [0; TOKEN_LEN];
        self.phase = Phase::Connected;
        self.last_heartbeat_ns = now_ns;
        // The prototype shell has no GPU reader, so it never offers release fences.
        self.agreed = connect.capabilities & self.shell_capabilities & !CAP_RELEASE_FENCES;
        if self.remote_layer {
            self.agreed |= CAP_REMOTE_LAYER;
        }
        // The lower of both minor versions (VERSION_MINOR is 0 today).
        #[allow(clippy::unnecessary_min_or_max)]
        let version_minor = connect.version_minor.min(VERSION_MINOR);
        self.version_minor = version_minor;
        let limits = self.limits;
        self.messages = Some(Bucket::new(limits.messages_per_second, limits.message_burst, now_ns));
        self.registrations = Some(Bucket::new(limits.registrations_per_second, limits.registration_burst, now_ns));
        out.push(Action::SendConnected { capabilities: self.agreed, version_minor: self.version_minor });
        Ok(())
    }

    /// Looks a target up; `Ok(None)` means "closed: tolerate and clean up". A target this
    /// channel never bound is fatal.
    fn target_state(&mut self, target: u64) -> Result<Option<&mut Target>, &'static str> {
        if !self.bound.contains(&target) {
            return Err("unknown_target");
        }
        Ok(self.targets.get_mut(&target))
    }

    fn on_buffer_add(
        &mut self,
        add: &BufferAdd,
        facts: HandleFacts,
        out: &mut Vec<Action>,
    ) -> Result<(), &'static str> {
        let limits = self.limits;
        match add.role {
            Role::Popup if !self.agreed(CAP_POPUP_SURFACES) => return Err("capability_not_agreed"),
            Role::Cursor if !self.agreed(CAP_CUSTOM_CURSOR) => return Err("capability_not_agreed"),
            _ => {}
        }
        if facts.bytes < add.total_bytes {
            return Err("handle_too_small");
        }
        // Charge what the handle really pins, and refuse an object much larger than the
        // declared layout (a 16 KiB registration backed by 1 GiB).
        if facts.bytes > add.total_bytes.div_ceil(SIZE_SLACK) * SIZE_SLACK {
            return Err("handle_too_large");
        }
        if facts.keys().any(|key| self.keys.contains_key(&key)) {
            // The same surface/dmabuf/memfd registered twice: a sanity rule (a host can
            // always copy pixels between its own tabs, which share one identity).
            return Err("buffer_aliased");
        }
        let (bytes, descriptors) = (self.registered_bytes, self.registered_descriptors);
        let Some(state) = self.target_state(add.target)? else {
            // Raced a close: accept nothing, drop the handle.
            out.push(Action::DropBuffer { target: add.target, buffer_id: add.buffer_id });
            return Ok(());
        };
        if state.buffers.contains_key(&add.buffer_id) {
            return Err("duplicate_buffer");
        }
        let limit = match add.role {
            Role::Content => limits.content_buffers,
            Role::Popup => limits.popup_buffers,
            Role::Cursor => limits.cursor_buffers,
        };
        if state.buffers.values().filter(|buffer| buffer.role == add.role).count() >= limit {
            return Err("too_many_buffers");
        }
        if bytes + facts.bytes > limits.max_channel_bytes {
            return Err("channel_budget");
        }
        if descriptors + facts.descriptors as usize > limits.max_channel_descriptors {
            return Err("descriptor_budget");
        }
        let mut keys: Vec<HandleKey> = facts.keys().collect();
        keys.sort();
        keys.dedup();
        state.buffers.insert(
            add.buffer_id,
            Buffer {
                role: add.role,
                width: add.width,
                height: add.height,
                bytes: facts.bytes,
                descriptors: facts.descriptors,
                keys: keys.clone(),
                storage: add.storage,
                in_flight: None,
                _color: add.color,
                _alpha: add.alpha,
            },
        );
        for key in keys {
            self.keys.insert(key, (add.target, add.buffer_id));
        }
        self.registered_bytes += facts.bytes;
        self.registered_descriptors += facts.descriptors as usize;
        Ok(())
    }

    fn on_buffer_remove(&mut self, target: u64, buffer_id: u32, out: &mut Vec<Action>) -> Result<(), &'static str> {
        let Some(state) = self.target_state(target)? else {
            return Ok(());
        };
        let Some(buffer) = state.buffers.get(&buffer_id) else {
            return Err("unknown_buffer");
        };
        if buffer.in_flight.is_some() || state.presents(buffer_id) {
            return Err("remove_in_flight");
        }
        let buffer = state.buffers.remove(&buffer_id).unwrap();
        self.unregister(&buffer);
        out.push(Action::DropBuffer { target, buffer_id });
        Ok(())
    }

    fn on_frame(&mut self, frame: &Frame, now_ns: u64, out: &mut Vec<Action>) -> Result<(), &'static str> {
        if frame.frame_id <= self.last_frame_id {
            return Err("frame_id_order");
        }
        self.last_frame_id = frame.frame_id;
        if frame.role == Role::Popup && !self.agreed(CAP_POPUP_SURFACES) {
            return Err("capability_not_agreed");
        }
        if frame.flags & FRAME_ACQUIRE_FENCE != 0 && !self.agreed(CAP_ACQUIRE_FENCES) {
            return Err("capability_not_agreed");
        }
        let external = self.agreed(CAP_EXTERNAL_BEGIN_FRAME);
        let identity = self.identity.unwrap_or(0);
        let fence_timeout = self.limits.fence_timeout_ns;
        let target = frame.target;
        let Some(state) = self.target_state(target)? else {
            // Closed target: its buffers are gone; the frame is released at once.
            out.push(Action::Release { target, frame_id: frame.frame_id, buffer_id: frame.buffer_id });
            return Ok(());
        };
        if frame.identity != identity {
            return Err("identity_mismatch");
        }
        let Some(buffer) = state.buffers.get(&frame.buffer_id) else {
            return Err("unknown_buffer");
        };
        if buffer.role != frame.role {
            return Err("role_mismatch");
        }
        if buffer.in_flight.is_some() || state.presents(frame.buffer_id) {
            return Err("buffer_in_flight");
        }
        if frame.content_width > buffer.width || frame.content_height > buffer.height {
            return Err("content_exceeds_buffer");
        }
        let storage = buffer.storage;
        // The config this frame answers: one the shell sent and still remembers.
        let Some(latest_config) = state.config() else {
            return Err("frame_before_config");
        };
        if frame.config_seq == 0 || frame.config_seq > latest_config.config_seq {
            return Err("future_config");
        }
        let config = state.configs.iter().find(|c| c.config_seq == frame.config_seq).cloned();
        if let Some(config) = &config {
            if frame.role == Role::Content {
                if frame.logical_width != config.logical_width
                    || frame.logical_height != config.logical_height
                    || frame.scale_120 != config.scale_120
                {
                    return Err("config_mismatch");
                }
                let max_w = (config.logical_width as u64 * config.scale_120 as u64).div_ceil(120);
                let max_h = (config.logical_height as u64 * config.scale_120 as u64).div_ceil(120);
                if frame.content_width as u64 > max_w || frame.content_height as u64 > max_h {
                    return Err("content_exceeds_view");
                }
            } else if frame.scale_120 != config.scale_120 {
                return Err("config_mismatch");
            }
        }
        if frame.input_seq > state.input_sent {
            return Err("unknown_input");
        }
        // Pacing (F5): with external ticks a frame answers a tick the shell sent, at most
        // one frame per tick per role; self-paced hosts stay within the config's rate.
        if external {
            let answered = state.slot(frame.role).tick_answered;
            if frame.begin_frame_seq == 0 || frame.begin_frame_seq > state.ticks_sent {
                return Err("frame_without_tick");
            }
            if frame.begin_frame_seq <= answered {
                return Err("tick_answered_twice");
            }
            state.slot(frame.role).tick_answered = frame.begin_frame_seq;
        } else {
            if frame.begin_frame_seq != 0 && frame.begin_frame_seq > state.ticks_sent {
                return Err("frame_without_tick");
            }
            let index = usize::from(frame.role == Role::Popup);
            if !state.frame_buckets[index].as_mut().is_some_and(|bucket| bucket.take(now_ns)) {
                return Err("frame_rate");
            }
        }
        let generation = (frame.document_generation, frame.navigation_generation);
        if classify(generation, state.committed) == Gen::Skew {
            // One generation advanced without the other: generations move together.
            return Err("generation_skew");
        }
        let rec = FrameRec {
            frame_id: frame.frame_id,
            buffer_id: frame.buffer_id,
            role: frame.role,
            generation,
            config_seq: frame.config_seq,
            content: (frame.content_width, frame.content_height),
            logical: (frame.logical_width, frame.logical_height),
            scale_120: frame.scale_120,
            popup_position: (frame.popup_x, frame.popup_y),
            damage: if frame.damage.is_empty() { Damage::Full } else { Damage::Rects(frame.damage.clone()) },
            input_seq: frame.input_seq,
            since_ns: now_ns,
        };
        state.buffers.get_mut(&frame.buffer_id).unwrap().in_flight = Some(frame.frame_id);
        // Painted for a config the shell no longer remembers, or older than the one on
        // screen (a late frame from before a resize): never shown. Frames for a recent
        // config are shown, so a resize never freezes the tab.
        let older_than_screen = state
            .slot(frame.role)
            .latest
            .as_ref()
            .is_some_and(|latest| latest.generation == generation && latest.config_seq > frame.config_seq);
        if config.is_none() || older_than_screen {
            Self::release_now(state, target, &rec, out);
            return Ok(());
        }
        // A dma-buf may still be written by the GPU: the transport watches its fences
        // (the explicit one and the buffer's exported write fence) and the frame waits.
        if frame.flags & FRAME_ACQUIRE_FENCE != 0 || storage == Storage::DmaBuf {
            let slot = state.slot(frame.role);
            let superseded = slot.fenced.replace(rec.clone());
            if superseded.is_none() {
                slot.fenced_since = now_ns;
            }
            let deadline_ns = slot.fenced_since.saturating_add(fence_timeout);
            if let Some(old) = superseded {
                // The transport closes the superseded frame's fences when it sees this
                // RELEASE; the run, and its deadline, continue with the newer frame.
                Self::release_now(state, target, &old, out);
            }
            out.push(Action::AwaitFence { target, frame_id: rec.frame_id, buffer_id: rec.buffer_id, deadline_ns });
            return Ok(());
        }
        Self::route_ready(state, target, identity, rec, out);
        Ok(())
    }

    /// A frame whose pixels are ready: stale, held or presented.
    fn route_ready(state: &mut Target, target: u64, identity: u32, rec: FrameRec, out: &mut Vec<Action>) {
        match classify(rec.generation, state.committed) {
            Gen::Current if state.committed != NO_DOCUMENT => Self::route_current(state, target, identity, rec, out),
            Gen::Future => {
                // Painted for a navigation the control channel has not delivered yet: hold
                // it (one per role) until the commit, never under the old URL.
                if let Some(old) = state.slot(rec.role).held.replace(rec) {
                    Self::release_now(state, target, &old, out);
                }
            }
            Gen::Current | Gen::Stale | Gen::Skew => Self::release_now(state, target, &rec, out),
        }
    }

    /// A ready frame of the committed generation. Content is presented (under the cover
    /// until `first_paint`); a popup only over uncovered content of its own generation,
    /// else it waits (held) for that content.
    fn route_current(state: &mut Target, target: u64, identity: u32, rec: FrameRec, out: &mut Vec<Action>) {
        if rec.role == Role::Popup {
            let over_own_content =
                !state.covered && state.content.latest.as_ref().is_some_and(|c| c.generation == rec.generation);
            if !over_own_content {
                if let Some(old) = state.popup.held.replace(rec) {
                    Self::release_now(state, target, &old, out);
                }
                return;
            }
            Self::present(state, target, identity, rec, out);
            return;
        }
        Self::present(state, target, identity, rec, out);
        if state.covered && state.painted {
            Self::uncover(state, target, identity, out);
        } else if !state.covered {
            // A popup that waited for this document's content shows in the same transaction.
            let generation = state.committed;
            if let Some(popup) = state.popup.held.take_if(|p| p.generation == generation) {
                Self::present(state, target, identity, popup, out);
            }
        }
    }

    /// `first_paint` of the committed generation and a content frame of it are both in:
    /// the cover lifts, and a popup that waited for this content shows with it.
    fn uncover(state: &mut Target, target: u64, identity: u32, out: &mut Vec<Action>) {
        if !state.covered {
            return;
        }
        state.covered = false;
        let generation = state.committed;
        out.push(Action::Uncover { target, generation });
        if let Some(popup) = state.popup.held.take_if(|p| p.generation == generation) {
            Self::present(state, target, identity, popup, out);
        }
    }

    fn present(state: &mut Target, target: u64, identity: u32, rec: FrameRec, out: &mut Vec<Action>) {
        let clip = state.content_rect();
        let origin = state.origin;
        let slot = state.slot(rec.role);
        let continuous = slot.latest.as_ref().is_some_and(|previous| {
            previous.generation == rec.generation
                && previous.config_seq == rec.config_seq
                && previous.content == rec.content
        });
        if continuous {
            slot.damage = slot.damage.union(&rec.damage);
            slot.unseen.push_back((rec.frame_id, rec.damage.clone()));
        } else {
            slot.reset_damage();
            slot.unseen.push_back((rec.frame_id, Damage::Full));
        }
        while slot.unseen.len() > MAX_UNSEEN {
            slot.unseen.pop_front();
        }
        let damage = slot.damage.clone();
        slot.latest = Some(rec.clone());
        let shown = Shown { buffer_id: rec.buffer_id, role: rec.role, generation: rec.generation };
        state.presented.insert(rec.frame_id, shown);
        out.push(Action::Present {
            target,
            role: rec.role,
            frame_id: rec.frame_id,
            buffer_id: rec.buffer_id,
            identity,
            generation: rec.generation,
            origin,
            input_seq: rec.input_seq,
            config_seq: rec.config_seq,
            content_size: rec.content,
            logical_size: rec.logical,
            scale_120: rec.scale_120,
            popup_position: rec.popup_position,
            clip,
            damage,
        });
    }

    /// Releases a frame the compositor never saw.
    fn release_now(state: &mut Target, target: u64, rec: &FrameRec, out: &mut Vec<Action>) {
        if let Some(buffer) = state.buffers.get_mut(&rec.buffer_id) {
            if buffer.in_flight == Some(rec.frame_id) {
                buffer.in_flight = None;
            }
        }
        out.push(Action::Release { target, frame_id: rec.frame_id, buffer_id: rec.buffer_id });
    }

    fn on_hide(&mut self, target: u64, out: &mut Vec<Action>) -> Result<(), &'static str> {
        if !self.agreed(CAP_POPUP_SURFACES) {
            return Err("capability_not_agreed");
        }
        let Some(state) = self.target_state(target)? else {
            return Ok(());
        };
        if let Some(latest) = state.popup.latest.take() {
            state.popup.reset_damage();
            out.push(Action::Remove { target, role: Role::Popup, frame_id: latest.frame_id });
        }
        for rec in [state.popup.held.take(), state.popup.fenced.take()].into_iter().flatten() {
            Self::release_now(state, target, &rec, out);
        }
        Ok(())
    }

    fn on_cursor(&mut self, cursor: &wire::Cursor, now_ns: u64, out: &mut Vec<Action>) -> Result<(), &'static str> {
        if cursor.buffer_id != 0 && !self.agreed(CAP_CUSTOM_CURSOR) {
            return Err("capability_not_agreed");
        }
        let target = cursor.target;
        let Some(state) = self.target_state(target)? else {
            return Ok(());
        };
        // The page chooses the image and the hotspot, so an impossible custom cursor ends
        // this tab, not the host (contract §7.4, §10).
        let fault = (cursor.buffer_id != 0).then(|| custom_cursor_fault(state, cursor)).flatten();
        let committed = state.committed.0;
        if let Some(reason) = fault {
            self.end_target(target, reason, out);
            return Ok(());
        }
        // Page-driven (contract §7.4): an older document's cursor is dropped, a newer one's
        // is held for its commit, and over budget it waits for the next tick. Never fatal.
        let msg = LatestMsg::Cursor(cursor.clone());
        if let Offer::Deliver(msg) =
            self.latest.offer(target, Latest::Cursor, cursor.document_generation, committed, msg, now_ns)
        {
            let app_active = self.app_active;
            if let Some(state) = self.targets.get_mut(&target) {
                Self::apply_latest(state, target, msg, app_active, out);
            }
        }
        Ok(())
    }

    fn on_text_input(
        &mut self,
        text: &wire::TextInput,
        now_ns: u64,
        out: &mut Vec<Action>,
    ) -> Result<(), &'static str> {
        let app_active = self.app_active;
        let target = text.target;
        let Some(state) = self.target_state(target)? else {
            return Ok(());
        };
        if text.input_seq > state.input_sent {
            // About one tab's input stream: ends that tab, not the host.
            self.end_target(target, "unknown_input", out);
            return Ok(());
        }
        let committed = state.committed.0;
        // Fail closed: a TEXT_INPUT of the committed document that turns secure keyboard
        // entry on is applied at once, over budget too. It can do so only once per time
        // secure entry went off, so this cannot be used to flood.
        if text.document_generation == committed
            && text.mode == TextMode::Password
            && !state.secure
            && state.focused()
            && app_active
        {
            Self::apply_text(state, target, text, app_active, out);
            self.latest.supersede(target, Latest::TextInput);
            return Ok(());
        }
        // Page-driven (contract §7.4, §11): an older document's state is dropped, a newer
        // one's is held for its commit (never dropped as stale), and over budget it waits
        // for the next tick. Never fatal.
        let msg = LatestMsg::Text(text.clone());
        if let Offer::Deliver(msg) =
            self.latest.offer(target, Latest::TextInput, text.document_generation, committed, msg, now_ns)
        {
            if let Some(state) = self.targets.get_mut(&target) {
                Self::apply_latest(state, target, msg, app_active, out);
            }
        }
        Ok(())
    }

    /// Applies a CURSOR or TEXT_INPUT of the committed document (contract §10, §11).
    fn apply_latest(state: &mut Target, target: u64, msg: LatestMsg, app_active: bool, out: &mut Vec<Action>) {
        match msg {
            LatestMsg::Cursor(cursor) => Self::apply_cursor(state, target, &cursor, out),
            LatestMsg::Text(text) => Self::apply_text(state, target, &text, app_active, out),
        }
    }

    fn apply_cursor(state: &mut Target, target: u64, cursor: &wire::Cursor, out: &mut Vec<Action>) {
        // Checked when it arrived. A held or deferred custom cursor whose buffer was removed
        // (or replaced by a smaller one) since then is dropped.
        if cursor.buffer_id != 0 && custom_cursor_fault(state, cursor).is_some() {
            return;
        }
        let size = (cursor.width as u32, cursor.height as u32);
        let next = CursorState {
            kind: cursor.kind,
            buffer_id: cursor.buffer_id,
            hotspot: (cursor.hotspot_x, cursor.hotspot_y),
            scale_120: cursor.scale_120,
        };
        // Latest-state semantics: an unchanged keyword cursor costs no UI work.
        if state.cursor.as_ref() == Some(&next) && cursor.buffer_id == 0 {
            return;
        }
        state.cursor = Some(next);
        out.push(Action::SetCursor {
            target,
            kind: cursor.kind,
            buffer_id: cursor.buffer_id,
            hotspot: (cursor.hotspot_x, cursor.hotspot_y),
            size,
            scale_120: cursor.scale_120,
        });
    }

    fn apply_text(state: &mut Target, target: u64, text: &wire::TextInput, app_active: bool, out: &mut Vec<Action>) {
        let next = TextState {
            mode: text.mode,
            caret: clamp_rect(text.caret, state.content_rect()),
            composing: text.composing,
        };
        let secure = next.mode == TextMode::Password && state.focused() && app_active;
        if secure != state.secure {
            state.secure = secure;
            out.push(Action::SecureInput { target, enabled: secure });
        }
        if state.text.as_ref() == Some(&next) {
            return;
        }
        out.push(Action::TextInput { target, mode: next.mode, caret: next.caret, composing: next.composing });
        state.text = Some(next);
    }

    fn on_input_ack(&mut self, ack: &wire::InputAck, now_ns: u64, out: &mut Vec<Action>) -> Result<(), &'static str> {
        let window = self.limits.input_ack_window_ns;
        let target = ack.target;
        let Some(state) = self.target_state(target)? else {
            return Ok(());
        };
        if ack.input_seq > state.input_sent {
            return Err("unknown_input");
        }
        // Acks are in order, one per input: a later ack never revisits an earlier input.
        if ack.input_seq <= state.input_acked {
            return Err("bad_input_ack");
        }
        state.input_acked = ack.input_seq;
        let sent = state.inputs.iter().find(|input| input.input_seq == ack.input_seq).copied();
        while state.inputs.front().is_some_and(|input| input.input_seq <= ack.input_seq) {
            state.inputs.pop_front();
        }
        let fallback = ack.verdict == Verdict::NotConsumed
            && sent.is_some_and(|input| {
                now_ns.saturating_sub(input.sent_ns) <= window && input.document_generation == state.committed.0
            })
            && state.focused();
        out.push(Action::InputVerdict { target, input_seq: ack.input_seq, verdict: ack.verdict, fallback });
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// Host-side (producer) bookkeeping: a ring of registered buffers per target.

#[derive(Debug, Default)]
pub struct ProducerTarget {
    /// buffer_id -> frame in flight (None = free).
    pub ring: BTreeMap<u32, Option<u64>>,
    pub last_begin_frame: u64,
    /// The next frame must repaint everything (BEGIN_FRAME_REPAINT received).
    pub repaint: bool,
}

#[derive(Debug)]
pub struct Producer {
    pub targets: BTreeMap<u64, ProducerTarget>,
    pub next_frame_id: u64,
    pub last_seq: u64,
    /// Capabilities this host offered in CONNECT.
    pub offered: u64,
    /// Capabilities CONNECTED agreed (None before).
    pub agreed: Option<u64>,
}

impl Default for Producer {
    fn default() -> Self {
        Producer::new(CAPS_MASK)
    }
}

impl Producer {
    pub fn new(offered: u64) -> Producer {
        Producer { targets: BTreeMap::new(), next_frame_id: 0, last_seq: 0, offered, agreed: None }
    }

    fn has(&self, capability: u64) -> bool {
        self.agreed.is_some_and(|agreed| agreed & capability != 0)
    }

    /// Validates a shell -> host message (the host trusts the shell, but still checks).
    pub fn on_message(&mut self, envelope: &Envelope) -> Result<(), &'static str> {
        if envelope.msg.kind().direction() != wire::Direction::ShellToHost {
            return Err("wrong_direction");
        }
        if Some(envelope.seq) != self.last_seq.checked_add(1) {
            return Err("bad_seq");
        }
        self.last_seq = envelope.seq;
        if self.agreed.is_none() && !matches!(envelope.msg, Msg::Connected(_)) {
            return Err("not_connected");
        }
        match &envelope.msg {
            Msg::Connected(connected) => {
                if self.agreed.is_some() {
                    return Err("duplicate_connected");
                }
                if connected.version_major != VERSION_MAJOR || connected.version_minor > VERSION_MINOR {
                    return Err("bad_version");
                }
                if connected.capabilities & !self.offered != 0 {
                    return Err("capability_not_offered");
                }
                self.agreed = Some(connected.capabilities);
            }
            Msg::Release(release) => {
                if release.flags & wire::RELEASE_FENCE != 0 && !self.has(CAP_RELEASE_FENCES) {
                    return Err("capability_not_agreed");
                }
                let Some(target) = self.targets.get_mut(&release.target) else {
                    return Ok(()); // closed target: ignored
                };
                match target.ring.get_mut(&release.buffer_id) {
                    Some(slot) if *slot == Some(release.frame_id) => *slot = None,
                    _ => return Err("bad_release"),
                }
            }
            Msg::BeginFrame(tick) => {
                let repaint = tick.flags & BEGIN_FRAME_REPAINT != 0;
                if !repaint && !self.has(CAP_EXTERNAL_BEGIN_FRAME) {
                    return Err("capability_not_agreed");
                }
                if let Some(target) = self.targets.get_mut(&tick.target) {
                    if tick.sequence <= target.last_begin_frame {
                        return Err("begin_frame_order");
                    }
                    target.last_begin_frame = tick.sequence;
                    target.repaint |= repaint;
                }
            }
            Msg::ImeSetComposition(_) | Msg::ImeCommit(_) | Msg::ImeFinish(_) | Msg::ImeCancel(_)
                if !self.has(CAP_IME) =>
            {
                return Err("capability_not_agreed");
            }
            Msg::Drag(_) if !self.has(CAP_DRAG) => return Err("capability_not_agreed"),
            _ => {}
        }
        Ok(())
    }

    /// Picks a free buffer of the target's ring and marks it in flight under a new id.
    pub fn acquire(&mut self, target: u64) -> Option<(u32, u64)> {
        let ring = &mut self.targets.get_mut(&target)?.ring;
        let (&buffer_id, slot) = ring.iter_mut().find(|(_, slot)| slot.is_none())?;
        self.next_frame_id += 1;
        *slot = Some(self.next_frame_id);
        Some((buffer_id, self.next_frame_id))
    }

    /// The FRAME for an acquired buffer was never sent: the buffer is free again (the
    /// frame id stays used; ids only need to increase).
    pub fn cancel(&mut self, target: u64, buffer_id: u32, frame_id: u64) {
        if let Some(slot) = self.targets.get_mut(&target).and_then(|t| t.ring.get_mut(&buffer_id)) {
            if *slot == Some(frame_id) {
                *slot = None;
            }
        }
    }
}
