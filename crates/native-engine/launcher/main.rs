//! `axio-host-launch` (Linux): the small program an engine host is started through. It
//! prepares the process and then `exec`s the host, so the host keeps the pid the supervisor
//! spawned (its hello, its sandbox check and every signal stay as they are). It needs only
//! `std`: `build.rs` compiles it with `rustc` next to the library, so every shell that links
//! `native-engine` finds it (`native_engine::launch::candidates`).
//!
//! ```text
//! axio-host-launch [--cgroup DIR] [--namespaces] [--subreaper] [--hide DIR]... [--keep NAME]...
//!                  [--check] [-- PROGRAM ARGV0 [ARG...]]
//! ```
//!
//! It refuses to run without `--namespaces`, `--subreaper` or `--cgroup`: it is not a way
//! to run a program as such (and an installed one runs listed hosts in namespaces only).
//!
//! **`--cgroup DIR`**: the launcher moves itself into the host's cgroup first (where glibc
//! has no `posix_spawnattr_setcgroup_np`, before 2.41). Nothing has run yet but the launcher,
//! so nothing of the host's tree is ever outside it.
//!
//! **`--namespaces`** (a host in a cgroup of its own): the process is already in the host's
//! cgroup. It makes
//!
//! - a **user namespace** that maps only the user's own uid and gid (so `exec` leaves the
//!   host with no capability in it);
//! - a **cgroup namespace** whose root is the host's cgroup. With cgroup2 mounted
//!   `nsdelegate` the kernel refuses to move any process of the tree out of that root;
//! - a **mount namespace** in which every cgroupfs mount shows only the host's cgroup, and
//!   the user's runtime directory `/run/user/UID` is an empty tmpfs: the session bus, the
//!   user's systemd, the shells' lock files and every other socket there are gone, and
//!   cannot come back while the host runs (the directory is a mount point outside, so it is
//!   never replaced under the host). `--keep NAME` binds `/run/user/UID/NAME` back in (an
//!   engine's audio socket, say; never `bus`, `systemd` or `axio-native`). `--hide DIR`
//!   covers another directory with an empty read-only tmpfs (the shells' lock directory
//!   where it is not in the runtime directory).
//!
//! A process in the user namespace cannot read `/proc/PID/root` of the user's processes
//! outside it, so it cannot reach their view of the file system either. The mounts are
//! locked for any namespace the tree makes below (bubblewrap's), and the host has no
//! capability to undo them. `mount(2)` stays possible in namespaces the tree makes itself, so
//! WebKit's bubblewrap works.
//!
//! **Installed** (the launcher's file is root's: `linux/apparmor/install.sh`, the only form
//! Ubuntu 24.04+ lets make user namespaces): `--namespaces` is required, `PROGRAM` must be
//! listed in the root-owned file `hosts` next to the launcher (an absolute path, or a
//! directory ending in `/`), and the program and every directory above it must be root's
//! and not writable by anyone else. The variables glibc drops for setuid programs
//! (`LD_PRELOAD`, `LD_LIBRARY_PATH`, …) are dropped. So the AppArmor grant reaches the
//! listed hosts only, as they are installed.
//!
//! **`--subreaper`** (a host without a cgroup): the host becomes a child subreaper (the
//! setting survives `exec`), so a process of its tree whose parent exits stays under it.
//!
//! **`--check`**: everything above (with a program: its check too), then exit 0 instead of
//! the `exec`. A failure is one line on stderr and exit status 125, before the host exists.

#![deny(unsafe_code)]

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod sys;

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::run(std::env::args_os().collect()));
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("axio-host-launch: Linux only");
    std::process::exit(125);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CString, OsStr, OsString};
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::path::{Component, Path, PathBuf};

    use super::sys;

    const NAME: &str = "axio-host-launch";
    /// What glibc drops from the environment of a setuid program (`UNSECURE_ENVVARS`).
    const UNSAFE: &[&str] = &[
        "GCONV_PATH",
        "GETCONF_DIR",
        "HOSTALIASES",
        "LOCALDOMAIN",
        "LOCPATH",
        "MALLOC_TRACE",
        "NIS_PATH",
        "NLSPATH",
        "RESOLV_HOST_CONF",
        "RES_OPTIONS",
        "TMPDIR",
        "TZDIR",
    ];
    /// The names `--keep` may never bring back.
    const NEVER_KEPT: &[&str] = &["bus", "systemd", "axio-native"];
    const O_PATH: i32 = 0o1000_0000;

    struct Options {
        join: Option<OsString>,
        namespaces: bool,
        subreaper: bool,
        check: bool,
        hide: Vec<PathBuf>,
        keep: Vec<String>,
        program: Option<(OsString, OsString, Vec<OsString>)>,
    }

    fn parse(args: Vec<OsString>) -> Result<Options, String> {
        let mut o = Options {
            join: None,
            namespaces: false,
            subreaper: false,
            check: false,
            hide: Vec::new(),
            keep: Vec::new(),
            program: None,
        };
        let mut rest = args.into_iter().skip(1);
        let missing = |what: &str| format!("{what} needs a value");
        loop {
            match rest.next() {
                None => break,
                Some(a) if a == "--cgroup" => o.join = Some(rest.next().ok_or_else(|| missing("--cgroup"))?),
                Some(a) if a == "--namespaces" => o.namespaces = true,
                Some(a) if a == "--subreaper" => o.subreaper = true,
                Some(a) if a == "--check" => o.check = true,
                Some(a) if a == "--hide" => o.hide.push(rest.next().ok_or_else(|| missing("--hide"))?.into()),
                Some(a) if a == "--keep" => {
                    let name = rest.next().ok_or_else(|| missing("--keep"))?;
                    o.keep.push(name.to_str().ok_or("--keep: not UTF-8")?.to_owned());
                }
                Some(a) if a == "--" => {
                    let program = rest.next().ok_or("no program after --")?;
                    let argv0 = rest.next().ok_or("no argv[0] after the program")?;
                    o.program = Some((program, argv0, rest.collect()));
                    break;
                }
                Some(other) => {
                    return Err(format!(
                        "usage: {NAME} [--cgroup DIR] [--namespaces] [--subreaper] [--hide DIR]... [--keep NAME]... [--check] [-- PROGRAM ARGV0 [ARG...]] (not {other:?})"
                    ))
                }
            }
        }
        if !o.namespaces && !o.subreaper && o.join.is_none() {
            return Err(
                "nothing to do: --namespaces, --subreaper or --cgroup (the launcher runs no program as such)".into()
            );
        }
        if o.program.is_none() && !o.check {
            return Err("no program".into());
        }
        Ok(o)
    }

    pub fn run(args: Vec<OsString>) -> i32 {
        match prepare(args) {
            Ok(None) => 0,
            Ok(Some((program, argv0, rest, clean))) => {
                let mut command = std::process::Command::new(&program);
                command.arg0(argv0).args(rest);
                if clean {
                    for (name, _) in std::env::vars_os() {
                        let n = name.to_string_lossy();
                        if n.starts_with("LD_") || UNSAFE.contains(&n.as_ref()) {
                            command.env_remove(&name);
                        }
                    }
                }
                let error = command.exec();
                eprintln!("{NAME}: exec {}: {error}", Path::new(&program).display());
                125
            }
            Err(why) => {
                eprintln!("{NAME}: {why}");
                125
            }
        }
    }

    type Exec = (OsString, OsString, Vec<OsString>, bool);

    fn prepare(args: Vec<OsString>) -> Result<Option<Exec>, String> {
        let o = parse(args)?;
        let installed = fs::metadata("/proc/self/exe").map_err(|e| format!("/proc/self/exe: {e}"))?.uid() == 0;
        if installed {
            if !o.namespaces {
                return Err("an installed launcher starts hosts in namespaces only (--namespaces)".into());
            }
            if let Some((program, _, _)) = &o.program {
                listed(Path::new(program))?;
            }
        }
        if let Some(dir) = &o.join {
            let procs = Path::new(dir).join("cgroup.procs");
            fs::write(&procs, "0").map_err(|e| format!("{}: {e}", procs.display()))?;
        }
        if o.namespaces {
            enter_namespaces(&o.hide, &o.keep)?;
        }
        if o.subreaper {
            sys::set_child_subreaper().map_err(|e| format!("PR_SET_CHILD_SUBREAPER: {e}"))?;
        }
        if o.check {
            return Ok(None);
        }
        let (program, argv0, rest) = o.program.expect("checked in parse");
        Ok(Some((program, argv0, rest, installed)))
    }

    /// Whether `path` and every directory above it are root's and writable by root only.
    fn roots_only(path: &Path) -> Result<(), String> {
        let mut at = PathBuf::from("/");
        let check = |p: &Path| {
            let m = fs::symlink_metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
            if m.uid() != 0 || m.mode() & 0o022 != 0 {
                return Err(format!(
                    "{} is not root's alone (owner {}, mode {:o})",
                    p.display(),
                    m.uid(),
                    m.mode() & 0o7777
                ));
            }
            Ok(())
        };
        check(&at)?;
        for part in path.components().skip(1) {
            at.push(part);
            check(&at)?;
        }
        Ok(())
    }

    /// An installed launcher's check of the program: in `hosts`, and root's alone.
    fn listed(program: &Path) -> Result<(), String> {
        let exe = fs::read_link("/proc/self/exe").map_err(|e| format!("/proc/self/exe: {e}"))?;
        let list = exe.with_file_name("hosts");
        roots_only(&list).map_err(|e| format!("the list of hosts: {e}"))?;
        let text = fs::read_to_string(&list).map_err(|e| format!("{}: {e}", list.display()))?;
        let real = fs::canonicalize(program).map_err(|e| format!("{}: {e}", program.display()))?;
        let ok = text.lines().map(str::trim).filter(|l| l.starts_with('/')).any(|entry| {
            if entry.ends_with('/') {
                real.starts_with(entry)
            } else {
                real == Path::new(entry)
            }
        });
        if !ok {
            return Err(format!(
                "{} is not a host this installed launcher starts (see {})",
                real.display(),
                list.display()
            ));
        }
        roots_only(&real)
    }

    fn c(text: impl AsRef<OsStr>) -> CString {
        CString::new(text.as_ref().as_bytes()).unwrap_or_default()
    }

    fn mount(
        source: &str,
        target: &Path,
        fstype: Option<&str>,
        flags: std::ffi::c_ulong,
        data: Option<&str>,
    ) -> Result<(), String> {
        sys::mount_now(&c(source), &c(target), fstype.map(c).as_deref(), flags, data.map(c).as_deref())
            .map_err(|e| format!("mount {} ({}): {e}{}", target.display(), fstype.unwrap_or("bind"), apparmor_hint()))
    }

    /// Ubuntu's restriction, if it is what refused the namespace.
    fn apparmor_hint() -> String {
        match fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns") {
            Ok(v) if v.trim() == "1" => "; unprivileged user namespaces are restricted by AppArmor \
                 (kernel.apparmor_restrict_unprivileged_userns=1): an installed launcher is needed \
                 (crates/native-engine/linux/apparmor/install.sh, once, with sudo)"
                .to_owned(),
            _ => String::new(),
        }
    }

    /// `(mount point, file system type, super options)` of every mount.
    fn mounts() -> Result<Vec<(String, String, String)>, String> {
        let text = fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("mountinfo: {e}"))?;
        let unescape = |s: &str| {
            let mut out = Vec::new();
            let b = s.as_bytes();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|d| (b'0'..=b'7').contains(d)) {
                    out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
                    i += 4;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            String::from_utf8_lossy(&out).into_owned()
        };
        Ok(text
            .lines()
            .filter_map(|line| {
                let (left, right) = line.split_once(" - ")?;
                let point = left.split(' ').nth(4)?;
                let mut r = right.split(' ');
                let fstype = r.next()?.to_owned();
                let options = r.nth(1).unwrap_or("").to_owned();
                Some((unescape(point), fstype, options))
            })
            .collect())
    }

    /// A `--keep` name: relative, plain components, not one of [`NEVER_KEPT`].
    fn keepable(name: &str) -> Result<PathBuf, String> {
        let path = Path::new(name);
        let plain = path.components().all(|c| matches!(c, Component::Normal(_)));
        let first = path.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
        if name.is_empty() || !plain || NEVER_KEPT.contains(&first.as_str()) {
            return Err(format!("--keep {name:?}: not a name in the runtime directory that may be kept"));
        }
        Ok(path.to_path_buf())
    }

    fn enter_namespaces(hide: &[PathBuf], keep: &[String]) -> Result<(), String> {
        // /proc/self is owned by the process's effective uid and gid.
        let me = fs::metadata("/proc/self").map_err(|e| format!("/proc/self: {e}"))?;
        let (uid, gid) = (me.uid(), me.gid());
        let all = mounts()?;
        let cgroup2: Vec<&(String, String, String)> = all.iter().filter(|m| m.1 == "cgroup2").collect();
        if cgroup2.is_empty() {
            return Err("no cgroup2 mount".into());
        }
        if !cgroup2.iter().all(|m| m.2.split(',').any(|o| o == "nsdelegate")) {
            return Err("cgroup2 is not mounted nsdelegate: a cgroup namespace would not stop a move".into());
        }
        // What is kept of the runtime directory, opened before it is covered.
        let run = PathBuf::from(format!("/run/user/{uid}"));
        let run_is_ours = fs::symlink_metadata(&run).is_ok_and(|m| m.is_dir() && m.uid() == uid);
        let mut kept = Vec::new();
        for name in keep {
            let rel = keepable(name)?;
            let path = run.join(&rel);
            let meta = fs::symlink_metadata(&path).map_err(|e| format!("--keep {name}: {e}"))?;
            if meta.file_type().is_symlink() {
                return Err(format!("--keep {name}: a symbolic link"));
            }
            let fd = fs::OpenOptions::new()
                .read(true)
                .custom_flags(O_PATH)
                .open(&path)
                .map_err(|e| format!("--keep {name}: {e}"))?;
            kept.push((rel, meta.is_dir(), fd));
        }
        sys::unshare_now(sys::CLONE_NEWUSER | sys::CLONE_NEWNS | sys::CLONE_NEWCGROUP)
            .map_err(|e| format!("unshare(user, mount, cgroup): {e}{}", apparmor_hint()))?;
        let write =
            |path: &str, text: String| fs::write(path, text).map_err(|e| format!("{path}: {e}{}", apparmor_hint()));
        write("/proc/self/setgroups", "deny".into())?;
        write("/proc/self/uid_map", format!("{uid} {uid} 1\n"))?;
        write("/proc/self/gid_map", format!("{gid} {gid} 1\n"))?;
        mount("none", Path::new("/"), None, sys::MS_REC | sys::MS_PRIVATE, None)?;
        // Every cgroupfs mount: only the host's cgroup (the namespace's root) shows.
        let flags = sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC;
        let mut covered: Vec<&str> = Vec::new();
        let mut points: Vec<&(String, String, String)> =
            all.iter().filter(|m| m.1 == "cgroup2" || m.1 == "cgroup").collect();
        points.sort_by_key(|m| m.0.len());
        for (point, fstype, _) in points {
            if covered.iter().any(|c| point.starts_with(&format!("{}/", c.trim_end_matches('/'))) || point == c) {
                continue;
            }
            let at = Path::new(point);
            if fstype == "cgroup2" {
                // The kernel refuses a file system on a mount point of its own superblock
                // (EBUSY), and the namespace's cgroupfs is the same superblock: a tmpfs between.
                mount("tmpfs", at, Some("tmpfs"), flags, Some("size=4k,mode=0755"))?;
                mount("cgroup2", at, Some("cgroup2"), flags, None)?;
            } else {
                mount("tmpfs", at, Some("tmpfs"), flags | sys::MS_RDONLY, Some("size=4k,mode=0555"))?;
            }
            covered.push(point);
        }
        let seen = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        if !seen.lines().any(|l| l == "0::/") {
            return Err(format!("the cgroup namespace's root is not the host's cgroup: {:?}", seen.trim()));
        }
        // The runtime directory: empty, then what is kept.
        if run_is_ours {
            mount("tmpfs", &run, Some("tmpfs"), sys::MS_NOSUID | sys::MS_NODEV, Some("size=16m,mode=0700"))?;
            for (rel, dir, fd) in &kept {
                let target = run.join(rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
                }
                if *dir {
                    fs::create_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
                } else {
                    fs::File::create(&target).map_err(|e| format!("{}: {e}", target.display()))?;
                }
                let source = format!("/proc/self/fd/{}", fd.as_raw_fd());
                mount(&source, &target, None, sys::MS_BIND | sys::MS_REC, None)?;
            }
        } else if !kept.is_empty() {
            return Err(format!("--keep: there is no runtime directory {} of this user", run.display()));
        }
        for dir in hide {
            if fs::metadata(dir).is_ok_and(|m| m.is_dir()) {
                mount("tmpfs", dir, Some("tmpfs"), flags | sys::MS_RDONLY, Some("size=4k,mode=0555"))?;
            }
        }
        Ok(())
    }
}
