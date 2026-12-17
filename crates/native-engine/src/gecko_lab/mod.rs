//! Ownership of two strictly limited Mozilla roles on macOS.
//!
//! The shell owns the fixed signed executables and their lifetimes. No files,
//! environment, switches or executable names can be sent by the host. The
//! original Mozilla handshake stays on its separate Mach channel. A peer can
//! continue from its own policy startup only after independent confirmation.
//! Preview authenticates the relocatable pin in gecko_preview before parsing.
//! The debug-only offline variant is bound to the exact local lab directory.
mod request;
#[cfg(test)]
mod tests;

use crate::pin::{self, Variant, Verified};
use crate::sandbox::{self, Mark};
use crate::supervisor::HostSpec;
use crate::sys::{self, SpawnRequest};
use request::{Release, Request, Role, Start};
#[cfg(any(test, not(feature = "preview-gecko")))]
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const HELPER: &str = "Contents/MacOS/plugin-container.app/Contents/MacOS/plugin-container";
const BUILD: &str = "20261211104002";
#[cfg(not(feature = "preview-gecko"))]
const LAB: Option<&str> = option_env!("AXIO_OFFLINE_LAB_ROOT");
// The bound applies to all reserved entries, including exited but unclaimed
// children. A released child still counts until its real parent reaps it.
const MAX_TOTAL: usize = 24;
const MAX_LIVE: usize = 8;
const HANDSHAKE: Duration = Duration::from_secs(8);
const GRACE: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(20);
type Result<T> = std::result::Result<T, &'static str>;

// IOSurface's first-use cost belongs to this process. A system queue owns
// the single allocation, with no reference to a supervisor or its hosts.
// Closing during startup must not join an uncancellable graphics call.
static GRAPHICS_START: OnceLock<Instant> = OnceLock::new();
static GRAPHICS_DONE: OnceLock<(bool, u128, u128)> = OnceLock::new();

extern "C" fn prepare_graphics(_: *mut libc::c_void) {
    use native_surface::mach::{Surface, PIXEL_FORMAT_BGRA};
    let Some(start) = GRAPHICS_START.get() else { return };
    let begin = start.elapsed().as_micros();
    let local = Surface::create(1, 1, PIXEL_FORMAT_BGRA, false);
    let created = local.is_some();
    drop(local);
    let elapsed = start.elapsed().as_micros() - begin;
    let _ = GRAPHICS_DONE.set((created, begin, elapsed));
}

/// Records which supervisor requested the one-time setup for the lab log.
#[derive(Default)]
pub(crate) struct Graphics {
    requested: bool,
}

impl Graphics {
    #[cfg(any(test, not(feature = "preview-gecko")))]
    pub(crate) fn begin(&mut self, raw: &[u8]) {
        if GRAPHICS_START.get().is_some()
            || option_env!("AXIO_OFFLINE_GECKO_DIGEST") != Some(pin::hex(&Sha256::digest(raw)).as_str())
            || std::env::var_os("AXIO_LAB_COLD_GRAPHICS").is_some()
        {
            return;
        }
        self.schedule();
    }

    pub(crate) fn schedule(&mut self) {
        if GRAPHICS_START.set(Instant::now()).is_err() {
            return;
        }
        // A setup failure costs a cold import. Real buffers always take
        // the same validation path and must still satisfy the channel.
        self.requested = sys::dispatch_once_async(prepare_graphics);
    }
}

#[cfg(not(feature = "preview-gecko"))]
impl Drop for Graphics {
    fn drop(&mut self) {
        if self.requested {
            match GRAPHICS_DONE.get() {
                Some((created, begin, elapsed)) => {
                    eprintln!("AXGRAPHICS created={created} begin_us={begin} create_us={elapsed}")
                }
                None => eprintln!("AXGRAPHICS pending_at_drop=1"),
            }
        }
    }
}

// Several independently launched processes append to the same diagnostic
// file. Format before writing so an unrelated line cannot split an identity.
fn record(log: &mut File, event: std::fmt::Arguments<'_>) -> Result<()> {
    let line = format!("\nAXP1 {event}\n");
    match log.write(line.as_bytes()) {
        Ok(n) if n == line.len() => Ok(()),
        _ => Err("peer_log"),
    }
}

fn regular(path: &Path) -> bool {
    path.is_file() && path.canonicalize().is_ok_and(|v| v == path)
}

struct Paths {
    root: PathBuf,
    app: PathBuf,
    profile: PathBuf,
    denied: PathBuf,
    helper_digest: String,
}

impl Paths {
    fn from_pin(raw: &[u8], verified: &Verified, spec: &HostSpec, denied: &Path) -> Result<Self> {
        #[cfg(not(feature = "preview-gecko"))]
        if option_env!("AXIO_OFFLINE_GECKO_DIGEST") != Some(pin::hex(&Sha256::digest(raw)).as_str()) {
            return Err("unapproved_lab_image");
        }
        if !spec.require_sandbox
            || verified.variant != Variant::Product
            || verified.engine != "gecko"
            || verified.build_id != "20261211104002-20261211000000"
            || !denied.is_absolute()
        {
            return Err("unapproved_lab_image");
        }
        let doc = serde_json::from_slice::<serde_json::Value>(raw).map_err(|_| "bad_pin")?;
        #[cfg(feature = "preview-gecko")]
        let count = crate::gecko_preview::ROOTS.len();
        #[cfg(not(feature = "preview-gecko"))]
        let count = 2;
        let roots = doc["roots"].as_array().filter(|v| v.len() == count).ok_or("bad_roots")?;
        let root = PathBuf::from(roots[0]["root"].as_str().ok_or("no_root")?);
        let app = PathBuf::from(roots[1]["root"].as_str().ok_or("no_controller")?);
        #[cfg(feature = "preview-gecko")]
        let code = PathBuf::from(roots[2]["root"].as_str().ok_or("no_launcher")?);
        #[cfg(not(feature = "preview-gecko"))]
        let code = app.clone();
        let profile = spec.profile.clone();
        for path in [&app, &code, &root, &profile] {
            #[cfg(not(feature = "preview-gecko"))]
            if !LAB.is_some_and(|lab| Path::new(lab).is_absolute() && Path::new(lab).parent().is_some() && path.starts_with(lab)) {
                return Err("not_lab_path");
            }
            if !path.is_dir() || path.canonicalize().ok().as_ref() != Some(path) {
                return Err("invalid_gecko_directory");
            }
        }
        #[cfg(not(feature = "preview-gecko"))]
        let layout = profile.file_name().and_then(|v| v.to_str()) == Some("profile")
            && profile.parent() == spec.pin.parent();
        #[cfg(feature = "preview-gecko")]
        let layout = profile.file_name().and_then(|v| v.to_str()) == Some("profile-gecko")
            && spec.pin.parent().and_then(Path::parent).is_some_and(|base| {
                let names = crate::gecko_preview::ROOTS;
                root == base.join(names[0]) && app == base.join(names[1]) && code == base.join(names[2])
            });
        if !layout
            || profile.starts_with(&root)
            || profile.starts_with(&app)
            || app.starts_with(&root)
            || root.starts_with(&app)
            || !regular(&root.join(HELPER))
            || !regular(&root.join("Contents/Resources/omni.ja"))
            || !regular(&app.join("application.ini"))
            || app.join("omni.ja").exists()
        {
            return Err("invalid_lab_layout");
        }
        let args = verified.argv(&profile);
        if args.len() != 9
            || Path::new(&args[0]) != code.join("gecko-confined")
            || Path::new(&args[1]) != root.join("Contents/MacOS/firefox")
            || args[2] != "-app"
            || Path::new(&args[3]) != app.join("application.ini")
            || args[4..=5] != ["-no-remote", "-profile"]
            || Path::new(&args[6]) != profile
            || args[7..] != ["-chrome", "chrome://gecko-host/content/controller.xhtml"]
        {
            return Err("wrong_parent_entry");
        }
        let fixed = [
            ("GECKO_HOST_CONTENT_IOSURFACE", "0"),
            ("GECKO_HOST_SPARE", "0"),
            #[cfg(not(feature = "preview-gecko"))]
            ("MOZ_DISABLE_NONLOCAL_CONNECTIONS", "1"),
            ("MOZ_HEADLESS", "1"),
            ("MOZ_HEADLESS_HEIGHT", "4096"),
            ("MOZ_HEADLESS_WIDTH", "4096"),
        ];
        if verified.environment.len() != fixed.len()
            || fixed.iter().any(|(k, v)| verified.environment.get(*k).map(String::as_str) != Some(*v))
        {
            return Err("wrong_offline_environment");
        }
        let digest = roots[0]["files"][HELPER].as_str().ok_or("missing_helper")?.to_owned();
        Ok(Self { root, app, profile, helper_digest: digest, denied: denied.to_owned() })
    }

    fn environment(&self, role: Role) -> Result<Vec<CString>> {
        // Only the Preview parent makes web requests. Keep both peer classes offline.
        let mut env = vec![
            "MOZ_DISABLE_NONLOCAL_CONNECTIONS=1".to_string(),
            "MOZ_HEADLESS=1".into(),
            "MOZ_HEADLESS_HEIGHT=4096".into(),
            "MOZ_HEADLESS_WIDTH=4096".into(),
            "GECKO_HOST_CONTENT_IOSURFACE=0".into(),
            "GECKO_HOST_SPARE=0".into(),
            "OS_ACTIVITY_MODE=disable".into(),
        ];
        if role == Role::Content {
            env.push("MALLOC_OPTIONS=r".into());
        }
        for (key, dir) in [
            ("HOME", self.profile.clone()),
            ("CFFIXED_USER_HOME", self.profile.clone()),
            ("MOZ_APP_DATA", self.profile.join("application")),
            ("MOZ_LOCAL_APP_DATA", self.profile.join("cache")),
            ("TMPDIR", self.profile.join("tmp")),
        ] {
            env.push(format!("{key}={}", dir.display()));
        }
        env.into_iter().map(|s| CString::new(s).map_err(|_| "env")).collect()
    }
}

pub(crate) struct Plan {
    paths: Paths,
    pub host_end: UnixStream,
    shell_end: UnixStream,
    log: File,
}

// A diagnostic from a framework may arrive as several writes on stderr.
// Interleaving it with the parent's ++PROCESS line makes ownership evidence
// ambiguous. Keep the peers on a separate, append-only stream. Rejoin it
// verbatim only after collection, before this host's terminal record.
struct RoleLog {
    writer: File,
    reader: File,
}

impl RoleLog {
    fn open(paths: &Paths, pid: i32) -> Result<Self> {
        let dir = paths.profile.parent().ok_or("role_log_root")?;
        let path = dir.join(format!("roles-{pid}.log"));
        let flags = libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let writer = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(flags)
            .open(&path)
            .map_err(|_| "role_log_create")?;
        let reader = OpenOptions::new().read(true).custom_flags(flags).open(&path).map_err(|_| "role_log_read")?;
        let a = writer.metadata().map_err(|_| "role_log_metadata")?;
        let b = reader.metadata().map_err(|_| "role_log_metadata")?;
        if !a.is_file() || a.nlink() != 1 || (a.dev(), a.ino()) != (b.dev(), b.ino()) {
            return Err("role_log_identity");
        }
        // The descriptors remain open until all children have stopped. Preview
        // profiles can outlive PID reuse, unlike an isolated one-run lab.
        #[cfg(feature = "preview-gecko")]
        std::fs::remove_file(&path).map_err(|_| "role_log_unlink")?;
        Ok(Self { writer, reader })
    }

    fn append(self, log: &mut File) -> io::Result<()> {
        drop(self.writer);
        let size = self.reader.metadata()?.len();
        if size > 16 * 1024 * 1024 {
            return Err(io::Error::other("excessive role output"));
        }
        log.write_all(b"\n")?;
        if io::copy(&mut self.reader.take(size + 1), log)? != size {
            return Err(io::Error::other("incomplete role output"));
        }
        Ok(())
    }
}

impl Plan {
    pub fn prepare(
        raw: &[u8],
        verified: &Verified,
        spec: &HostSpec,
        denied: &Path,
        log: Option<&File>,
    ) -> Result<Option<Self>> {
        if verified.engine != "gecko" {
            return Ok(None);
        }
        let paths = Paths::from_pin(raw, verified, spec, denied)?;
        let log = log.ok_or("log_required")?.try_clone().map_err(|_| "log_duplicate")?;
        let (shell_end, host_end) = UnixStream::pair().map_err(|_| "peer_socketpair")?;
        Ok(Some(Self { paths, host_end, shell_end, log }))
    }

    pub fn attach(self, process: &crate::process::HostProcess) -> Result<Group> {
        let host = process.peer_owner();
        let pid = host.pid();
        let owner = Identity::record(pid)?;
        let Self { paths, host_end, mut shell_end, mut log } = self;
        let role_log = RoleLog::open(&paths, pid)?;
        host_end.set_read_timeout(Some(HANDSHAKE)).map_err(|_| "owner_timeout")?;
        host_end.set_write_timeout(Some(HANDSHAKE)).map_err(|_| "owner_timeout")?;
        drop(host_end);
        shell_end.set_read_timeout(Some(TICK)).map_err(|_| "peer_read_timeout")?;
        shell_end.set_write_timeout(Some(GRACE)).map_err(|_| "peer_write_timeout")?;
        let stop = shell_end.try_clone().map_err(|_| "peer_stop")?;
        let timing = Arc::new(ShutdownTiming::default());
        let observed = timing.clone();
        let handle = thread::Builder::new()
            .name("gecko-roles".into())
            .spawn(move || {
                let mut members = BTreeMap::new();
                let result = serve(&paths, &owner, &mut log, &role_log.writer, &mut shell_end, &mut members);
                let roles_done = Instant::now();
                if let Err(why) = result {
                    let _ = record(&mut log, format_args!("failure={why}"));
                }
                let _ = shell_end.shutdown(Shutdown::Both);
                // A broken supervisory channel never implies that handles can go.
                if result.is_err() && !host.reaped() {
                    let _ = record(&mut log, format_args!("stopping=unverified_run"));
                    observed.escalate("protocol");
                    host.kill();
                }
                finish(&mut members, &mut log, role_log, &host, &observed, (roles_done, result.unwrap_or("failure")));
            })
            .map_err(|_| "peer_thread")?;
        Ok(Group { stop, handle: Some(handle), timing })
    }
}

pub(crate) struct Group {
    stop: UnixStream,
    handle: Option<JoinHandle<()>>,
    pub(crate) timing: Arc<ShutdownTiming>,
}

// Measure an ordinary stop without I/O on the UI thread or a new timer.
// These are observations only. Neither deadline depends on these values.
#[derive(Default)]
pub(crate) struct ShutdownTiming {
    request: OnceLock<Instant>,
    first_escalation: OnceLock<(&'static str, Instant)>,
}

impl ShutdownTiming {
    pub(crate) fn request(&self) {
        let _ = self.request.set(Instant::now());
    }

    pub(crate) fn escalate(&self, path: &'static str) {
        let _ = self.first_escalation.set((path, Instant::now()));
    }

    // Record a cancelled attempt separately. It remains a failed start in
    // the normal process log, including the actual exit status below.
    fn cancellation(&self, (done, reason): (Instant, &str), reap: Option<Duration>, empty: bool) -> Option<String> {
        let &("connecting_drop", start) = self.first_escalation.get()? else {
            return None;
        };
        if self.request.get().is_some() || done < start {
            return None;
        }
        Some(format!(
            "\nAXCANCEL phase=connecting reason=shell_drop end={reason} tree_empty={empty} kill_to_reap_us={}\n",
            reap?.as_micros()
        ))
    }

    fn summary(&self, (roles_done, reason): (Instant, &str), reaped: Option<Instant>) -> Option<String> {
        let start = *self.request.get()?;
        let elapsed = |at: Instant| at.saturating_duration_since(start).as_micros();
        let (path, at) = self.first_escalation.get().map_or(("none", 0), |&(name, at)| (name, elapsed(at)));
        Some(format!(
            "\nAXSTOP role_loop_us={} end={reason} reap_seen_us={} escalation={path} escalation_us={at}\n",
            elapsed(roles_done),
            reaped.map_or(0, elapsed)
        ))
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(h) = self.handle.take() {
            if h.join().is_err() {
                eprintln!("AXP1 peer manager failed");
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Identity {
    pid: i32,
    unique: u64,
    version: i32,
}

impl Identity {
    fn record(pid: i32) -> Result<Self> {
        let p = sys::proc_info(pid).ok_or("no_process")?;
        let me = std::process::id() as i32;
        let parent = sys::proc_info(me).ok_or("no_shell")?;
        if p.zombie || p.ppid != me || p.uid != parent.uid || p.parent_version != parent.version {
            return Err("not_direct");
        }
        Ok(Self { pid, unique: p.unique, version: p.version })
    }

    fn same_host(&self) -> bool {
        Self::record(self.pid).is_ok_and(|p| p.unique == self.unique)
    }

    fn same_instance(&self) -> bool {
        Self::record(self.pid).is_ok_and(|p| p.unique == self.unique && p.version == self.version)
    }

    // Register the exact running image while the child is still waiting for
    // confirmation. A dead process is too late to acquire an identity.
    fn watch(&self) -> Result<sys::ProcQueue> {
        if !self.same_instance() {
            return Err("unbound_identity");
        }
        let queue = sys::ProcQueue::new().map_err(|_| "role_queue")?;
        queue.watch(self.pid).map_err(|_| "role_watch")?;
        if !self.same_instance() {
            return Err("changed_identity");
        }
        Ok(queue)
    }

    fn verified_exit(&self, queue: &sys::ProcQueue) -> Result<()> {
        if !sys::exited_keep(self.pid).map_err(|_| "retire_wait")? {
            return Err("retire_without_exit");
        }
        let events = queue.pending().map_err(|_| "retire_events")?;
        if events != [sys::ProcEvent::Exit(self.pid)] {
            return Err("retire_identity");
        }
        Ok(())
    }

    fn confirmed(&self, path: &Path) -> bool {
        // The parent execs the pinned Gecko binary once. Always bracket the
        // live kernel checks with a stable identity including the exec version.
        let Ok(current) = Self::record(self.pid) else { return false };
        current.unique == self.unique
            && sandbox::verdict(self.pid, Mark::of(self.pid), path).is_ok()
            && Self::record(self.pid).is_ok_and(|last| last.unique == self.unique && last.version == current.version)
    }
}

// Mozilla assigns increasing child IDs. Launch requests from different
// threads can arrive out of order. Remember a rolling window and refuse all
// older IDs, including those whose registry entries are no longer retained.
#[derive(Default)]
struct ChildIds {
    latest: u32,
    seen: u128,
}

impl ChildIds {
    fn admit(&mut self, id: u32) -> bool {
        if id == 0 || id > i32::MAX as u32 {
            return false;
        }
        if id > self.latest {
            self.seen = self.seen.checked_shl(id - self.latest).unwrap_or_default();
            self.latest = id;
        }
        let Some(bit) = 1u128.checked_shl(self.latest - id) else { return false };
        if self.seen & bit != 0 {
            return false;
        }
        self.seen |= bit;
        true
    }
}

struct Member {
    role: Role,
    id: Identity,
    fence: Option<UnixStream>,
    watch: Option<sys::ProcQueue>,
    launched: Instant,
    deadline: Instant,
    releasing: Option<(Instant, Release)>,
    exited: bool,
    reaped: bool,
}

impl Member {
    fn launch(paths: &Paths, owner: &Identity, log: &File, req: &Start) -> Result<Self> {
        let helper = paths.root.join(HELPER);
        if !regular(&helper) || pin::file_digest(&helper).map_err(|_| "helper_read")? != paths.helper_digest {
            return Err("unverified_helper");
        }
        let program = CString::new(helper.as_os_str().as_encoded_bytes()).map_err(|_| "helper_path")?;
        let mut argv = vec![program.clone()];
        argv.extend(req.arguments(&paths.root, &paths.app, &paths.profile, owner.pid)?);
        let envp = paths.environment(req.role)?;
        let (fence, peer) = UnixStream::pair().map_err(|_| "peer_fence")?;
        peer.set_read_timeout(Some(HANDSHAKE)).map_err(|_| "fence_timeout")?;
        peer.set_write_timeout(Some(HANDSHAKE)).map_err(|_| "fence_timeout")?;
        fence.set_nonblocking(true).map_err(|_| "fence_mode")?;
        let null = OpenOptions::new().read(true).write(true).open("/dev/null").map_err(|_| "open_null")?;
        if !owner.confirmed(&paths.denied) {
            return Err("unverified_parent");
        }
        let launched = Instant::now();
        let pid = sys::spawn(&SpawnRequest {
            program: &program,
            argv: &argv,
            envp: &envp,
            null: null.as_fd(),
            stderr: Some(log.as_fd()),
            channels: &[peer.as_fd()],
        })
        .map_err(|_| "peer_launch")?;
        drop(peer);
        let id = match Identity::record(pid) {
            Ok(id) => id,
            Err(error) => {
                // This child hasn't been handed to anyone else or reaped.
                drop(fence);
                if matches!(sys::exited_keep(pid), Ok(false)) {
                    let _ = sys::signal(pid, libc::SIGKILL);
                }
                if sys::wait_exit_keep(pid).is_ok() {
                    let _ = sys::reap(pid);
                }
                return Err(error);
            }
        };
        Ok(Self {
            role: req.role,
            id,
            fence: Some(fence),
            launched,
            deadline: Instant::now() + HANDSHAKE,
            releasing: None,
            exited: false,
            reaped: false,
            watch: None,
        })
    }

    fn check(&mut self, paths: &Paths, owner: &Identity, log: &mut File) -> Result<()> {
        if self.exited {
            return Ok(());
        }
        if sys::exited_keep(self.id.pid).map_err(|_| "owner_wait")? {
            self.exited = true;
            if self.fence.is_some() {
                return Err("exit_before_confirmation");
            }
            record(log, format_args!("exit role={} pid={}", self.role.label(), self.id.pid))?;
            return Ok(());
        }
        if self.releasing.is_some_and(|(at, _)| at.elapsed() >= GRACE) {
            return Err("role_shutdown_timeout");
        }
        if let Some(fence) = self.fence.as_mut() {
            if Instant::now() >= self.deadline {
                return Err("role_not_ready");
            }
            let mut observed = [0; 1];
            match fence.read(&mut observed) {
                Ok(1) if observed[0] == self.role.mark() => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => return Ok(()),
                _ => return Err("bad_confirmation"),
            }
            let observed_at = Instant::now();
            if !owner.confirmed(&paths.denied)
                || !self.id.confirmed(&paths.denied)
                || !Identity::record(self.id.pid).is_ok_and(|p| p.version == self.id.version)
            {
                return Err("role_policy_unconfirmed");
            }
            self.watch = Some(self.id.watch()?);
            record(
                log,
                format_args!(
                    "confirmed role={} pid={} version={}\nAXFENCE role={} spawn_to_read_us={} policy_us={}",
                    self.role.label(),
                    self.id.pid,
                    self.id.version,
                    self.role.label(),
                    observed_at.duration_since(self.launched).as_micros(),
                    observed_at.elapsed().as_micros()
                ),
            )?;
            fence.write_all(&observed).map_err(|_| "confirmation_reply")?;
            self.fence = None;
        }
        Ok(())
    }

    fn release(&mut self, role: Role, child: u32, kind: Release, log: &mut File) -> Result<()> {
        if self.role != role || self.releasing.is_some() || self.reaped || self.fence.is_some() {
            return Err("invalid_release");
        }
        if kind != Release::Keep {
            // AXS2 means the still-bound actor explicitly requested its own
            // process to stop. Neither an OS pid nor a signal is accepted
            // over the channel. The only possible recipient is our child.
            if kind == Release::StopContent {
                if role != Role::Content {
                    return Err("invalid_stop");
                }
                if !sys::exited_keep(self.id.pid).map_err(|_| "stop_wait")? {
                    if !self.id.same_instance() {
                        if !sys::exited_keep(self.id.pid).map_err(|_| "stop_wait")? {
                            return Err("stop_identity");
                        }
                    } else if sys::signal(self.id.pid, libc::SIGTERM).is_err()
                        && !sys::exited_keep(self.id.pid).map_err(|_| "stop_wait")?
                    {
                        return Err("stop_failed");
                    }
                }
            }
            record(
                log,
                format_args!(
                    "released role={} pid={} child={child} version={}",
                    role.label(),
                    self.id.pid,
                    self.id.version
                ),
            )?;
        }
        self.releasing = Some((Instant::now(), kind));
        Ok(())
    }

    // Only called by the single thread owning this unreaped direct child.
    // An older AXQ1 client does not make the second-handle guarantee.
    fn retire(&mut self, child: u32, log: &mut File) -> Result<bool> {
        if !self.exited || !matches!(self.releasing, Some((_, Release::Retire | Release::StopContent))) {
            return Ok(false);
        }
        let id = self.id;
        if self.fence.is_some() || self.reaped {
            return Err("retire_without_exit");
        }
        id.verified_exit(self.watch.as_ref().ok_or("missing_watch")?)?;
        let status = sys::reap(id.pid).map_err(|_| "retire_reap")?.ok_or("retire_no_status")?;
        self.reaped = true;
        record(log, format_args!("reaped role={} pid={} status={status}", self.role.label(), id.pid))?;
        if status != 0 {
            return Err("retire_status");
        }
        record(
            log,
            format_args!("retired role={} pid={} child={child} version={}", self.role.label(), id.pid, id.version),
        )?;
        Ok(true)
    }

    // Final teardown for registrations whose handles were never released.
    fn end(&mut self) -> Result<i32> {
        if self.reaped {
            return Err("repeat_reap");
        }
        self.fence = None;
        if !sys::exited_keep(self.id.pid).map_err(|_| "missing_peer")? {
            // No other thread is allowed to reap this direct child. waitid
            // with WNOWAIT above holds its pid even on concurrent exit.
            let _ = sys::signal(self.id.pid, libc::SIGKILL);
        }
        sys::wait_exit_keep(self.id.pid).map_err(|_| "peer_wait")?;
        let status = sys::reap(self.id.pid).map_err(|_| "peer_reap")?.ok_or("no_status")?;
        self.reaped = true;
        Ok(status)
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.end();
        }
    }
}

fn capacity_reply(role: Role, child: u32, reserved: usize, live: usize) -> Result<Option<[u8; 16]>> {
    if live > reserved || live > MAX_LIVE || reserved > MAX_TOTAL {
        return Err("invalid_peer_count");
    }
    if reserved < MAX_TOTAL && live < MAX_LIVE {
        return Ok(None);
    }
    // Never let a denied decoder launch fall back to another process.
    if role != Role::Content {
        return Err("offline_test_capacity");
    }
    Ok(Some(request::busy(child)))
}

fn serve(
    paths: &Paths,
    owner: &Identity,
    log: &mut File,
    role_log: &File,
    shell: &mut UnixStream,
    group: &mut BTreeMap<u32, Member>,
) -> Result<&'static str> {
    let mut record = [0; request::SIZE];
    let mut offset = 0;
    let mut partial = None;
    let mut ids = ChildIds::default();
    loop {
        if !owner.same_host() {
            return Ok("owner_change");
        }
        let mut retired = Vec::new();
        for (&child, member) in group.iter_mut() {
            member.check(paths, owner, log)?;
            if member.retire(child, log)? {
                retired.push(child);
            }
        }
        for child in retired {
            group.remove(&child);
        }
        if partial.is_some_and(|at: Instant| at.elapsed() >= GRACE) {
            return Err("partial_timeout");
        }
        // A newly started role may be waiting for our confirmation while
        // Gecko waits for that role. Do not sleep on the command socket
        // alone for a full tick. A fence only wakes the loop. Member::check
        // still reads the byte and verifies both identities and policies.
        let mut fences = group.values().filter_map(|m| m.fence.as_ref().map(AsFd::as_fd)).peekable();
        if fences.peek().is_some() && !sys::wait_first_or_other(shell.as_fd(), fences, TICK).map_err(|_| "role_poll")? {
            continue;
        }
        match shell.read(&mut record[offset..]) {
            Ok(0) if offset == 0 => return Ok("eof"),
            Ok(0) => return Err("partial_message"),
            Ok(n) => {
                partial.get_or_insert_with(Instant::now);
                offset += n;
                if offset < record.len() {
                    continue;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(_) => return Err("role_channel"),
        }
        let response = match request::parse(&record, BUILD)? {
            Request::Start(req) => {
                if group.contains_key(&req.child) || !ids.admit(req.child) {
                    return Err("id_reused");
                }
                let live = group.values().filter(|p| !p.exited).count();
                if let Some(reply) = capacity_reply(req.role, req.child, group.len(), live)? {
                    if !owner.confirmed(&paths.denied) {
                        return Err("unverified_parent");
                    }
                    // This child id is spent. No helper, authorization or
                    // release is created. Keep serving the existing roles.
                    self::record(log, format_args!("busy role=content child={}", req.child))?;
                    reply
                } else {
                    let peer = Member::launch(paths, owner, role_log, &req)?;
                    let response = request::reply(req.child, peer.id.pid, peer.id.version);
                    let pid = peer.id.pid;
                    group.insert(req.child, peer);
                    self::record(
                        log,
                        format_args!("admitted role={} pid={pid} child={}", req.role.label(), req.child),
                    )?;
                    response
                }
            }
            Request::Release(role, child, kind) => {
                let member = group.get_mut(&child).ok_or("unowned_release")?;
                member.release(role, child, kind, log)?;
                kind.ack(child)
            }
        };
        shell.write_all(&response).map_err(|_| "response_failed")?;
        offset = 0;
        partial = None;
    }
}

fn finish(
    group: &mut BTreeMap<u32, Member>,
    log: &mut File,
    role_log: RoleLog,
    host: &crate::process::HostProcess,
    timing: &ShutdownTiming,
    roles_done: (Instant, &'static str),
) {
    // Only closed registrations with a verified exit have been retired.
    // Everything still reserved here must outlive the host.
    if !host.wait_reaped(GRACE) {
        timing.escalate("owner_timeout");
        host.kill();
        let _ = host.wait_reaped(GRACE);
    }
    let reaped_at = host.reaped().then(Instant::now);
    let mut reaped = 0;
    for member in group.values_mut() {
        let outcome = member.end();
        if let Ok(status) = outcome {
            reaped += 1;
            let _ =
                record(log, format_args!("reaped role={} pid={} status={status}", member.role.label(), member.id.pid));
        }
    }
    if role_log.append(log).is_err() {
        let _ = record(log, format_args!("failure=role_log"));
        return;
    }
    if let Some(line) = timing.summary(roles_done, reaped_at) {
        let _ = log.write_all(line.as_bytes());
    } else if let Some(line) = timing.cancellation(roles_done, host.reap_took(), host.left().is_none()) {
        let _ = log.write_all(line.as_bytes());
    }
    use crate::process::Exit;
    let clean = host.exit() == Some(Exit::Code(0)) && host.left().is_none();
    if !clean {
        let _ = match host.exit() {
            Some(Exit::Code(0)) => record(log, format_args!("failure=host_tree")),
            Some(Exit::Code(n)) => record(log, format_args!("failure=host_exit_{n}")),
            Some(Exit::Signal(n)) => record(log, format_args!("failure=host_signal_{n}")),
            None => record(log, format_args!("failure=host_no_status")),
        };
    }
    let _ = record(
        log,
        format_args!(
            "complete owned={} reaped={} host_reaped={} host_clean={}",
            group.len(),
            reaped,
            host.reaped(),
            clean
        ),
    );
}
