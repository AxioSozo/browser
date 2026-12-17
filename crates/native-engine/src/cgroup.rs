//! Linux: each host in a cgroup of its own (cgroup v2), the boundary of its process tree.
//!
//! The supervisor creates `<its own cgroup>/axio-host-s<shell token>-<n>` and starts the host
//! in it: glibc 2.41+ spawns it there (`clone3(CLONE_INTO_CGROUP)` through
//! `posix_spawnattr_setcgroup_np`), older glibc leaves it to the launcher
//! ([`crate::launch`]), which moves itself in before anything else runs. Either way the host
//! is in it before its first instruction and everything it starts is born in it. `setsid`, a
//! double fork, a host killed by its own child, a process that keeps changing its pid: none
//! of them leaves the cgroup. Nothing watches the tree while the host lives, so an idle host
//! costs the shell nothing (T5).
//!
//! To end the tree the supervisor writes `cgroup.kill` (the kernel kills every member, in
//! nested cgroups too, also one forked during the kill) and the exit watcher waits until
//! `cgroup.events` says `populated 0` (`poll` for `POLLPRI`, no timer). Only then is the
//! host reaped, so a reaped host has zero processes left (T3). If the cgroup does not empty
//! within [`crate::process::TREE_WAIT`] the host is reaped all the same, and the reap says
//! what was left. `cgroup.kill` and `cgroup.events` are opened when the cgroup is made,
//! before the host exists: a member that takes the write bit off `cgroup.kill` changes
//! nothing, because permissions are checked at open. A kill that fails anyway is reported,
//! never dropped. After the reap the cgroup is removed, cgroups a member made inside it
//! first (bottom-up), each made listable again first (a member may `chmod 000` them).
//!
//! What it needs: cgroup2 mounted at `/sys/fs/cgroup`, Linux 5.14 (`cgroup.kill`), and a
//! cgroup of the shell's that the user may write: a desktop session's
//! `user@UID.service/app.slice/…` scope, or `systemd-run --user --scope -p Delegate=yes`. A
//! login over ssh puts the shell in `session-N.scope`, which root owns; then
//! [`Cgroups::detect`] says why, and the supervisor falls back ([`crate::process`];
//! development and tests) or, with `TreePolicy::RequireCgroup`, refuses to start hosts. Once
//! a shell has cgroups it never falls back: a host whose cgroup cannot be made is refused.
//! Before each host the shell's own cgroup is made writable for its owner again if a member
//! took the bit off ([`HostCgroup::repaired`] says so).
//!
//! **Moving out.** The host's cgroup and the shell's are both the user's, so without more a
//! member can write its pid to another cgroup's `cgroup.procs`, or ask the user's systemd to
//! move it. The answer is the launcher's namespaces ([`crate::launch`],
//! `Confine::Namespaces`): the kernel refuses every move out of the host's cgroup and
//! systemd cannot be reached. Without them:
//!
//! - **Landlock** ([`spawn_confined`], `Confine::Landlock`): the host is started from a
//!   thread restricted to a Landlock ruleset that refuses every write under
//!   `/sys/fs/cgroup` and allows the same writes everywhere else. It refuses the move and
//!   `mkdir` in the host's own cgroup, not `chmod` and not a request to systemd. **It also
//!   refuses `mount(2)` to the whole tree** (bubblewrap, so WPE, cannot start).
//! - **Detection**: at each host end the shell's own `cgroup.procs` is read, and a process
//!   in it whose environment holds this host's tree mark is reported with the end. A move to
//!   any other cgroup of the user is not seen.
//!
//! [`Cgroups::detect`] also sweeps host cgroups that a shell left behind when it was killed:
//! each shell holds a lock on a file named by its token for its life, and names its host
//! cgroups after that file's device and inode. Only cgroups whose shell is provably gone are
//! swept (their processes killed, the cgroups removed): see [`Cgroups::sweep`]. A host in
//! namespaces cannot see the lock directory; one under Landlock (development) can replace or
//! remove a lock file, and the identity in the names tells.

use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::sys;

const ROOT: &str = "/sys/fs/cgroup";
const PREFIX: &str = "axio-host-";

/// The shell's own cgroup, where host cgroups are made.
#[derive(Debug)]
pub struct Cgroups {
    base: PathBuf,
    /// This shell's identity in the names of its host cgroups (`axio-host-s<token>-<n>`).
    token: String,
    /// Held (`flock`) for the shell's life: a sweep may remove a shell's cgroups only once
    /// it can take that shell's lock, which proves the shell is gone, in any pid namespace.
    lock: (PathBuf, fs::File),
    /// The lock file's device and inode, in every host cgroup's name: a lock file replaced
    /// or removed by anyone is told from the shell's own.
    lock_id: (u64, u64),
    /// What the start found of dead shells and swept, or left alone and why.
    swept: Vec<String>,
}

/// Names host cgroups uniquely in this process (several supervisors may share it).
static NEXT: AtomicU64 = AtomicU64::new(0);

/// One host's cgroup, with its control files open from the start.
#[derive(Debug)]
pub struct HostCgroup {
    dir: PathBuf,
    base: PathBuf,
    /// The directory, open, for the spawn.
    handle: OwnedFd,
    kill: fs::File,
    events: fs::File,
    /// What [`Cgroups::create`] had to set back first, if anything.
    repaired: Option<String>,
}

/// The cgroup of this process, from `/proc/self/cgroup` (the cgroup2 line, `0::/path`).
fn own_cgroup() -> Result<PathBuf, String> {
    cgroup_of("self").ok_or_else(|| "no cgroup2 hierarchy (cgroup v1 only), or an unexpected cgroup path".into())
}

fn cgroup_of(pid: &str) -> Option<PathBuf> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    if path.contains("..") || !path.starts_with('/') {
        return None;
    }
    Some(Path::new(ROOT).join(path.trim_start_matches('/')))
}

fn procs(dir: &Path) -> Vec<i32> {
    fs::read_to_string(dir.join("cgroup.procs"))
        .map(|text| text.split_whitespace().filter_map(|p| p.parse().ok()).collect())
        .unwrap_or_default()
}

fn opened(path: &Path, write: bool) -> io::Result<fs::File> {
    fs::OpenOptions::new().read(!write).write(write).custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW).open(path)
}

/// How long removing one host's cgroups may take (they are empty: the kill came first).
const REMOVE_FOR: Duration = Duration::from_secs(2);

/// Removes `dir` and every cgroup under it, deepest first, however deep (the kernel bounds
/// the depth; this is bounded by [`REMOVE_FOR`]). Every one must be empty. Each directory is
/// first made listable again (`chmod` by its owner, the user: a member may have taken every
/// bit off). No recursion: a member may nest thousands.
fn remove_tree(dir: &Path) -> io::Result<()> {
    let end = Instant::now() + REMOVE_FOR;
    // Directories still to remove, each after everything under it.
    let mut stack: Vec<(PathBuf, bool)> = vec![(dir.to_path_buf(), false)];
    while let Some((at, listed)) = stack.pop() {
        if Instant::now() > end {
            return Err(io::Error::other(format!("cgroups under {} not removed within {REMOVE_FOR:?}", dir.display())));
        }
        if listed {
            fs::remove_dir(&at)?;
            continue;
        }
        fs::set_permissions(&at, fs::Permissions::from_mode(0o755))?;
        stack.push((at.clone(), true));
        for entry in fs::read_dir(&at)?.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push((entry.path(), false));
            }
        }
    }
    Ok(())
}

/// The user's runtime directory, `/run/user/UID`, if it is there and the user's. The
/// launcher covers it whole for a host in namespaces.
pub fn runtime_dir() -> Option<PathBuf> {
    let run = PathBuf::from(format!("/run/user/{}", sys::effective_uid()));
    fs::symlink_metadata(&run).is_ok_and(|m| m.is_dir() && m.uid() == sys::effective_uid()).then_some(run)
}

/// Where shells keep their lock files: `/run/user/UID/axio-native` (which no host in
/// namespaces sees), else `$XDG_RUNTIME_DIR/axio-native`, else `<temp>/axio-native-<uid>`
/// (the launcher covers those for a host: `--hide`). Shared by every shell of the user that
/// shares the file system.
pub fn lock_dir() -> io::Result<PathBuf> {
    let dir =
        match runtime_dir().or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_dir())) {
            Some(run) => run.join("axio-native"),
            None => std::env::temp_dir().join(format!("axio-native-{}", sys::effective_uid())),
        };
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != sys::effective_uid() {
        return Err(io::Error::other(format!("{} is not this user's directory", dir.display())));
    }
    Ok(dir)
}

fn random_token() -> io::Result<String> {
    let mut bytes = [0u8; 8];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The shell a host cgroup belongs to, from its name: `axio-host-s<token>-l<dev>.<ino>-<n>`
/// (the device and inode of that shell's lock file, both hexadecimal), or the older
/// `axio-host-s<token>-<n>` (no lock identity).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Owner<'a> {
    token: &'a str,
    lock: Option<(u64, u64)>,
}

fn owner_of(name: &str) -> Option<Owner<'_>> {
    let rest = name.strip_prefix(PREFIX)?.strip_prefix('s')?;
    let (token, rest) = rest.split_once('-')?;
    if token.len() != 16 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let lock = match rest.strip_prefix('l') {
        Some(id) => {
            let (id, n) = id.split_once('-')?;
            n.parse::<u64>().ok()?;
            let (dev, ino) = id.split_once('.')?;
            Some((u64::from_str_radix(dev, 16).ok()?, u64::from_str_radix(ino, 16).ok()?))
        }
        None => {
            rest.parse::<u64>().ok()?;
            None
        }
    };
    Some(Owner { token, lock })
}

/// Whether a process outside `cgroup` holds an `flock` on the file `(dev, ino)`
/// (`/proc/locks`: locks of processes this one's pid namespace can see). A member of the
/// cgroup holding it proves nothing.
fn lock_held_outside(dev: u64, ino: u64, cgroup: &Path) -> bool {
    let Ok(text) = fs::read_to_string("/proc/locks") else { return false };
    let want = format!("{:02x}:{:02x}:{ino}", libc::major(dev), libc::minor(dev));
    let inside = cgroup.strip_prefix(ROOT).map(|p| format!("/{}", p.display())).unwrap_or_default();
    text.lines().filter(|l| !l.contains("->")).any(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        // `1: FLOCK  ADVISORY  WRITE 1234 00:1a:5678 0 EOF`
        if f.get(1) != Some(&"FLOCK") || f.get(5) != Some(&want.as_str()) {
            return false;
        }
        let Some(pid) = f.get(4).and_then(|p| p.parse::<i32>().ok()).filter(|p| *p > 0) else { return false };
        let member = fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .ok()
            .and_then(|t| t.lines().find_map(|l| l.strip_prefix("0::")).map(str::to_owned))
            .is_some_and(|at| at == inside || at.starts_with(&format!("{inside}/")));
        !member
    })
}

/// Whether `text` (a `cgroup.events`) says `populated 1`.
fn says_populated(text: &str) -> bool {
    text.lines().any(|line| line.trim() == "populated 1")
}

impl Cgroups {
    /// Whether host cgroups can be made here (a test cgroup is made and removed), or why not.
    /// Sweeps host cgroups of dead shells first.
    /// `launcher`: the launcher can move a host into its cgroup where glibc cannot spawn it
    /// there.
    pub fn detect(launcher: bool) -> Result<Cgroups, String> {
        if !sys::spawn_into_cgroup_supported() && !launcher {
            return Err(
                "glibc has no posix_spawnattr_setcgroup_np (2.41 or later needed), and there is no launcher".into()
            );
        }
        let base = own_cgroup()?;
        if !base.join("cgroup.procs").exists() {
            return Err(format!("{} is not a cgroup2 directory", base.display()));
        }
        let locks = lock_dir().map_err(|e| format!("no lock directory: {e}"))?;
        let (token, lock) = loop {
            let token = random_token().map_err(|e| format!("no randomness: {e}"))?;
            let path = locks.join(format!("shell-{token}.lock"));
            let file = match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .open(&path)
            {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            };
            if let Err(e) = file.try_lock() {
                let _ = fs::remove_file(&path);
                return Err(format!("{}: {e:?}", path.display()));
            }
            break (token, (path, file));
        };
        let meta = lock.1.metadata().map_err(|e| format!("{}: {e}", lock.0.display()))?;
        let lock_id = (meta.dev(), meta.ino());
        // Dropped on an error below: its lock file goes with it.
        let mut cgroups = Cgroups { base, token, lock, lock_id, swept: Vec::new() };
        cgroups.sweep(&locks);
        let probe = cgroups.create().map_err(|e| format!("{}: {e}", cgroups.base.display()))?;
        probe.remove().map_err(|e| format!("cannot remove a cgroup: {e}"))?;
        Ok(cgroups)
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    /// The directory of the shells' lock files (the launcher hides it from hosts).
    pub fn lock_dir(&self) -> Option<&Path> {
        self.lock.0.parent()
    }

    /// What [`Cgroups::detect`] swept: one line per host cgroup of a dead shell.
    pub fn swept(&self) -> &[String] {
        &self.swept
    }

    /// Kills and removes the host cgroups of shells that are provably gone. A cgroup named
    /// `axio-host-s<token>-l<dev>.<ino>-<n>` belongs to the shell that holds an `flock` on
    /// the file `(dev, ino)`, its lock file `shell-<token>.lock`:
    ///
    /// - that file is there (same device and inode): gone if this shell can take its lock;
    /// - it is not, or another file has its name (removed or replaced, by a host of the
    ///   development policies say, or a cleaner): gone unless a process outside that cgroup
    ///   holds a lock on `(dev, ino)` (`/proc/locks`). A live shell in another pid namespace
    ///   is not seen there, so such a cgroup is swept: lock files belong to the shells.
    ///
    /// A name without a lock identity (an older shell) is left alone without its lock file.
    fn sweep(&mut self, locks: &Path) {
        let Ok(entries) = fs::read_dir(&self.base) else { return };
        let mut gone: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(PREFIX) {
                continue;
            }
            let Some(owner) = owner_of(&name) else {
                self.swept.push(format!("{name}: left alone (no shell token in the name)"));
                continue;
            };
            if owner.token == self.token {
                continue;
            }
            let dir = entry.path();
            let path = locks.join(format!("shell-{}.lock", owner.token));
            let file = fs::OpenOptions::new().write(true).custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW).open(&path);
            let same = |f: &fs::File| owner.lock.is_none_or(|id| f.metadata().is_ok_and(|m| (m.dev(), m.ino()) == id));
            let why = match (&file, owner.lock) {
                (Ok(f), _) if same(f) => {
                    if f.try_lock().is_err() {
                        continue;
                    }
                    "its shell's lock is free"
                }
                (_, Some((dev, ino))) => {
                    if lock_held_outside(dev, ino, &dir) {
                        self.swept.push(format!(
                            "{name}: left alone (its lock file is gone or replaced, but its lock is held)"
                        ));
                        continue;
                    }
                    "its lock file is gone or replaced, and no process outside it holds the lock"
                }
                (_, None) => {
                    self.swept.push(format!("{name}: left alone (its shell's lock is not here)"));
                    continue;
                }
            };
            // The dead shell's host may have taken bits off: the directories are ours.
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
            let members = procs(&dir).len();
            let kill = dir.join("cgroup.kill");
            let _ = fs::set_permissions(&kill, fs::Permissions::from_mode(0o644));
            let killed = fs::write(&kill, "1");
            let end = Instant::now() + Duration::from_secs(1);
            while fs::read_to_string(dir.join("cgroup.events")).map(|t| says_populated(&t)).unwrap_or(false)
                && Instant::now() < end
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let removed = remove_tree(&dir);
            self.swept.push(format!(
                "{name}: {members} processes, kill {}, remove {} ({why})",
                if killed.is_ok() { "ok".into() } else { format!("{killed:?}") },
                if removed.is_ok() { "ok".into() } else { format!("{removed:?}") }
            ));
            if removed.is_ok() && !gone.contains(&owner.token.to_owned()) {
                gone.push(owner.token.to_owned());
            }
        }
        // A dead shell's lock file goes once none of its cgroups is left.
        for token in gone {
            let left = fs::read_dir(&self.base)
                .map(|d| {
                    d.flatten().any(|e| owner_of(&e.file_name().to_string_lossy()).is_some_and(|o| o.token == token))
                })
                .unwrap_or(true);
            if !left {
                let _ = fs::remove_file(locks.join(format!("shell-{token}.lock")));
            }
        }
    }

    /// The base writable again for its owner (the user), if a member took a bit off (Landlock
    /// does not cover `chmod`). Returns what was repaired, for the report.
    fn repair(&self) -> Option<String> {
        let now = fs::metadata(&self.base).ok()?.mode() & 0o7777;
        if now & 0o700 == 0o700 {
            return None;
        }
        let result = fs::set_permissions(&self.base, fs::Permissions::from_mode(now | 0o700));
        Some(format!(
            "the shell's cgroup was mode {now:o}, set to {:o}{}",
            now | 0o700,
            result.err().map(|e| format!(" (failed: {e})")).unwrap_or_default()
        ))
    }

    /// A new, empty cgroup for one host, its control files open. The shell's own cgroup is
    /// checked first, and its mode set back if a member changed it (`repaired`). A name that
    /// is taken (a cgroup the sweep could not remove) is skipped.
    pub fn create(&self) -> io::Result<HostCgroup> {
        let repaired = self.repair();
        let mut tries = 0;
        let dir = loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let (dev, ino) = self.lock_id;
            let dir = self.base.join(format!("{PREFIX}s{}-l{dev:x}.{ino:x}-{n}", self.token));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 4096 => tries += 1,
                Err(e) => return Err(e),
            }
        };
        let made = (|| {
            let handle = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .open(&dir)?
                .into();
            // No cgroup.kill: Linux before 5.14.
            let kill = opened(&dir.join("cgroup.kill"), true)?;
            let events = opened(&dir.join("cgroup.events"), false)?;
            Ok(HostCgroup { dir: dir.clone(), base: self.base.clone(), handle, kill, events, repaired })
        })();
        if made.is_err() {
            let _ = fs::remove_dir(&dir);
        }
        made
    }
}

impl Drop for Cgroups {
    /// The lock file goes with the shell, unless a host cgroup of this shell is left (then
    /// the next shell's sweep finds the file unlocked and removes both).
    fn drop(&mut self) {
        let mine = |e: &fs::DirEntry| owner_of(&e.file_name().to_string_lossy()).is_some_and(|o| o.token == self.token);
        let ours = fs::symlink_metadata(&self.lock.0).is_ok_and(|m| (m.dev(), m.ino()) == self.lock_id);
        if ours && !fs::read_dir(&self.base).map(|d| d.flatten().any(|e| mine(&e))).unwrap_or(false) {
            let _ = fs::remove_file(&self.lock.0);
        }
    }
}

impl HostCgroup {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The open directory, for [`sys::SpawnRequest::cgroup`].
    pub fn handle(&self) -> BorrowedFd<'_> {
        self.handle.as_fd()
    }

    /// Whether any process is in it or under it (`cgroup.events`: `populated 1`), read
    /// through the descriptor opened at its creation.
    pub fn populated(&self) -> io::Result<bool> {
        let mut buffer = [0u8; 256];
        let n = self.events.read_at(&mut buffer, 0)?;
        Ok(says_populated(&String::from_utf8_lossy(&buffer[..n])))
    }

    /// SIGKILL to every process in it and under it, also one forked meanwhile
    /// (`cgroup.kill`, through the descriptor opened at its creation).
    pub fn kill(&self) -> io::Result<()> {
        match self.kill.write_at(b"1", 0) {
            Ok(_) => Ok(()),
            // Removed meanwhile (the exit watcher removes it once it is empty): nothing in it.
            // ENOENT while the removal runs, ENODEV once it is gone. The descriptor was opened
            // when this cgroup was made, so neither can name a wrong path.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENODEV)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Blocks until no process is in it, or `timeout` passes. Returns whether it is empty
    /// (an unreadable `cgroup.events` counts as populated). Sleeps in `poll`.
    pub fn wait_empty(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            // Read before the wait: poll wakes for a change after the last read.
            if matches!(self.populated(), Ok(false)) {
                return true;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            if sys::wait_changed(self.events.as_fd(), left).is_err() {
                std::thread::sleep(left.min(Duration::from_millis(1)));
            }
        }
    }

    /// The pids in it now (`cgroup.procs`, this cgroup only), for tests and diagnostics.
    pub fn pids(&self) -> Vec<i32> {
        procs(&self.dir)
    }

    /// Removes the (empty) cgroup, and first any cgroup a member made under it. If a member
    /// took the write bit off the shell's cgroup, it is given back first (the user owns it).
    pub fn remove(&self) -> io::Result<()> {
        match remove_tree(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let mode = fs::metadata(&self.base)?.mode() & 0o7777;
                fs::set_permissions(&self.base, fs::Permissions::from_mode(mode | 0o700))?;
                remove_tree(&self.dir)
            }
            other => other,
        }
    }

    /// What the shell's cgroup needed set back before this cgroup could be made.
    pub fn repaired(&self) -> Option<&str> {
        self.repaired.as_deref()
    }

    /// Processes in the shell's own cgroup that came from this host's tree: their
    /// environment holds the host's tree `mark`, which no process the shell started has. A
    /// neighbour of the shell, or a process it let go, is never named.
    pub fn strays(&self, mark: &str) -> Vec<i32> {
        let me = std::process::id() as i32;
        let mark = mark.as_bytes();
        procs(&self.base)
            .into_iter()
            .filter(|pid| *pid != me)
            .filter(|pid| {
                fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| env.split(|b| *b == 0).any(|e| e == mark))
            })
            .collect()
    }
}

/// Makes the shell a child subreaper, once (Linux without a cgroup, development and tests):
/// what a dead host's tree leaves becomes the shell's child, not init's, so the end can name
/// it ([`crate::tree::adopted_strangers`]). The shell must not reap with `waitpid(-1)`.
pub fn shell_subreaper() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = sys::set_child_subreaper();
    });
}

/// The Landlock accesses the host's ruleset handles: writing a file, making or removing a
/// directory or a file (`LANDLOCK_ACCESS_FS_WRITE_FILE`, `REMOVE_DIR`, `REMOVE_FILE`,
/// `MAKE_DIR`, `MAKE_REG`; Landlock ABI 1). They are allowed beneath every entry of the file
/// system but cgroupfs (`/sys/fs/cgroup`): every entry beside the path to it is allowed
/// whole. (The shells' lock files stay writable under Landlock, a development policy: the
/// sweep tells a replaced or removed one by the inode in each cgroup's name.)
const HANDLED: u64 = (1 << 1) | (1 << 4) | (1 << 5) | (1 << 7) | (1 << 8);
const WRITE_FILE: u64 = 1 << 1;

/// Whether Landlock can confine a host here (its ABI version), or why not.
pub fn landlock() -> Result<i32, String> {
    sys::landlock_abi().map_err(|e| format!("no Landlock: {e}"))
}

/// The directories (and files) whose subtrees the host may write: everything but `denied`.
fn writable(denied: &[PathBuf]) -> io::Result<Vec<(OwnedFd, u64)>> {
    let mut out = Vec::new();
    let mut dirs = vec![PathBuf::from("/")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)?.flatten() {
            let path = entry.path();
            if denied.contains(&path) {
                continue;
            }
            if denied.iter().any(|d| d.starts_with(&path)) {
                dirs.push(path);
                continue;
            }
            let Ok(file) = fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_CLOEXEC).open(&path)
            else {
                continue;
            };
            let access = if fs::metadata(&path).is_ok_and(|m| m.is_dir()) { HANDLED } else { WRITE_FILE };
            out.push((file.into(), access));
        }
    }
    Ok(out)
}

/// Starts the host with [`sys::spawn`] from a thread confined by Landlock to write
/// anywhere but cgroupfs (see the module doc). The shell's own threads are not confined.
pub fn spawn_confined(request: &sys::SpawnRequest<'_>) -> io::Result<libc::pid_t> {
    let rules = writable(&[PathBuf::from(ROOT)])?;
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let allow: Vec<(BorrowedFd<'_>, u64)> =
                    rules.iter().map(|(fd, access)| (fd.as_fd(), *access)).collect();
                sys::landlock_restrict_thread(HANDLED, &allow)?;
                sys::spawn(request)
            })
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the confined spawn thread panicked")))
    })
}
