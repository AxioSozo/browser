//! Linux: how the supervisor starts a host through the launcher `axio-host-launch`
//! (`launcher/main.rs`, whose doc says what it does): its arguments, where it is, and whether
//! it can make the namespaces here.
//!
//! Where it is ([`candidates`], in this order): installed by the machine's owner
//! ([`INSTALLED`], `linux/apparmor/install.sh`: root's, the only form Ubuntu 24.04+ lets make
//! user namespaces, and only for the hosts it lists); next to the shell's executable or one
//! directory up (`cargo build` puts it there); and the copy `build.rs` compiled with this
//! crate, so a shell built from a clean checkout (another package's tests, `shell-ui`)
//! always has one.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The launcher's file name.
pub const NAME: &str = "axio-host-launch";

/// Where `install.sh` installs the launcher by default (with its list of hosts, `hosts`,
/// and its AppArmor profile).
pub const INSTALLED: &str = "/usr/local/libexec/axio-native/axio-host-launch";

/// How a host is put behind the launcher.
#[derive(Clone, Debug, Default)]
pub struct Behind {
    /// The host's cgroup, which the launcher joins itself (glibc before 2.41).
    pub join: Option<PathBuf>,
    pub namespaces: bool,
    pub subreaper: bool,
    /// Directories covered with an empty tmpfs in the namespaces (the shells' lock directory).
    pub hide: Vec<PathBuf>,
    /// Names in the runtime directory the host may still reach.
    pub keep: Vec<String>,
}

/// The arguments that put `program` (with `argv`, argv\[0\] included) behind the launcher.
pub fn arguments(launcher: &Path, behind: &Behind, program: &Path, argv: &[String]) -> Vec<String> {
    let mut out = vec![launcher.to_string_lossy().into_owned()];
    if let Some(dir) = &behind.join {
        out.push("--cgroup".into());
        out.push(dir.to_string_lossy().into_owned());
    }
    if behind.namespaces {
        out.push("--namespaces".into());
    }
    if behind.subreaper {
        out.push("--subreaper".into());
    }
    for dir in &behind.hide {
        out.push("--hide".into());
        out.push(dir.to_string_lossy().into_owned());
    }
    for name in &behind.keep {
        out.push("--keep".into());
        out.push(name.clone());
    }
    out.push("--".into());
    out.push(program.to_string_lossy().into_owned());
    out.extend(argv.iter().cloned());
    out
}

/// Every launcher there is, in the order the supervisor tries them (see the module doc).
pub fn candidates() -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from(INSTALLED)];
    if let Some(dir) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
        out.push(dir.join(NAME));
        if let Some(up) = dir.parent() {
            out.push(up.join(NAME));
        }
    }
    if let Some(built) = option_env!("AXIO_HOST_LAUNCH_BUILT") {
        out.push(PathBuf::from(built));
    }
    let mut seen = Vec::new();
    out.retain(|p| {
        p.is_file() && !seen.contains(p) && {
            seen.push(p.clone());
            true
        }
    });
    out
}

/// Whether `launcher` is an installed one (root's): it starts listed hosts in namespaces
/// only.
pub fn installed(launcher: &Path) -> bool {
    fs::metadata(launcher).is_ok_and(|m| m.uid() == 0)
}

/// Runs `launcher --namespaces --check [-- program]`: `Ok` if a host (this `program`, if
/// given) can be started in namespaces here, else why not (the launcher's own words).
pub fn check(launcher: &Path, program: Option<&Path>) -> Result<(), String> {
    let mut command = std::process::Command::new(launcher);
    command.args(["--namespaces", "--check"]);
    if let Some(program) = program {
        command.arg("--").arg(program).arg(program);
    }
    let out = command
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("the launcher {}: {e}", launcher.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let line = said.lines().last().unwrap_or("").trim_start_matches("axio-host-launch: ").trim();
    Err(if line.is_empty() { format!("the launcher exited with {}", out.status) } else { line.to_owned() })
}
