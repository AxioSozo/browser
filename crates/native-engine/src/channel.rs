//! The shell's end of one host's control channel: a `SOCK_STREAM` socket pair, one JSON
//! object per line in each direction.
//!
//! **Reading with backpressure, never a fatal rate (§7.4).** A reader thread parses at most
//! [`ChannelConfig::parse_per_target`] lines per open target per refresh, and none while
//! [`ChannelConfig::max_waiting`] events (or [`ChannelConfig::max_waiting_bytes`]) wait for
//! the shell's thread. The rest stays in the socket and the host's writer waits; its pages
//! do not: they run at full speed and the host's queue grows at their rate, up to the host's
//! own bound (64 MiB of critical lines, then `fatal {control_backlog}`, status 65). Nothing
//! about the rate of the channel ends a host on this side: only a protocol violation does
//! (a malformed line, a second hello, an event for a target this channel never had), and not
//! being there (dead, silent, not reading).
//!
//! **Per-tab fairness (§20.16, contract §21.8).** Each open target has two shares of its
//! own per refresh, [`ChannelConfig::reads_per_target`] each: one for console lines and one
//! for requests, so a noisy console never costs a page its prompts. Other events count
//! against neither. Over a share, what a page can multiply never waits in front of the
//! other tabs' lines: a console line goes to the target's own log ring ([`LOG_RING`] lines, the oldest dropped and counted
//! as `log_dropped`), handed to the shell after the queue, so the last lines survive as the
//! bounded log of §7.4 says; a page-driven request is answered at once as
//! the user's refusal (`requests_refused`) and reported by [`Channel::take_refused`], so the
//! shell tells the front end (`ShellEvent::Refused`); and a latest-state value only replaces the one
//! waiting. Cross-document events, tab state and answers always queue: each needs a document
//! load or a shell command. So a page that floods its tab's lines uses its own share and the
//! reader moves on to the lines behind them. The parse credit stays §7.4's 32 per open
//! target: pooled per channel, it is the reader's CPU bound, which one page can use up.
//!
//! **Latest-state is replaced, not queued.** A latest-state event (§7.4) replaces a waiting
//! one of its kind and target by going to the end of the queue, so nothing ever moves ahead
//! of an event that arrived before it (a commit in particular). The replaced entry's event
//! is dropped at once; only a fixed-size placeholder keeps its place until the shell's
//! thread passes it. One for an older document than one already seen for that kind and
//! target is dropped.
//!
//! **The queue's memory is bounded, polled or not.** The reader's bounds count every entry
//! of the queue (placeholders too) and what each holds: [`ChannelConfig::max_waiting`]
//! entries, [`ChannelConfig::max_waiting_bytes`] in all and
//! [`ChannelConfig::max_waiting_bytes_per_target`] per target. A shell whose thread does not
//! poll (a window that gets no refresh) therefore holds at most that, however long it is
//! away.
//!
//! **A bounded writer that never blocks the shell.** Commands go into an outbox; a writer
//! thread writes them in order. A lossy command (a state such as visibility or the cover)
//! replaces a waiting one of the same kind and target at the tail only. More than
//! [`ChannelConfig::max_outbox_bytes`] waiting fails the channel (`host_not_draining`).
//!
//! **Silence is measured only while the shell reads.** While the reader is paused (no
//! credit, or the shell's thread is behind), a heartbeat may be waiting in the socket, so
//! that time is not counted against the host (§7.4: a message that waits in a full pipe is
//! never a hang).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::schema::{self, Class, Event, Hello, LatestKind, RequestKind};

#[derive(Clone, Debug)]
pub struct ChannelConfig {
    /// One line, without its newline.
    pub max_line: usize,
    /// Console lines, and separately requests, per open target per refresh that reach the
    /// shell's queue (§7.4: 32).
    pub reads_per_target: u32,
    /// Lines parsed per open target (at least one) per refresh, all targets together: the
    /// reader's CPU bound. Over a target's own share its droppable lines are dropped.
    pub parse_per_target: u32,
    pub refresh: Duration,
    /// Events read and not yet taken by the shell's thread: above it the reader waits.
    pub max_waiting: usize,
    pub max_waiting_bytes: usize,
    /// Bytes waiting for one target: above it the reader waits too.
    pub max_waiting_bytes_per_target: usize,
    /// Command bytes the host has not read yet: above it the channel fails.
    pub max_outbox_bytes: usize,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        ChannelConfig {
            max_line: 64 * 1024,
            reads_per_target: 32,
            parse_per_target: 32,
            refresh: Duration::from_millis(16),
            max_waiting: 512,
            max_waiting_bytes: 4 << 20,
            max_waiting_bytes_per_target: 1 << 20,
            max_outbox_bytes: 256 * 1024,
        }
    }
}

/// Wakes whoever waits for any host's news (the supervisor's [`crate::Supervisor::wait`]).
#[derive(Debug, Default)]
pub struct Wake {
    tick: Mutex<u64>,
    cv: Condvar,
}

impl Wake {
    pub fn notify(&self) {
        *self.tick.lock().expect("wake") += 1;
        self.cv.notify_all();
    }
    /// Waits until a notification after `seen`, or `timeout`. Returns the current count.
    pub fn wait(&self, seen: u64, timeout: Duration) -> u64 {
        let tick = self.tick.lock().expect("wake");
        let (tick, _) = self.cv.wait_timeout_while(tick, timeout, |t| *t == seen).expect("wake");
        *tick
    }
    pub fn count(&self) -> u64 {
        *self.tick.lock().expect("wake")
    }
}

/// Why a channel failed, and the target the failing message named, if exactly one open
/// target of this channel (§15.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub reason: String,
    pub target: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub bytes_read: u64,
    pub events_read: u64,
    pub events_taken: u64,
    pub latest_superseded: u64,
    pub latest_stale: u64,
    pub closed_target_dropped: u64,
    pub read_pauses: u64,
    pub read_pauses_behind: u64,
    pub waiting_peak: usize,
    pub commands_sent: u64,
    pub commands_coalesced: u64,
    /// Console lines over their target's share, dropped.
    pub log_dropped: u64,
    /// Page-driven requests over their target's share, answered as refused.
    pub requests_refused: u64,
}

/// What a placeholder (an entry whose event was replaced or dropped) counts against the
/// byte bounds: about its size in memory.
const PLACEHOLDER: usize = 64;

/// Refused requests kept for [`Channel::take_refused`] between two polls.
pub const REFUSED_KEPT: usize = 1024;

/// Console lines a target keeps over its share (§7.4's bounded log): the newest win.
pub const LOG_RING: usize = 256;

struct Waiting {
    /// `None` once replaced or dropped: the event's strings are freed at once.
    event: Option<Event>,
    /// What the entry counts against the byte bounds now.
    cost: usize,
    target: Option<u64>,
    key: Option<(LatestKind, u64)>,
}

struct Outgoing {
    line: Vec<u8>,
    lossy: Option<(&'static str, u64)>,
}

struct State {
    failure: Option<Failure>,
    // handshake
    token: String,
    pid: u64,
    allow_test_hooks: bool,
    hello: Option<Hello>,
    hello_taken: bool,
    // targets
    open: HashSet<u64>,
    ever: HashSet<u64>,
    newest: HashMap<(LatestKind, u64), u64>,
    // reading
    credit: u32,
    /// Console lines per target that reached the queue in this refresh (its log share).
    log_used: HashMap<u64, u32>,
    /// Requests per target that reached the queue in this refresh (its request share).
    request_used: HashMap<u64, u32>,
    /// Requests refused over their target's share, for the shell to tell (at most
    /// [`REFUSED_KEPT`]; beyond that only counted).
    refused: VecDeque<(u64, RequestKind, u64)>,
    /// Console lines over a target's share, newest last, at most [`LOG_RING`] per target.
    /// While a target's ring holds lines, all its console lines go there (order holds).
    log_ring: HashMap<u64, VecDeque<Event>>,
    credit_at: Instant,
    paused_since: Option<Instant>,
    paused_in_silence: Duration,
    last_beat: Instant,
    // queue to the shell
    inbox: VecDeque<Waiting>,
    inbox_front: u64,
    inbox_live: usize,
    inbox_bytes: usize,
    target_bytes: HashMap<u64, usize>,
    latest_at: HashMap<(LatestKind, u64), u64>,
    // queue to the host
    outbox: VecDeque<Outgoing>,
    outbox_bytes: usize,
    counters: Counters,
}

impl State {
    /// Drops a waiting entry's event, keeping its place in the queue.
    fn drop_waiting(&mut self, index: usize) -> bool {
        let Some(item) = self.inbox.get_mut(index) else { return false };
        if item.event.take().is_none() {
            return false;
        }
        let freed = item.cost - PLACEHOLDER;
        item.cost = PLACEHOLDER;
        self.inbox_live -= 1;
        self.inbox_bytes -= freed;
        if let Some(target) = item.target {
            if let Some(bytes) = self.target_bytes.get_mut(&target) {
                *bytes -= freed;
            }
        }
        true
    }

    fn pop_waiting(&mut self) -> Option<Waiting> {
        let item = self.inbox.pop_front()?;
        self.inbox_front += 1;
        if item.event.is_some() {
            self.inbox_live -= 1;
        }
        self.inbox_bytes -= item.cost;
        if let Some(target) = item.target {
            if let Some(bytes) = self.target_bytes.get_mut(&target) {
                *bytes -= item.cost;
                if *bytes == 0 {
                    self.target_bytes.remove(&target);
                }
            }
        }
        Some(item)
    }
}

struct Shared {
    state: Mutex<State>,
    reader_cv: Condvar,
    writer_cv: Condvar,
    stream: UnixStream,
    config: ChannelConfig,
    wake: Arc<Wake>,
}

impl Shared {
    fn fail(&self, state: &mut State, reason: impl Into<String>, target: Option<u64>) {
        if state.failure.is_some() {
            return;
        }
        // Attribution (§15.3): only an open target of this channel can be named.
        let target = target.filter(|t| state.open.contains(t));
        state.failure = Some(Failure { reason: reason.into(), target });
        state.outbox.clear();
        state.outbox_bytes = 0;
        let _ = self.stream.shutdown(Shutdown::Both);
        self.reader_cv.notify_all();
        self.writer_cv.notify_all();
        self.wake.notify();
    }
}

/// The shell's end of one host's control channel.
pub struct Channel {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Channel {
    /// Starts the reader and writer threads on the shell's end of the pair. `token` and
    /// `pid` are what the host's hello must carry.
    pub fn start(
        stream: UnixStream,
        config: ChannelConfig,
        token: String,
        pid: u32,
        allow_test_hooks: bool,
        wake: Arc<Wake>,
    ) -> std::io::Result<Channel> {
        let now = Instant::now();
        let reader_stream = stream.try_clone()?;
        let writer_stream = stream.try_clone()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                failure: None,
                token,
                pid: pid as u64,
                allow_test_hooks,
                hello: None,
                hello_taken: false,
                open: HashSet::new(),
                ever: HashSet::new(),
                newest: HashMap::new(),
                credit: 0,
                log_used: HashMap::new(),
                request_used: HashMap::new(),
                refused: VecDeque::new(),
                log_ring: HashMap::new(),
                credit_at: now - config.refresh,
                paused_since: None,
                paused_in_silence: Duration::ZERO,
                last_beat: now,
                inbox: VecDeque::new(),
                inbox_front: 0,
                inbox_live: 0,
                inbox_bytes: 0,
                target_bytes: HashMap::new(),
                latest_at: HashMap::new(),
                outbox: VecDeque::new(),
                outbox_bytes: 0,
                counters: Counters::default(),
            }),
            reader_cv: Condvar::new(),
            writer_cv: Condvar::new(),
            stream,
            config,
            wake,
        });
        let reader = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name(format!("axio-host-{pid}-read"))
                .spawn(move || read_loop(&shared, reader_stream))?
        };
        let writer = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name(format!("axio-host-{pid}-write"))
                .spawn(move || write_loop(&shared, writer_stream))?
        };
        Ok(Channel { shared, threads: vec![reader, writer] })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.state.lock().expect("channel state")
    }

    pub fn failure(&self) -> Option<Failure> {
        self.state().failure.clone()
    }

    /// Fails the channel (first reason wins): stops reading and writing at once.
    pub fn fail(&self, reason: impl Into<String>, target: Option<u64>) {
        let mut state = self.state();
        self.shared.fail(&mut state, reason, target);
    }

    /// The host's hello, once, after the channel checked its token, pid and protocol.
    pub fn take_hello(&self) -> Option<Hello> {
        let mut state = self.state();
        if state.hello_taken {
            return None;
        }
        let hello = state.hello.clone()?;
        state.hello_taken = true;
        Some(hello)
    }

    pub fn said_hello(&self) -> bool {
        self.state().hello.is_some()
    }

    /// The shell opened `target` in this host (before it sends the command that creates it).
    pub fn target_opened(&self, target: u64) {
        let mut state = self.state();
        state.open.insert(target);
        state.ever.insert(target);
    }

    /// The shell closed `target`: its events still on their way are dropped, its
    /// latest-state bookkeeping is forgotten.
    pub fn target_closed(&self, target: u64) {
        let mut state = self.state();
        state.open.remove(&target);
        state.newest.retain(|(_, t), _| *t != target);
        let state = &mut *state;
        for index in 0..state.inbox.len() {
            if state.inbox[index].target == Some(target) && state.drop_waiting(index) {
                state.counters.closed_target_dropped += 1;
            }
        }
        state.latest_at.retain(|(_, t), _| *t != target);
        state.refused.retain(|(t, _, _)| *t != target);
        if let Some(ring) = state.log_ring.remove(&target) {
            state.counters.closed_target_dropped += ring.len() as u64;
        }
        self.shared.reader_cv.notify_all();
    }

    /// Takes up to `max` waiting events, in arrival order; the log rings' lines (over a
    /// target's share) once the queue is empty.
    pub fn take(&self, max: usize) -> Vec<Event> {
        let mut state = self.state();
        let state = &mut *state;
        let mut out = Vec::new();
        while out.len() < max {
            let seq = state.inbox_front;
            let Some(item) = state.pop_waiting() else { break };
            if let Some(key) = item.key {
                if state.latest_at.get(&key) == Some(&seq) {
                    state.latest_at.remove(&key);
                }
            }
            let Some(event) = item.event else { continue };
            state.counters.events_taken += 1;
            out.push(event);
        }
        if state.inbox.is_empty() {
            let mut targets: Vec<u64> = state.log_ring.keys().copied().collect();
            targets.sort_unstable();
            for target in targets {
                let Some(ring) = state.log_ring.get_mut(&target) else { continue };
                while out.len() < max {
                    let Some(event) = ring.pop_front() else { break };
                    state.counters.events_taken += 1;
                    out.push(event);
                }
                if ring.is_empty() {
                    state.log_ring.remove(&target);
                }
            }
        }
        self.shared.reader_cv.notify_all();
        out
    }

    /// Requests the reader refused over their target's share since the last call: target,
    /// kind and request id. Each was answered `allow:false` to the host already.
    pub fn take_refused(&self) -> Vec<(u64, RequestKind, u64)> {
        self.state().refused.drain(..).collect()
    }

    /// Queues a command line (without newline). Never blocks.
    pub fn send(&self, mut line: Vec<u8>, lossy: Option<(&'static str, u64)>) {
        let mut state = self.state();
        if state.failure.is_some() {
            return;
        }
        line.push(b'\n');
        let state_ref = &mut *state;
        if let (Some(key), Some(tail)) = (lossy, state_ref.outbox.back()) {
            if tail.lossy == Some(key) {
                let old = state_ref.outbox.pop_back().expect("tail");
                state_ref.outbox_bytes -= old.line.len();
                state_ref.counters.commands_coalesced += 1;
            }
        }
        state_ref.outbox_bytes += line.len();
        state_ref.outbox.push_back(Outgoing { line, lossy });
        state_ref.counters.commands_sent += 1;
        if state_ref.outbox_bytes > self.shared.config.max_outbox_bytes {
            self.shared.fail(&mut state, "host_not_draining", None);
            return;
        }
        self.shared.writer_cv.notify_all();
    }

    /// Time since the last heartbeat (or since the start), not counting time the reader
    /// spent paused.
    pub fn silence(&self, now: Instant) -> Duration {
        let state = self.state();
        let paused_now = state.paused_since.map(|since| now.saturating_duration_since(since)).unwrap_or_default();
        now.saturating_duration_since(state.last_beat).saturating_sub(state.paused_in_silence + paused_now)
    }

    pub fn counters(&self) -> Counters {
        self.state().counters.clone()
    }

    /// Entries (placeholders too) and the bytes they count, waiting for the shell's thread.
    pub fn waiting(&self) -> (usize, usize) {
        let state = self.state();
        (state.inbox.len(), state.inbox_bytes)
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.fail("channel_closed", None);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// May the reader take one more line now? Refreshes the credit at refresh boundaries.
fn may_take(shared: &Shared, state: &mut State, now: Instant) -> Result<(), bool> {
    let config = &shared.config;
    if now.saturating_duration_since(state.credit_at) >= config.refresh {
        state.credit_at = now;
        state.credit = config.parse_per_target.max(1).saturating_mul(state.open.len().max(1) as u32);
        state.log_used.clear();
        state.request_used.clear();
    }
    let behind = state.inbox.len() >= config.max_waiting
        || state.inbox_bytes >= config.max_waiting_bytes
        || state.target_bytes.values().any(|bytes| *bytes >= config.max_waiting_bytes_per_target);
    if behind || state.credit == 0 {
        return Err(behind);
    }
    Ok(())
}

fn read_loop(shared: &Shared, mut stream: UnixStream) {
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 32 * 1024];
    loop {
        // Whole lines already read go first.
        while let Some(newline) = pending.iter().position(|b| *b == b'\n') {
            if newline > shared.config.max_line {
                let mut state = shared.state.lock().expect("channel state");
                shared.fail(&mut state, "line_too_long", None);
                return;
            }
            // Wait for credit and room; the time waited is not the host's silence.
            {
                let mut state = shared.state.lock().expect("channel state");
                loop {
                    if state.failure.is_some() {
                        return;
                    }
                    let now = Instant::now();
                    match may_take(shared, &mut state, now) {
                        Ok(()) => break,
                        Err(behind) => {
                            if state.paused_since.is_none() {
                                state.paused_since = Some(now);
                                state.counters.read_pauses += 1;
                                if behind {
                                    state.counters.read_pauses_behind += 1;
                                }
                            }
                            let wait =
                                shared.config.refresh.saturating_sub(now.saturating_duration_since(state.credit_at));
                            state = shared
                                .reader_cv
                                .wait_timeout(state, wait.max(Duration::from_millis(1)))
                                .expect("channel state")
                                .0;
                        }
                    }
                }
                if let Some(since) = state.paused_since.take() {
                    let paused = since.elapsed();
                    state.paused_in_silence += paused;
                }
                state.credit -= 1;
            }
            let line: Vec<u8> = pending.drain(..=newline).collect();
            if !take_line(shared, &line[..line.len() - 1]) {
                return;
            }
        }
        if pending.len() > shared.config.max_line {
            let mut state = shared.state.lock().expect("channel state");
            shared.fail(&mut state, "line_too_long", None);
            return;
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                let mut state = shared.state.lock().expect("channel state");
                shared.fail(&mut state, "host_died", None);
                return;
            }
            Ok(n) => {
                pending.extend_from_slice(&chunk[..n]);
                shared.state.lock().expect("channel state").counters.bytes_read += n as u64;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                let mut state = shared.state.lock().expect("channel state");
                shared.fail(&mut state, "host_died", None);
                return;
            }
        }
    }
}

/// One line: validate, check the handshake, classify, queue. `false` ends the reader.
fn take_line(shared: &Shared, line: &[u8]) -> bool {
    let parsed = schema::parse_event(line);
    let mut state = shared.state.lock().expect("channel state");
    if state.failure.is_some() {
        return false;
    }
    let event = match parsed {
        Ok(event) => event,
        Err(why) => {
            shared.fail(&mut state, format!("malformed_event:{why}"), None);
            return false;
        }
    };
    state.counters.events_read += 1;
    if state.hello.is_none() {
        // The first message is hello with this spawn's token and the pid posix_spawn gave.
        let fault = match &event {
            Event::Fatal { .. } => Some("host_refused_to_start"),
            Event::Hello(hello)
                if constant_time_eq(hello.token.as_bytes(), state.token.as_bytes())
                    && hello.pid == state.pid
                    && hello.protocol == schema::PROTOCOL =>
            {
                if hello.test_hooks && !state.allow_test_hooks {
                    Some("test_host_in_product")
                } else {
                    None
                }
            }
            _ => Some("bad_hello"),
        };
        if let Some(reason) = fault {
            shared.fail(&mut state, reason, None);
            return false;
        }
        let Event::Hello(hello) = event else { unreachable!("checked above") };
        state.token.clear();
        state.hello = Some(hello);
        state.last_beat = Instant::now();
        state.paused_in_silence = Duration::ZERO;
        shared.wake.notify();
        return true;
    }
    match &event {
        Event::Hello(_) => {
            shared.fail(&mut state, "duplicate_hello", None);
            return false;
        }
        Event::Heartbeat { .. } => {
            state.last_beat = Instant::now();
            state.paused_in_silence = Duration::ZERO;
            return true;
        }
        Event::Fatal { .. } => {
            shared.fail(&mut state, "host_reported_fatal", None);
            return false;
        }
        _ => {}
    }
    if let Some(target) = event.target() {
        if !state.ever.contains(&target) {
            // A target this channel never had: no honest host names one. Names no tab.
            shared.fail(&mut state, "unknown_target", None);
            return false;
        }
        if !state.open.contains(&target) {
            // Of a target the shell closed: on its way when the shell closed it.
            state.counters.closed_target_dropped += 1;
            return true;
        }
    }
    // The target's shares (§21.8): over them, what a page can multiply does not queue.
    if let Some(target) = event.target() {
        let share = shared.config.reads_per_target;
        if matches!(event, Event::Console { .. }) {
            let used = state.log_used.entry(target).or_insert(0);
            let over = *used >= share;
            if !over {
                *used += 1;
            }
            if over || state.log_ring.contains_key(&target) {
                // While the ring holds lines, every console line goes there (order holds).
                let st = &mut *state;
                let ring = st.log_ring.entry(target).or_default();
                if ring.len() >= LOG_RING {
                    ring.pop_front();
                    st.counters.log_dropped += 1;
                }
                ring.push_back(event);
                shared.wake.notify();
                return true;
            }
        } else if let Event::Request { req, kind, .. } = &event {
            let used = state.request_used.entry(target).or_insert(0);
            if *used >= share {
                let line = format!("{{\"cmd\":\"answer\",\"target\":{target},\"req\":{req},\"allow\":false}}\n");
                state.outbox_bytes += line.len();
                state.outbox.push_back(Outgoing { line: line.into_bytes(), lossy: None });
                state.counters.requests_refused += 1;
                if state.refused.len() < REFUSED_KEPT {
                    state.refused.push_back((target, *kind, *req));
                }
                if state.outbox_bytes > shared.config.max_outbox_bytes {
                    shared.fail(&mut state, "host_not_draining", None);
                    return false;
                }
                shared.writer_cv.notify_all();
                shared.wake.notify();
                return true;
            }
            *used += 1;
        }
    }
    let mut key = None;
    if let (Class::LatestState(kind), Some(target), Some(generation)) =
        (event.class(), event.target(), event.generation())
    {
        let newest = state.newest.entry((kind, target)).or_insert(generation);
        if generation < *newest {
            state.counters.latest_stale += 1;
            return true;
        }
        *newest = generation;
        key = Some((kind, target));
    }
    let state = &mut *state;
    if let Some(key) = key {
        if let Some(seq) = state.latest_at.get(&key).copied() {
            if seq >= state.inbox_front && state.drop_waiting((seq - state.inbox_front) as usize) {
                state.counters.latest_superseded += 1;
            }
        }
        state.latest_at.insert(key, state.inbox_front + state.inbox.len() as u64);
    }
    // What the event holds: its line is a fair measure of its strings, plus the entry.
    let cost = line.len() + 1 + PLACEHOLDER;
    let target = event.target();
    state.inbox.push_back(Waiting { event: Some(event), cost, target, key });
    state.inbox_live += 1;
    state.inbox_bytes += cost;
    if let Some(target) = target {
        *state.target_bytes.entry(target).or_insert(0) += cost;
    }
    state.counters.waiting_peak = state.counters.waiting_peak.max(state.inbox.len());
    shared.wake.notify();
    true
}

fn write_loop(shared: &Shared, mut stream: UnixStream) {
    loop {
        let item = {
            let mut state = shared.state.lock().expect("channel state");
            loop {
                if state.failure.is_some() {
                    return;
                }
                if let Some(item) = state.outbox.pop_front() {
                    state.outbox_bytes -= item.line.len();
                    break item;
                }
                state = shared.writer_cv.wait(state).expect("channel state");
            }
        };
        if stream.write_all(&item.line).is_err() {
            let mut state = shared.state.lock().expect("channel state");
            shared.fail(&mut state, "host_died", None);
            return;
        }
    }
}
