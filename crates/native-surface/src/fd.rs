//! Linux transport (contracts/engine-surface-v2.md §7.2): one SOCK_SEQPACKET socketpair
//! per engine host. Every datagram is exactly one wire message; descriptors travel as
//! SCM_RIGHTS and the kernel attaches the sender's SCM_CREDENTIALS (SO_PASSCRED), which
//! the receiver checks on every message, like the Mach audit trailer on macOS.
//!
//! Handle checks: shm = sealed memfd (F_SEAL_SHRINK|GROW, tmpfs only, regular, big
//! enough), mapped read-only and its descriptor closed at once; dmabuf = fdinfo
//! `exp_name`/`size` plus dma-buf filesystem magic, kept open for GPU import and fence
//! export, CPU-mapped only when the exporter is `udmabuf` (ordinary shmem pages); fence =
//! anon-inode `sync_file` answering SYNC_IOC_FILE_INFO. The first check of each never
//! calls into a filesystem driver (a FUSE descriptor must not stall the shell). Received
//! descriptors are CLOEXEC and owned from the first instruction, so every rejection
//! closes them.
//!
//! The shell never blocks on a host's buffer: it never calls DMA_BUF_IOCTL_SYNC (which
//! waits on the buffer's fences with no timeout) and never `poll`s a fence with a timeout
//! on a thread it needs. A dma-buf frame's pending writes are exported as a sync_file
//! ([`pending_writes`]) and polled with the frame's explicit acquire fence in the receive
//! loop's poll set; [`crate::state::Receiver::tick`] fails the channel at the deadline.

use std::ffi::CString;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;

use crate::state::{HandleFacts, HandleKey};
use crate::wire::{self, BufferAdd, Direction, Envelope, Platform, Storage, MAX_MESSAGE, MODIFIER_LINEAR};

/// 4 planes + 1 fence; more descriptors truncate the control buffer and are rejected.
pub const MAX_FDS: usize = 5;
pub const DMA_BUF_MAGIC: i64 = 0x444d_4142;
pub const TMPFS_MAGIC: i64 = 0x0102_1994;
pub const HUGETLBFS_MAGIC: i64 = 0x9584_58f6;
pub const ANON_INODE_FS_MAGIC: i64 = 0x0904_1934;

const UDMABUF_CREATE: libc::c_ulong = 0x4018_7542;
const UDMABUF_FLAGS_CLOEXEC: u32 = 1;
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xc008_6202;
const SYNC_IOC_FILE_INFO: libc::c_ulong = 0xc038_3e04;
pub const DMA_BUF_SYNC_READ: u64 = 1;
pub const DMA_BUF_SYNC_WRITE: u64 = 2;
pub const DMA_BUF_SYNC_START: u64 = 0;
pub const DMA_BUF_SYNC_END: u64 = 4;

#[repr(C)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

#[repr(C)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: i32,
}

#[repr(C)]
struct SyncFileInfo {
    name: [u8; 32],
    status: i32,
    flags: u32,
    num_fences: u32,
    pad: u32,
    sync_fence_info: u64,
}

fn check(value: libc::c_int) -> io::Result<libc::c_int> {
    if value < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}

pub fn now_ns() -> u64 {
    let mut ts: libc::timespec = unsafe { zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub fn thread_cpu_ns() -> u64 {
    let mut ts: libc::timespec = unsafe { zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub fn sleep_until_ns(deadline: u64) {
    let ts = libc::timespec { tv_sec: (deadline / 1_000_000_000) as i64, tv_nsec: (deadline % 1_000_000_000) as i64 };
    unsafe {
        while libc::clock_nanosleep(libc::CLOCK_MONOTONIC, libc::TIMER_ABSTIME, &ts, ptr::null_mut()) == libc::EINTR {}
    }
}

/// Open descriptors of this process (leak checks).
pub fn open_fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd").map(|dir| dir.count().saturating_sub(1)).unwrap_or(usize::MAX)
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    let mut filled = 0;
    while filled < N {
        let n = unsafe { libc::getrandom(out[filled..].as_mut_ptr() as *mut libc::c_void, N - filled, 0) };
        if n > 0 {
            filled += n as usize;
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Socket

/// (shell end, host end): SOCK_SEQPACKET, CLOEXEC, SO_PASSCRED on both ends.
pub fn socketpair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    check(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) })?;
    let pair = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&pair.0, &pair.1] {
        let on: libc::c_int = 1;
        check(unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PASSCRED,
                &on as *const _ as *const libc::c_void,
                4,
            )
        })?;
    }
    Ok(pair)
}

/// Sends one datagram with `fds` as SCM_RIGHTS. `dontwait`: never block (the shell).
pub fn send(socket: RawFd, bytes: &[u8], fds: &[RawFd], dontwait: bool) -> io::Result<()> {
    if fds.len() > MAX_FDS || bytes.len() > MAX_MESSAGE {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut libc::c_void, iov_len: bytes.len() };
    let mut control = [0u64; 16];
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        let data_len = size_of_val(fds) as u32;
        msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(data_len) } as usize;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(data_len) as usize;
            ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(cmsg) as *mut RawFd, fds.len());
        }
    }
    let flags = libc::MSG_NOSIGNAL | if dontwait { libc::MSG_DONTWAIT } else { 0 };
    loop {
        let sent = unsafe { libc::sendmsg(socket, &msg, flags) };
        if sent >= 0 {
            return if sent as usize == bytes.len() { Ok(()) } else { Err(io::Error::other("short send")) };
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Host side: waits at most `timeout_ms` for room in the socket, then sends without
/// blocking. A shell that stopped reading fails the send instead of hanging the host.
pub fn send_timeout(socket: RawFd, bytes: &[u8], fds: &[RawFd], timeout_ms: i32) -> io::Result<()> {
    let mut poll = libc::pollfd { fd: socket, events: libc::POLLOUT, revents: 0 };
    loop {
        let ready = unsafe { libc::poll(&mut poll, 1, timeout_ms) };
        if ready >= 0 {
            break;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error());
        }
    }
    send(socket, bytes, fds, true)
}

pub enum Received {
    /// A well-formed message from the expected sender with exactly the descriptors it needs.
    Message {
        envelope: Envelope,
        fds: Vec<OwnedFd>,
        bytes: usize,
    },
    /// Peer closed (host died or exited).
    Closed,
    /// Not from the expected process (descriptors closed).
    Ignored(&'static str),
    /// Protocol error from the expected process (descriptors closed): fail the channel.
    Fatal(&'static str),
    WouldBlock,
}

/// The shell's end of one channel (§3.2) with the receive thread's CPU cap (§7.4) for this
/// channel, charged on every [`ShellSocket::receive`]: a loop that reads the host through
/// it cannot spend more than `budget / period` of a core on the channel, whatever the host
/// sends. One cap per channel, read on its own thread (contract §7.4): the cap sleeps the
/// thread, so two channels on one thread would delay each other.
pub struct ShellSocket {
    socket: OwnedFd,
    host_pid: u32,
    period_ns: u64,
    budget_ns: u64,
    cap: Option<crate::cap::CpuCap>,
}

impl ShellSocket {
    /// A thread that is not real-time passes `budget_ns == period_ns`.
    pub fn new(socket: OwnedFd, host_pid: u32, period_ns: u64, budget_ns: u64) -> ShellSocket {
        assert!(period_ns > 0 && budget_ns <= period_ns, "CPU cap: budget must fit the period");
        ShellSocket { socket, host_pid, period_ns, budget_ns, cap: None }
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }

    /// Periods in which the cap ran out and the receive thread slept early.
    pub fn throttled(&self) -> u64 {
        self.cap.map_or(0, |cap| cap.throttled)
    }

    pub fn cap_share(&self) -> f64 {
        self.budget_ns as f64 / self.period_ns as f64
    }

    /// Charges the cap for the calling thread's CPU since the previous call (sleeping to
    /// the next period once this period's budget is spent), then [`receive`]s one datagram
    /// from the host.
    pub fn receive(&mut self, dontwait: bool) -> Received {
        let (now, cpu) = (now_ns(), thread_cpu_ns());
        let (period, budget) = (self.period_ns, self.budget_ns);
        let cap = self.cap.get_or_insert_with(|| crate::cap::CpuCap::new(period, budget, now, cpu));
        if let Some(deadline) = cap.charge(now, cpu) {
            sleep_until_ns(deadline);
        }
        receive(self.socket.as_raw_fd(), self.host_pid, Direction::HostToShell, dontwait)
    }
}

/// Receives one datagram and validates the transport layer.
pub fn receive(socket: RawFd, expected_pid: u32, direction: Direction, dontwait: bool) -> Received {
    let mut buffer = [0u8; MAX_MESSAGE + 64];
    let mut iov = libc::iovec { iov_base: buffer.as_mut_ptr() as *mut libc::c_void, iov_len: buffer.len() };
    // Room for one ucred and MAX_FDS descriptors (CMSG alignment leaves room for one
    // more, which the count check rejects); beyond that the kernel sets MSG_CTRUNC and
    // closes the excess itself.
    let space = unsafe {
        libc::CMSG_SPACE((MAX_FDS * size_of::<RawFd>()) as u32) + libc::CMSG_SPACE(size_of::<libc::ucred>() as u32)
    } as usize;
    let mut control = [0u64; 16];
    assert!(space <= size_of::<[u64; 16]>());
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space;
    let flags = libc::MSG_CMSG_CLOEXEC | if dontwait { libc::MSG_DONTWAIT } else { 0 };
    let received = loop {
        let n = unsafe { libc::recvmsg(socket, &mut msg, flags) };
        if n >= 0 {
            break n as usize;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Received::WouldBlock,
            _ => return Received::Fatal("receive_failed"),
        }
    };
    // Own every descriptor first, so each early return closes them.
    let mut fds: Vec<OwnedFd> = Vec::new();
    let mut credentials: Option<libc::ucred> = None;
    let mut unknown_control = false;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            let header = &*cmsg;
            let data = libc::CMSG_DATA(cmsg);
            let data_len = header.cmsg_len - libc::CMSG_LEN(0) as usize;
            if header.cmsg_level == libc::SOL_SOCKET && header.cmsg_type == libc::SCM_RIGHTS {
                for index in 0..data_len / size_of::<RawFd>() {
                    let fd = ptr::read_unaligned((data as *const RawFd).add(index));
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            } else if header.cmsg_level == libc::SOL_SOCKET
                && header.cmsg_type == libc::SCM_CREDENTIALS
                && data_len >= size_of::<libc::ucred>()
                && credentials.is_none()
            {
                credentials = Some(ptr::read_unaligned(data as *const libc::ucred));
            } else {
                unknown_control = true;
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    if received == 0 && fds.is_empty() && msg.msg_flags & libc::MSG_TRUNC == 0 {
        // A zero-length datagram is never a valid message; with no credentials it is EOF.
        if credentials.is_none() {
            return Received::Closed;
        }
    }
    let Some(credentials) = credentials else {
        return Received::Fatal("no_credentials");
    };
    if credentials.pid as u32 != expected_pid || credentials.uid != unsafe { libc::getuid() } {
        return Received::Ignored("wrong_sender");
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Received::Fatal("too_many_descriptors");
    }
    if msg.msg_flags & libc::MSG_TRUNC != 0 || received > MAX_MESSAGE {
        return Received::Fatal("message_too_large");
    }
    if unknown_control {
        return Received::Fatal("unexpected_control_message");
    }
    let envelope = match wire::decode_from(&buffer[..received], direction) {
        Ok(envelope) => envelope,
        Err(error) => return Received::Fatal(error.0),
    };
    match wire::expected_handles(&envelope.msg, Platform::Fd) {
        Ok(count) if count == fds.len() => Received::Message { envelope, fds, bytes: received },
        Ok(_) => Received::Fatal("handle_count"),
        Err(error) => Received::Fatal(error.0),
    }
}

// ---------------------------------------------------------------------------------------
// Handle validation

fn fs_magic(fd: RawFd) -> io::Result<i64> {
    let mut info: libc::statfs = unsafe { zeroed() };
    check(unsafe { libc::fstatfs(fd, &mut info) })?;
    Ok(info.f_type as i64)
}

fn stat(fd: RawFd) -> io::Result<libc::stat> {
    let mut info: libc::stat = unsafe { zeroed() };
    check(unsafe { libc::fstat(fd, &mut info) })?;
    Ok(info)
}

fn link_name(fd: RawFd) -> String {
    std::fs::read_link(format!("/proc/self/fd/{fd}")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

fn map(fd: RawFd, length: usize, protection: libc::c_int) -> io::Result<*mut u8> {
    if length == 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let pointer = unsafe { libc::mmap(ptr::null_mut(), length, protection, libc::MAP_SHARED, fd, 0) };
    if pointer == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(pointer as *mut u8)
}

/// The shell's read-only view of a host's buffer. The host can change these bytes at any
/// moment, so no Rust reference ever points into it: reads are volatile word loads or
/// copies into memory the shell owns.
pub struct ReadMapping {
    pointer: *mut u8,
    length: usize,
}

unsafe impl Send for ReadMapping {}

impl ReadMapping {
    pub fn new(fd: RawFd, length: usize) -> io::Result<ReadMapping> {
        Ok(ReadMapping { pointer: map(fd, length, libc::PROT_READ)?, length })
    }
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    /// The u64 at `offset` (8-byte aligned and inside the mapping), else `None`.
    pub fn read_u64(&self, offset: usize) -> Option<u64> {
        if !offset.is_multiple_of(8) || offset.checked_add(8)? > self.length {
            return None;
        }
        Some(unsafe { ptr::read_volatile(self.pointer.add(offset) as *const u64) })
    }
    /// Copies `out.len()` bytes from `offset` into shell memory; false if out of range.
    pub fn copy_into(&self, offset: usize, out: &mut [u8]) -> bool {
        match offset.checked_add(out.len()) {
            Some(end) if end <= self.length => {
                unsafe { ptr::copy_nonoverlapping(self.pointer.add(offset), out.as_mut_ptr(), out.len()) };
                true
            }
            _ => false,
        }
    }
}

impl Drop for ReadMapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.pointer as *mut libc::c_void, self.length) };
    }
}

/// The producer's writable mapping of its own buffer (fake engine host and tests).
pub struct WriteMapping {
    pointer: *mut u8,
    length: usize,
}

unsafe impl Send for WriteMapping {}

impl WriteMapping {
    pub fn new(fd: RawFd, length: usize) -> io::Result<WriteMapping> {
        Ok(WriteMapping { pointer: map(fd, length, libc::PROT_READ | libc::PROT_WRITE)?, length })
    }
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    pub fn write_u64(&self, offset: usize, value: u64) -> bool {
        if !offset.is_multiple_of(8) || offset.checked_add(8).is_none_or(|end| end > self.length) {
            return false;
        }
        unsafe { ptr::write_volatile(self.pointer.add(offset) as *mut u64, value) };
        true
    }
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.pointer
    }
}

impl Drop for WriteMapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.pointer as *mut libc::c_void, self.length) };
    }
}

/// A validated, registered buffer: the descriptors the shell keeps (dma-buf planes; none
/// for shm) and, when CPU-readable, a read-only mapping.
pub struct Buffer {
    pub fds: Vec<OwnedFd>,
    pub mapping: Option<ReadMapping>,
    pub storage: Storage,
}

impl Buffer {
    /// CPU read of the stamp at byte 0. Never blocks: for a dma-buf the caller has already
    /// seen its pending writes signal ([`pending_writes`]); udmabuf pages are ordinary
    /// shmem pages, coherent for the CPU.
    pub fn read_stamp(&self) -> Option<u64> {
        self.mapping.as_ref()?.read_u64(0)
    }

    /// A sync_file that signals when every write already queued on this dma-buf finished
    /// (None for shm, which has no implicit fences).
    pub fn pending_writes(&self) -> io::Result<Option<OwnedFd>> {
        match self.storage {
            Storage::DmaBuf => pending_writes(&self.fds[0]).map(Some),
            _ => Ok(None),
        }
    }
}

/// Validates the descriptors of a BUFFER_ADD (already counted by [`receive`]).
pub fn validate_buffer(fds: Vec<OwnedFd>, add: &BufferAdd) -> Result<(Buffer, HandleFacts), &'static str> {
    match add.storage {
        Storage::Shm => validate_shm(fds, add),
        Storage::DmaBuf => validate_dmabuf(fds, add),
        Storage::IoSurface => Err("storage_not_on_platform"),
    }
}

fn validate_shm(fds: Vec<OwnedFd>, add: &BufferAdd) -> Result<(Buffer, HandleFacts), &'static str> {
    if fds.len() != 1 {
        return Err("handle_count");
    }
    let fd = fds[0].as_raw_fd();
    // Seals first: F_GET_SEALS never calls into a filesystem driver, and only memfds can
    // carry SHRINK|GROW seals, so a FUSE-backed descriptor (whose fstat or page faults
    // would block on the engine's own daemon) is rejected before anything touches it.
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    let required = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW;
    if seals < 0 || seals & required != required {
        return Err("not_sealed");
    }
    // tmpfs only: hugetlbfs pages are reserved at mmap time and a host that later runs
    // the pool dry would turn the shell's first read into SIGBUS.
    let magic = fs_magic(fd).map_err(|_| "not_shm")?;
    if magic != TMPFS_MAGIC {
        return Err("not_shm");
    }
    let info = stat(fd).map_err(|_| "not_shm")?;
    if info.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err("not_regular_file");
    }
    let size = info.st_size as u64;
    if size < add.total_bytes {
        return Err("handle_too_small");
    }
    let mapping = ReadMapping::new(fd, add.total_bytes as usize).map_err(|_| "mmap_failed")?;
    // The mapping keeps the pages; the descriptor is closed now and costs the shell's
    // descriptor table nothing while the buffer stays registered. The sealed size is what
    // the host pins, and what the budget charges.
    drop(fds);
    let facts = HandleFacts::new(HandleKey(info.st_dev, info.st_ino), size);
    Ok((Buffer { fds: Vec::new(), mapping: Some(mapping), storage: Storage::Shm }, facts))
}

/// The kernel's own description of a dma-buf (`/proc/self/fdinfo`): its size, or None if
/// `fd` is not a dma-buf. Reading fdinfo never calls into the file's filesystem.
pub fn dmabuf_fdinfo_size(fd: RawFd) -> Option<u64> {
    dmabuf_fdinfo(fd).map(|(size, _)| size)
}

/// (size, exporter name) from `/proc/self/fdinfo`, or None if `fd` is not a dma-buf.
pub fn dmabuf_fdinfo(fd: RawFd) -> Option<(u64, String)> {
    let text = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()?;
    let mut size = None;
    let mut exporter = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("size:") {
            size = value.trim().parse().ok();
        } else if let Some(value) = line.strip_prefix("exp_name:") {
            exporter = Some(value.trim().to_owned());
        }
    }
    Some((size?, exporter?))
}

fn validate_dmabuf(fds: Vec<OwnedFd>, add: &BufferAdd) -> Result<(Buffer, HandleFacts), &'static str> {
    if fds.len() != add.plane_count as usize {
        return Err("handle_count");
    }
    let mut keys: Vec<HandleKey> = Vec::new();
    let mut bytes = 0u64;
    let mut cpu_readable = add.modifier == MODIFIER_LINEAR;
    for (index, fd) in fds.iter().enumerate() {
        let raw = fd.as_raw_fd();
        // fdinfo first (FUSE-safe, see validate_shm), then the filesystem magic.
        let (size, exporter) = dmabuf_fdinfo(raw).ok_or("not_dmabuf")?;
        if fs_magic(raw).map_err(|_| "not_dmabuf")? != DMA_BUF_MAGIC {
            return Err("not_dmabuf");
        }
        if size == 0 {
            return Err("bad_dmabuf_size");
        }
        let plane = add.planes[index];
        let end = plane.offset as u64 + plane.stride as u64 * add.height as u64;
        if end > size || (add.plane_count == 1 && add.total_bytes > size) {
            return Err("handle_too_small");
        }
        let info = stat(raw).map_err(|_| "not_dmabuf")?;
        let key = HandleKey(info.st_dev, info.st_ino);
        if !keys.contains(&key) {
            keys.push(key);
            bytes += size;
        }
        // Only udmabuf (memfd pages) is CPU-mapped: other exporters' mmap can fault into
        // device memory, and their CPU access needs DMA_BUF_IOCTL_SYNC, which blocks.
        cpu_readable &= exporter == "udmabuf";
    }
    if keys.is_empty() {
        return Err("handle_count");
    }
    let mut more_keys = [None; wire::MAX_PLANES - 1];
    for (slot, key) in more_keys.iter_mut().zip(keys.iter().skip(1)) {
        *slot = Some(*key);
    }
    let facts = HandleFacts { key: keys[0], more_keys, bytes, descriptors: fds.len() as u32 };
    // GPU-only exporters are imported through EGL/Vulkan by the compositor (not exercised
    // here: no render node access).
    let mapping = if cpu_readable { ReadMapping::new(fds[0].as_raw_fd(), add.total_bytes as usize).ok() } else { None };
    Ok((Buffer { fds, mapping, storage: Storage::DmaBuf }, facts))
}

/// Validates an acquire/release fence: a `sync_file`. Returns its status (1 signaled,
/// 0 active, < 0 error).
pub fn validate_fence(fd: &OwnedFd) -> Result<i32, &'static str> {
    let raw = fd.as_raw_fd();
    // The anon-inode name first: no filesystem can produce a path without a leading
    // '/', so this rejects FUSE files before fstatfs or ioctl could reach their daemon.
    if link_name(raw) != "anon_inode:sync_file" {
        return Err("not_a_fence");
    }
    if fs_magic(raw).map_err(|_| "not_a_fence")? != ANON_INODE_FS_MAGIC {
        return Err("not_a_fence");
    }
    let mut info: SyncFileInfo = unsafe { zeroed() };
    if unsafe { libc::ioctl(raw, SYNC_IOC_FILE_INFO, &mut info) } != 0 {
        return Err("not_a_fence");
    }
    if info.status < 0 {
        return Err("fence_error");
    }
    Ok(info.status)
}

/// Non-blocking: has this fence (sync_file) signalled? An error status counts as
/// signalled-with-error and is reported as `Err`.
pub fn fence_signalled(fd: &OwnedFd) -> Result<bool, &'static str> {
    let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    if ready < 0 {
        return Err("fence_poll_failed");
    }
    if poll.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
        return Err("fence_error");
    }
    Ok(ready == 1 && poll.revents & libc::POLLIN != 0)
}

/// Waits at most `timeout_ms` for a fence. For hosts and tests only: the shell polls
/// fences in its receive loop instead (see the module comment).
pub fn fence_wait(fd: &OwnedFd, timeout_ms: i32) -> bool {
    let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut poll, 1, timeout_ms) == 1 && poll.revents & libc::POLLIN != 0 }
}

/// The writes queued on a dma-buf so far, as a sync_file (DMA_BUF_IOCTL_EXPORT_SYNC_FILE
/// with DMA_BUF_SYNC_READ: what a reader must wait for). Collecting the fences never
/// waits. Needs Linux 6.0; older kernels fail the frame (the shell then cannot prove the
/// pixels are written).
pub fn pending_writes(dmabuf: &OwnedFd) -> io::Result<OwnedFd> {
    export_sync_file(dmabuf, false)
}

// ---------------------------------------------------------------------------------------
// Producer helpers (fake engine host)

pub fn memfd(name: &str, size: usize, seals: libc::c_int) -> io::Result<OwnedFd> {
    let c_name = CString::new(name).unwrap();
    let fd = check(unsafe { libc::memfd_create(c_name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) })?;
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    check(unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) })?;
    if seals != 0 {
        check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) })?;
    }
    Ok(fd)
}

/// A dma-buf over a memfd's pages (`/dev/udmabuf`). The memfd must be sealed against
/// shrinking and not against writes; `size` page-aligned.
pub fn udmabuf(memfd: &OwnedFd, size: usize) -> io::Result<OwnedFd> {
    let path = CString::new("/dev/udmabuf").unwrap();
    let device = check(unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) })?;
    let device = unsafe { OwnedFd::from_raw_fd(device) };
    let request =
        UdmabufCreate { memfd: memfd.as_raw_fd() as u32, flags: UDMABUF_FLAGS_CLOEXEC, offset: 0, size: size as u64 };
    let fd = check(unsafe { libc::ioctl(device.as_raw_fd(), UDMABUF_CREATE, &request) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A sync_file of the dma-buf's current fences (a signalled stub when it has none):
/// `write` false = the writers (what a reader waits for), true = readers and writers.
pub fn export_sync_file(dmabuf: &OwnedFd, write: bool) -> io::Result<OwnedFd> {
    let mut request = DmaBufExportSyncFile {
        flags: if write { DMA_BUF_SYNC_WRITE as u32 } else { DMA_BUF_SYNC_READ as u32 },
        fd: -1,
    };
    check(unsafe { libc::ioctl(dmabuf.as_raw_fd(), DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut request) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(request.fd) })
}

/// DMA_BUF_IOCTL_SYNC: producer side only (it waits on the buffer's fences without a
/// timeout, so the shell never calls it).
pub fn dmabuf_sync(fd: RawFd, flags: u64) -> io::Result<()> {
    check(unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC, &flags) }).map(|_| ())
}

pub fn pidfd_open(pid: u32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Duplicates `fd` to a CLOEXEC descriptor >= 10 and closes the original: the host's
/// first action, so engine helpers never inherit the channel.
pub fn adopt_inherited(fd: RawFd) -> io::Result<OwnedFd> {
    let copy = check(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) })?;
    unsafe { libc::close(fd) };
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}
