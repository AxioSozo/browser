//! The only module of `native-engine` with `unsafe` code: thin wrappers around the platform
//! calls that `std` does not offer. Each function states its contract; nothing here holds
//! state or makes a policy decision.
//!
//! - [`spawn`]: `posix_spawn` with a built argv and environment, `/dev/null` on 0 and 1, an
//!   optional log on 2, the channels on 3, 4, ..., and **no other descriptor**: macOS
//!   closes everything else with `POSIX_SPAWN_CLOEXEC_DEFAULT`, Linux with
//!   `posix_spawn_file_actions_addclosefrom_np`. Default signal dispositions, an empty
//!   signal mask, and a process group of its own.
//! - [`wait_exit_keep`], [`reap`]: wait for a child's exit **without** reaping it
//!   (`waitid(WNOWAIT)`; macOS sleeps in `kqueue` `NOTE_EXIT` first, because its `waitid`
//!   also returns for a stop), then reap it. While a child is a zombie its pid and its
//!   process group cannot be reused, so a signal sent before the reap never reaches a
//!   stranger.
//! - [`signal`], [`signal_group`]: `kill` and `killpg`.
//! - Linux, the host's cgroup ([`crate::cgroup`]): [`spawn`] places the child in a cgroup
//!   given as a directory descriptor (`posix_spawnattr_setcgroup_np`, glibc 2.41+, which is
//!   `clone3(CLONE_INTO_CGROUP)`: the child is in it before its first instruction);
//!   [`wait_changed`] sleeps until a kernfs file such as `cgroup.events` changes (`poll`,
//!   `POLLPRI`); [`landlock_abi`] and [`landlock_restrict_thread`] confine the calling
//!   thread (and what it spawns) to a Landlock ruleset; [`pidfd_open`] and [`pidfd_signal`]
//!   signal a process that cannot have been replaced by another with the same pid.
//! - macOS: [`child_pids`] and [`proc_info`] (`libproc`), and [`ProcQueue`] (`kqueue`
//!   `EVFILT_PROC` with `NOTE_FORK | NOTE_EXIT`, and `EVFILT_USER` to wake its reader) for
//!   the tree under a host.
//! - [`take_inherited_channel`]: for a host: move the inherited channel at fd 3 to a
//!   close-on-exec descriptor and close 3, so the engine's own helpers never inherit it.
//! - [`sandbox_check`] (macOS): the kernel's sandbox answer about a pid, from the private
//!   `sandbox_check` looked up by name (no public header declares it).

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::ptr;

/// Descriptors at or above this number are used to stage the child's descriptors, so that
/// no `dup2` of the file actions can clobber another one's source.
const STAGE_FROM: RawFd = 16;

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

/// `fcntl(fd, F_DUPFD_CLOEXEC, STAGE_FROM)`.
fn dup_high(fd: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    // SAFETY: fcntl on a descriptor the caller borrows; the result is a new descriptor this
    // function owns from here on (or -1).
    let new = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, STAGE_FROM) };
    if new < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `new` is a fresh descriptor returned by fcntl and owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

/// What [`spawn`] starts.
pub struct SpawnRequest<'a> {
    /// Absolute path of the executable (no PATH search).
    pub program: &'a CStr,
    /// argv, including argv[0].
    pub argv: &'a [CString],
    /// The complete environment as `NAME=value`.
    pub envp: &'a [CString],
    /// `/dev/null`, opened by the caller (read and write).
    pub null: BorrowedFd<'a>,
    /// The child's stderr, or `None` for `/dev/null`.
    pub stderr: Option<BorrowedFd<'a>>,
    /// The channels, placed at descriptors 3, 4, ... in order.
    pub channels: &'a [BorrowedFd<'a>],
    /// Linux: the cgroup (an open directory of cgroup2) the child starts in.
    #[cfg(target_os = "linux")]
    pub cgroup: Option<BorrowedFd<'a>>,
}

/// glibc's `POSIX_SPAWN_SETCGROUP` (spawn.h, 2.41).
#[cfg(target_os = "linux")]
const POSIX_SPAWN_SETCGROUP: libc::c_int = 0x100;

#[cfg(target_os = "linux")]
type SetCgroup = unsafe extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int;

/// glibc's `posix_spawnattr_setcgroup_np`, looked up by name (older glibc has none, and the
/// `libc` crate does not declare it).
#[cfg(target_os = "linux")]
fn setcgroup_np() -> Option<SetCgroup> {
    // SAFETY: dlsym with the process-wide default handle and a NUL-terminated name.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"posix_spawnattr_setcgroup_np".as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    // SAFETY: glibc declares `int posix_spawnattr_setcgroup_np(posix_spawnattr_t *, int)`.
    Some(unsafe { std::mem::transmute::<*mut libc::c_void, SetCgroup>(symbol) })
}

/// Whether [`spawn`] can start a child in a cgroup (glibc 2.41 or later).
#[cfg(target_os = "linux")]
pub fn spawn_into_cgroup_supported() -> bool {
    setcgroup_np().is_some()
}

struct FileActions(libc::posix_spawn_file_actions_t);
impl Drop for FileActions {
    fn drop(&mut self) {
        // SAFETY: initialised by posix_spawn_file_actions_init in `spawn`.
        unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
    }
}
struct Attributes(libc::posix_spawnattr_t);
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: initialised by posix_spawnattr_init in `spawn`.
        unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
    }
}

/// Starts `request.program`. Returns the child's pid, which is the caller's to wait for
/// with [`wait_exit_keep`] and [`reap`].
pub fn spawn(request: &SpawnRequest<'_>) -> io::Result<libc::pid_t> {
    // Stage every descriptor the child gets above any target number first.
    let null = dup_high(request.null)?;
    let stderr = match request.stderr {
        Some(fd) => dup_high(fd)?,
        None => dup_high(request.null)?,
    };
    let channels: Vec<OwnedFd> = request.channels.iter().map(|fd| dup_high(*fd)).collect::<io::Result<_>>()?;

    let mut argv: Vec<*mut libc::c_char> = request.argv.iter().map(|a| a.as_ptr() as *mut libc::c_char).collect();
    argv.push(ptr::null_mut());
    let mut envp: Vec<*mut libc::c_char> = request.envp.iter().map(|e| e.as_ptr() as *mut libc::c_char).collect();
    envp.push(ptr::null_mut());

    // SAFETY: zeroed storage handed to the matching init call, destroyed by the guard.
    let mut actions = FileActions(unsafe { std::mem::zeroed() });
    check(unsafe { libc::posix_spawn_file_actions_init(&mut actions.0) })?;
    // SAFETY (all file actions below): `actions` is initialised; the descriptors are owned
    // by this function and stay open until posix_spawn returns.
    unsafe {
        check(libc::posix_spawn_file_actions_adddup2(&mut actions.0, null.as_raw_fd(), 0))?;
        check(libc::posix_spawn_file_actions_adddup2(&mut actions.0, null.as_raw_fd(), 1))?;
        check(libc::posix_spawn_file_actions_adddup2(&mut actions.0, stderr.as_raw_fd(), 2))?;
        for (index, channel) in channels.iter().enumerate() {
            check(libc::posix_spawn_file_actions_adddup2(&mut actions.0, channel.as_raw_fd(), 3 + index as RawFd))?;
        }
        #[cfg(target_os = "linux")]
        check(libc::posix_spawn_file_actions_addclosefrom_np(&mut actions.0, 3 + channels.len() as RawFd))?;
    }

    // SAFETY: as above, for the attributes.
    let mut attributes = Attributes(unsafe { std::mem::zeroed() });
    check(unsafe { libc::posix_spawnattr_init(&mut attributes.0) })?;
    #[allow(unused_mut)]
    let mut flags = libc::POSIX_SPAWN_SETSIGDEF | libc::POSIX_SPAWN_SETSIGMASK | libc::POSIX_SPAWN_SETPGROUP;
    #[cfg(target_os = "macos")]
    {
        flags |= libc::POSIX_SPAWN_CLOEXEC_DEFAULT;
    }
    #[cfg(target_os = "linux")]
    if let Some(cgroup) = request.cgroup {
        let set = setcgroup_np()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no posix_spawnattr_setcgroup_np"))?;
        // SAFETY: initialised attributes; the descriptor is borrowed for the whole spawn.
        check(unsafe { set(&mut attributes.0, cgroup.as_raw_fd()) })?;
        flags |= POSIX_SPAWN_SETCGROUP;
    }
    // SAFETY: initialised attributes and signal sets on this stack frame.
    unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::sigemptyset(&mut none);
        check(libc::posix_spawnattr_setsigdefault(&mut attributes.0, &all))?;
        check(libc::posix_spawnattr_setsigmask(&mut attributes.0, &none))?;
        check(libc::posix_spawnattr_setpgroup(&mut attributes.0, 0))?;
        check(libc::posix_spawnattr_setflags(&mut attributes.0, flags as libc::c_short))?;
    }

    let mut pid: libc::pid_t = 0;
    // SAFETY: every pointer is valid for the call: the program and the argv/envp strings are
    // borrowed from the request, both arrays are NULL-terminated, and actions and attributes
    // are initialised.
    check(unsafe {
        libc::posix_spawn(&mut pid, request.program.as_ptr(), &actions.0, &attributes.0, argv.as_ptr(), envp.as_ptr())
    })?;
    drop((null, stderr, channels));
    Ok(pid)
}

/// Blocks until child `pid` has exited, and leaves it a zombie (not reaped). Retries on
/// `EINTR`. An error means the pid is not a child of this process (or was reaped by
/// someone else). Never wakes while the child is merely stopped.
#[cfg(not(target_os = "macos"))]
pub fn wait_exit_keep(pid: libc::pid_t) -> io::Result<()> {
    loop {
        // SAFETY: a zeroed siginfo_t the kernel fills in.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid with a valid out-pointer. Without WSTOPPED Linux reports exits only.
        let rc = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if rc == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

/// Whether child `pid` has exited (it stays a zombie), without blocking. macOS's `waitid`
/// also reports a stop (and, with `WNOWAIT`, the same stop every time): only an exit counts.
#[cfg(target_os = "macos")]
pub(crate) fn exited_keep(pid: libc::pid_t) -> io::Result<bool> {
    loop {
        // SAFETY: a zeroed siginfo_t the kernel fills in.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid with a valid out-pointer.
        let rc = unsafe {
            libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT | libc::WNOHANG)
        };
        if rc == 0 {
            return Ok(
                info.si_pid == pid && matches!(info.si_code, libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED)
            );
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

/// macOS: sleeps in `kevent` until `pid` exits (`NOTE_EXIT`), so a stopped child costs
/// nothing (a `waitid` loop would return the stop at once, every time).
#[cfg(target_os = "macos")]
pub fn wait_exit_keep(pid: libc::pid_t) -> io::Result<()> {
    let queue = ProcQueue::new()?;
    // Once NOTE_EXIT came (or the watch failed because the child is exiting already), the
    // child becomes a zombie within moments; until `waitid` says so, it is asked again
    // every millisecond. The watch reports the exit only once.
    let mut exiting = queue.watch_with(pid, libc::NOTE_EXIT).is_err();
    loop {
        // After the watch is in place, so an exit between the two is not missed.
        if exited_keep(pid)? {
            return Ok(());
        }
        if exiting {
            std::thread::sleep(std::time::Duration::from_millis(1));
        } else {
            exiting = queue.wait()?.contains(&ProcEvent::Exit(pid));
        }
    }
}

/// Reaps child `pid` if it has exited. Returns its raw wait status, or `None` if it is
/// still running.
pub fn reap(pid: libc::pid_t) -> io::Result<Option<libc::c_int>> {
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: waitpid with a valid out-pointer.
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc == pid {
            return Ok(Some(status));
        }
        if rc == 0 {
            return Ok(None);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

/// `kill(pid, signal)`. The caller guarantees that `pid` is its own child and not yet
/// reaped (see [`wait_exit_keep`]).
pub fn signal(pid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: kill has no memory effects.
    if unsafe { libc::kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `killpg(group, signal)`. The caller guarantees that the group's leader is its own child
/// and not yet reaped, so the group id names that group.
pub fn signal_group(group: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: killpg has no memory effects.
    if unsafe { libc::killpg(group, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Submit a context-free job to the system's default concurrent queue.
/// The function and any state it accesses must outlive the supervisor.
#[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
pub(crate) fn dispatch_once_async(job: extern "C" fn(*mut libc::c_void)) -> bool {
    extern "C" {
        fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut libc::c_void;
        fn dispatch_async_f(queue: *mut libc::c_void, context: *mut libc::c_void,
                            work: extern "C" fn(*mut libc::c_void));
    }
    // SAFETY: DISPATCH_QUEUE_PRIORITY_DEFAULT and no flags. The queue
    // belongs to libdispatch. The callback has static lifetime, receives
    // no object pointer, and cannot borrow from this stack.
    unsafe {
        let queue = dispatch_get_global_queue(0, 0);
        if queue.is_null() {
            return false;
        }
        dispatch_async_f(queue, ptr::null_mut(), job);
    }
    true
}

/// Wait for input on any of the borrowed sockets. Only a wake on the
/// first one asks the caller to read it. Other wakes, expiry and EINTR
/// return to the caller's normal checks. No input is consumed here.
#[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
pub(crate) fn wait_first_or_other<'a>(
    first: BorrowedFd<'a>,
    others: impl Iterator<Item = BorrowedFd<'a>>,
    timeout: std::time::Duration,
) -> io::Result<bool> {
    let mut entries: Vec<_> = std::iter::once(first).chain(others)
        .map(|fd| libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 })
        .collect();
    let count = libc::nfds_t::try_from(entries.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: count is the initialized array length. The sockets remain
    // borrowed until poll returns, and only this thread owns the array.
    let rc = unsafe { libc::poll(entries.as_mut_ptr(), count, ms) };
    if rc < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(error) };
    }
    if entries.iter().any(|entry| entry.revents & libc::POLLNVAL != 0) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(entries[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0)
}

/// Waits until the kernfs file open at `fd` changes or `timeout` passes (`poll` for
/// `POLLPRI`, which kernfs raises when a file such as `cgroup.events` changes after it was
/// last read). Returns whether it changed.
#[cfg(target_os = "linux")]
pub fn wait_changed(fd: BorrowedFd<'_>, timeout: std::time::Duration) -> io::Result<bool> {
    let mut entry = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLPRI, revents: 0 };
    let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    loop {
        // SAFETY: one valid pollfd.
        let rc = unsafe { libc::poll(&mut entry, 1, ms) };
        if rc >= 0 {
            return Ok(rc > 0);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

/// Linux: the Landlock ABI version the kernel offers (`landlock_create_ruleset` with
/// `LANDLOCK_CREATE_RULESET_VERSION`), or why there is none.
#[cfg(target_os = "linux")]
pub fn landlock_abi() -> io::Result<i32> {
    const VERSION: libc::c_uint = 1;
    // SAFETY: no attribute pointer and size 0, as the version query requires.
    let rc = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, ptr::null::<u8>(), 0usize, VERSION) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(rc as i32)
}

/// Linux: restricts the **calling thread** (and every process it starts from now on, which
/// cannot undo it) to a Landlock ruleset that handles the `handled` file-system accesses
/// and allows them only beneath the directories (or on the files) in `allow`. Sets
/// `no_new_privs` on the thread first, as an unprivileged Landlock needs. Call it on a
/// thread made for the purpose: it cannot be lifted.
#[cfg(target_os = "linux")]
pub fn landlock_restrict_thread(handled: u64, allow: &[(BorrowedFd<'_>, u64)]) -> io::Result<()> {
    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }
    #[repr(C, packed)]
    struct PathBeneath {
        allowed_access: u64,
        parent_fd: i32,
    }
    const RULE_PATH_BENEATH: libc::c_int = 1;
    let attr = RulesetAttr { handled_access_fs: handled };
    // SAFETY: a valid attribute struct of the given size.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>(),
            0 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor owned by nobody else.
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
    for (dir, access) in allow {
        let rule = PathBeneath { allowed_access: *access, parent_fd: dir.as_raw_fd() };
        // SAFETY: a valid rule struct; the descriptors are borrowed for the call.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                RULE_PATH_BENEATH,
                &rule as *const PathBeneath,
                0 as libc::c_uint,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: prctl with integer arguments only; affects the calling thread.
    if unsafe {
        libc::prctl(
            libc::PR_SET_NO_NEW_PRIVS,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid ruleset descriptor; restricts the calling thread only.
    if unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0 as libc::c_uint) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Linux: makes the calling process a child subreaper (`PR_SET_CHILD_SUBREAPER`): an orphan
/// among its descendants becomes its child, not init's. Kept across `execve`.
#[cfg(target_os = "linux")]
pub fn set_child_subreaper() -> io::Result<()> {
    // SAFETY: prctl with integer arguments only.
    if unsafe {
        libc::prctl(
            libc::PR_SET_CHILD_SUBREAPER,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Linux: reaps `pid` if it is an exited child of this process (`waitid(P_PID, WEXITED |
/// WNOHANG)`). For a process this one adopted as a subreaper and has seen exit.
#[cfg(target_os = "linux")]
pub fn reap_adopted(pid: libc::pid_t) -> bool {
    // SAFETY: a zeroed siginfo_t the kernel fills in.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: waitid with a valid out-pointer.
    let rc = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG) };
    // SAFETY: si_pid is valid for a CLD_* siginfo filled by waitid.
    rc == 0 && unsafe { info.si_pid() } == pid
}

/// Linux: a descriptor naming process `pid` (`pidfd_open`): it keeps naming that process
/// even once its pid is reused.
#[cfg(target_os = "linux")]
pub fn pidfd_open(pid: libc::pid_t) -> io::Result<OwnedFd> {
    // SAFETY: integer arguments only.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor owned by nobody else (pidfds are close-on-exec).
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Linux: `signal` to the process `pidfd` names (`pidfd_send_signal`).
#[cfg(target_os = "linux")]
pub fn pidfd_signal(pidfd: BorrowedFd<'_>, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: a valid descriptor, no siginfo.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal,
            ptr::null::<libc::siginfo_t>(),
            0 as libc::c_uint,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// macOS: the pids whose parent is `pid` (`proc_listchildpids`).
#[cfg(target_os = "macos")]
pub fn child_pids(pid: libc::pid_t) -> Vec<libc::pid_t> {
    let mut buffer: Vec<libc::pid_t> = vec![0; 256];
    loop {
        let bytes = (buffer.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: the buffer holds `bytes` bytes.
        let n = unsafe { libc::proc_listchildpids(pid, buffer.as_mut_ptr().cast(), bytes) };
        if n <= 0 {
            return Vec::new();
        }
        // libproc returns a count of pids here (not bytes, unlike proc_listallpids).
        let n = n as usize;
        if n < buffer.len() {
            buffer.truncate(n);
            return buffer.into_iter().filter(|p| *p > 0).collect();
        }
        if buffer.len() >= 65_536 {
            return buffer;
        }
        buffer.resize(buffer.len() * 4, 0);
    }
}

/// macOS: what [`proc_info`] tells about a process.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug)]
pub struct ProcInfo {
    pub ppid: libc::pid_t,
    pub uid: u32,
    pub zombie: bool,
    pub stopped: bool,
    /// Start time, microseconds since the epoch.
    pub start_us: u64,
    /// The process's unique id (`p_uniqueid`): never reused, kept across `exec`.
    pub unique: u64,
    /// The kernel's version of this pid (`p_idversion`): a later process with the same pid
    /// has another, and so does this one after each `exec`.
    pub version: i32,
    /// The version the process that forked it had at the fork (`p_orig_ppidversion`),
    /// kept when it is handed to launchd because that parent exited.
    pub parent_version: i32,
}

/// macOS: [`ProcInfo`] of `pid` (`proc_pidinfo` `PROC_PIDT_BSDINFOWITHUNIQID`, whose second
/// half `proc_uniqidentifierinfo` is in xnu's `sys/proc_info.h` but not in the SDK's).
#[cfg(target_os = "macos")]
pub fn proc_info(pid: libc::pid_t) -> Option<ProcInfo> {
    #[repr(C)]
    struct Unique {
        uuid: [u8; 16],
        unique_id: u64,
        parent_unique_id: u64,
        id_version: i32,
        orig_ppid_version: i32,
        reserved: [u64; 2],
    }
    #[repr(C)]
    struct WithUnique {
        bsd: libc::proc_bsdinfo,
        unique: Unique,
    }
    const PROC_PIDT_BSDINFOWITHUNIQID: libc::c_int = 18;
    // SAFETY: a zeroed struct the kernel fills in.
    let mut info: WithUnique = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<WithUnique>() as libc::c_int;
    // SAFETY: the out-pointer holds `size` bytes.
    let n =
        unsafe { libc::proc_pidinfo(pid, PROC_PIDT_BSDINFOWITHUNIQID, 0, (&mut info as *mut WithUnique).cast(), size) };
    if n != size {
        return None;
    }
    const SZOMB: u32 = 5;
    Some(ProcInfo {
        ppid: info.bsd.pbi_ppid as libc::pid_t,
        uid: info.bsd.pbi_uid,
        zombie: info.bsd.pbi_status == SZOMB,
        stopped: info.bsd.pbi_status == libc::SSTOP,
        start_us: info.bsd.pbi_start_tvsec * 1_000_000 + info.bsd.pbi_start_tvusec,
        unique: info.unique.unique_id,
        version: info.unique.id_version,
        parent_version: info.unique.orig_ppid_version,
    })
}

/// macOS: what a [`ProcQueue`] reports.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcEvent {
    Fork(libc::pid_t),
    Exec(libc::pid_t),
    Exit(libc::pid_t),
    /// [`ProcQueue::trigger`] was called.
    Woken,
}

/// macOS: a kqueue that reports the forks, `exec`s and exits of the processes it watches, and that
/// another thread can wake ([`ProcQueue::trigger`]).
#[cfg(target_os = "macos")]
pub struct ProcQueue(OwnedFd);

#[cfg(target_os = "macos")]
impl ProcQueue {
    pub fn new() -> io::Result<ProcQueue> {
        // SAFETY: kqueue has no memory effects.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor owned by nobody else; FD_CLOEXEC on it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        let queue = ProcQueue(fd);
        queue.change(0, libc::EVFILT_USER, libc::EV_ADD | libc::EV_CLEAR, 0)?;
        Ok(queue)
    }

    fn change(&self, ident: usize, filter: i16, flags: u16, fflags: u32) -> io::Result<()> {
        let change = libc::kevent { ident, filter, flags, fflags, data: 0, udata: ptr::null_mut() };
        // SAFETY: one change, no events out.
        let rc = unsafe { libc::kevent(self.0.as_raw_fd(), &change, 1, ptr::null_mut(), 0, ptr::null()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Reports `pid`'s forks, `exec`s and its exit from now on. Fails for a process that
    /// is gone.
    pub fn watch(&self, pid: libc::pid_t) -> io::Result<()> {
        self.watch_with(pid, libc::NOTE_FORK | libc::NOTE_EXEC | libc::NOTE_EXIT)
    }

    /// Reports the `notes` (`NOTE_FORK`, `NOTE_EXEC`, `NOTE_EXIT`) of `pid` from now on.
    pub fn watch_with(&self, pid: libc::pid_t, notes: u32) -> io::Result<()> {
        self.change(pid as usize, libc::EVFILT_PROC, libc::EV_ADD | libc::EV_CLEAR, notes)
    }

    /// Wakes a thread in [`ProcQueue::wait`] (it gets [`ProcEvent::Woken`]).
    pub fn trigger(&self) -> io::Result<()> {
        self.change(0, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER)
    }

    /// Blocks until a watched process forks, `exec`s or exits, or [`ProcQueue::trigger`] (no
    /// timeout).
    pub fn wait(&self) -> io::Result<Vec<ProcEvent>> {
        self.read_events(None)
    }

    /// Read pending events for a child already observed with WNOWAIT.
    #[cfg(all(any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
    pub(crate) fn pending(&self) -> io::Result<Vec<ProcEvent>> {
        self.read_events(Some(&libc::timespec { tv_sec: 0, tv_nsec: 0 }))
    }

    fn read_events(&self, timeout: Option<&libc::timespec>) -> io::Result<Vec<ProcEvent>> {
        // SAFETY: zeroed kevent structs the kernel fills in.
        let mut events: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: room for 64 events; valid borrowed timeout or NULL to block.
            let n = unsafe {
                libc::kevent(
                    self.0.as_raw_fd(),
                    ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    timeout.map_or(ptr::null(), ptr::from_ref),
                )
            };
            if n >= 0 {
                let mut out = Vec::new();
                for e in &events[..n as usize] {
                    if e.filter == libc::EVFILT_USER {
                        out.push(ProcEvent::Woken);
                        continue;
                    }
                    let pid = e.ident as libc::pid_t;
                    if e.fflags & libc::NOTE_EXEC != 0 {
                        out.push(ProcEvent::Exec(pid));
                    }
                    if e.fflags & libc::NOTE_FORK != 0 {
                        out.push(ProcEvent::Fork(pid));
                    }
                    if e.fflags & libc::NOTE_EXIT != 0 {
                        out.push(ProcEvent::Exit(pid));
                    }
                }
                return Ok(out);
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(error);
            }
        }
    }
}

/// `geteuid()`.
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// For an engine host: takes the channel the shell placed at `fd` (normally 3), moves it to
/// a close-on-exec descriptor and closes `fd`, so helpers the engine starts never inherit
/// it. Fails if `fd` is not a socket. Call once, before any other thread runs.
pub fn take_inherited_channel(fd: RawFd) -> io::Result<UnixStream> {
    // SAFETY: fstat with a valid out-pointer.
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut info) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if info.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the inherited channel is not a socket"));
    }
    // SAFETY: the descriptor is open (fstat succeeded); the duplicate is owned below.
    let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, STAGE_FROM) };
    if new < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: closing the inherited descriptor, which nothing else in this process owns.
    unsafe { libc::close(fd) };
    // SAFETY: `new` is a fresh socket descriptor owned by nobody else.
    Ok(unsafe { UnixStream::from_raw_fd(new) })
}

/// The macOS kernel's sandbox answer about `pid`: `sandbox_check(pid, operation, filter,
/// path)` as an int (`1` refused / sandboxed, `0` allowed, `-1` unknown), or `None` when
/// the system has no `sandbox_check` symbol. `operation = None` asks whether the process
/// has a sandbox profile at all.
#[cfg(target_os = "macos")]
pub fn sandbox_check(pid: libc::pid_t, operation: Option<&CStr>, path: Option<&CStr>) -> Option<libc::c_int> {
    type Check = unsafe extern "C" fn(libc::pid_t, *const libc::c_char, libc::c_int, ...) -> libc::c_int;
    const FILTER_PATH: libc::c_int = 1;
    const NO_REPORT: libc::c_int = 0x4000_0000;
    let name = c"sandbox_check";
    // SAFETY: dlsym with the process-wide default handle and a NUL-terminated name.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    // SAFETY: libsystem_sandbox's `sandbox_check` has this C-variadic signature.
    let check: Check = unsafe { std::mem::transmute::<*mut libc::c_void, Check>(symbol) };
    // SAFETY: the operation and path pointers are NUL-terminated strings borrowed for the call.
    Some(unsafe {
        match (operation, path) {
            (None, _) => check(pid, ptr::null(), 0),
            (Some(operation), Some(path)) => check(pid, operation.as_ptr(), FILTER_PATH | NO_REPORT, path.as_ptr()),
            (Some(operation), None) => check(pid, operation.as_ptr(), NO_REPORT),
        }
    })
}
