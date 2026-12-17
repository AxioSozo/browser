//! The engine pin: which engine build the supervisor may start, and how.
//!
//! A pin file names one or more **whole directories** (an engine bundle, an application
//! directory) with the SHA-256 of every file in them, the executable to start, its
//! arguments, the variables it adds to the environment, and the profile files the shell
//! rewrites before every start. It is checked before every spawn:
//!
//! - every pinned file exists, is a plain file and has its digest;
//! - every pinned link (`links`, optional) exists with exactly its pinned text. A link must
//!   be relative and stay inside its root, and lead to a pinned file or a directory of the
//!   root (a macOS app's embedded framework: `Versions/Current -> A`, its top-level entries
//!   into `Versions/Current/`, which code signing requires);
//! - **nothing else is in a pinned directory**: no extra file (an engine reads loose files
//!   it finds, Gecko every preference file in `defaults/pref`), no other symbolic link, no
//!   special file;
//! - the executable, and every argument that names a file in a root, is a pinned file;
//! - the arguments come from the pin alone. The shell fills in only `{profile}` (the
//!   identity's profile directory) and `{rootN}` (the pinned directories).
//!
//! The pin keeps measurements and tests honest about which build ran. It is no defence
//! against a process of the same user, which could replace a file between the check and
//! the exec; a product checks the code signature as well.
//!
//! Format (`axio-engine-pin/1`, JSON):
//! ```text
//! { "format": "axio-engine-pin/1", "hash": "sha256-of-4m-pieces",
//!   "engine": "gecko", "variant": "product" | "test", "build_id": "...",
//!   "roots": [ { "root": "/abs/Firefox.app", "files": { "Contents/MacOS/firefox": "<hex>", ... },
//!                "links": { "Contents/Frameworks/X.framework/Versions/Current": "A", ... } },
//!              { "root": "/abs/app", "files": { "application.ini": "<hex>", ... } } ],
//!   "executable": { "root": 0, "path": "Contents/MacOS/firefox" },
//!   "arguments": [ "-app", "{root1}/application.ini", "-profile", "{profile}", "-no-remote" ],
//!   "environment": { "MOZ_CRASHREPORTER_DISABLE": "1" },
//!   "profile": { "remove": [ "prefs.js" ], "write": { "user.js": "..." } } }
//! ```
//! A file's digest is the SHA-256 over the SHA-256 digests of its 4 MiB pieces, so one large
//! library is hashed on all cores (the X3b embedder's `engine_pin.m` and `make_pin.py` use
//! the same scheme).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const FORMAT: &str = "axio-engine-pin/1";
pub const HASH: &str = "sha256-of-4m-pieces";
const PIECE: u64 = 4 << 20;
/// Files a pin may list in all its roots.
const MAX_FILES: usize = 200_000;

/// Whether the pinned application carries test hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variant {
    Product,
    Test,
}

/// One argument of the engine's command line.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Arg {
    Literal(String),
    /// `{profile}`: the whole argument.
    Profile,
}

/// Files the shell removes and writes in the profile directory before every start, so the
/// profile's own preference files never outrank the pinned defaults (a pin cannot cover a
/// profile).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileFiles {
    pub remove: Vec<String>,
    pub write: BTreeMap<String, String>,
}

/// A pin file that has been parsed; nothing on disk is checked yet.
#[derive(Clone, Debug)]
pub struct Pin {
    pub engine: String,
    pub variant: Variant,
    pub build_id: String,
    roots: Vec<(PathBuf, BTreeMap<String, String>)>,
    /// Per root: link name -> its text.
    links: Vec<BTreeMap<String, String>>,
    executable: (usize, String),
    arguments: Vec<Arg>,
    pub environment: BTreeMap<String, String>,
    pub profile: ProfileFiles,
}

/// A pin whose directories matched on disk.
#[derive(Clone, Debug)]
pub struct Verified {
    pub engine: String,
    pub variant: Variant,
    pub build_id: String,
    pub executable: PathBuf,
    arguments: Vec<Arg>,
    pub environment: BTreeMap<String, String>,
    pub profile: ProfileFiles,
    /// What hashing the directories cost.
    pub took: Duration,
    pub files: usize,
    pub bytes: u64,
}

impl Verified {
    /// argv for `profile` (argv[0] is the executable).
    pub fn argv(&self, profile: &Path) -> Vec<String> {
        let mut argv = vec![self.executable.to_string_lossy().into_owned()];
        argv.extend(self.arguments.iter().map(|arg| match arg {
            Arg::Literal(text) => text.clone(),
            Arg::Profile => profile.to_string_lossy().into_owned(),
        }));
        argv
    }
}

fn bad(what: &str) -> String {
    format!("pin_malformed: {what}")
}

fn string<'a>(value: &'a Value, what: &str) -> Result<&'a str, String> {
    value.as_str().ok_or_else(|| bad(what))
}

fn object<'a>(value: &'a Value, what: &str) -> Result<&'a serde_json::Map<String, Value>, String> {
    value.as_object().ok_or_else(|| bad(what))
}

fn only_keys(map: &serde_json::Map<String, Value>, allowed: &[&str], what: &str) -> Result<(), String> {
    match map.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(bad(&format!("unknown field {key} in {what}"))),
        None => Ok(()),
    }
}

/// A relative path inside a root: plain components only.
fn relative_ok(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && !path.ends_with('/')
        && Path::new(path).components().all(|c| matches!(c, Component::Normal(_)))
}

/// A file name in the profile directory: one plain component.
fn file_name_ok(name: &str) -> bool {
    relative_ok(name) && !name.contains('/')
}

/// Where link `name` (its text `target`) leads, resolved as the kernel does: component by
/// component from the link's directory, each link on the way replaced by its own text
/// before the next `..` applies (at most 8 links in all). `None` when it leaves the root
/// (absolute text, `..` above the root, or the root itself) or there are too many links.
fn link_resolves(name: &str, target: &str, links: &BTreeMap<String, String>) -> Option<String> {
    let text_ok = |t: &str| !t.is_empty() && t.len() <= 1024 && !t.contains('\0') && !t.starts_with('/');
    if !text_ok(target) {
        return None;
    }
    let mut at: Vec<String> = name.split('/').map(str::to_owned).collect();
    at.pop();
    let mut rest: std::collections::VecDeque<String> = target.split('/').map(str::to_owned).collect();
    let mut hops = 1;
    while let Some(part) = rest.pop_front() {
        match part.as_str() {
            "" | "." => {}
            ".." => {
                at.pop()?;
            }
            _ => {
                at.push(part);
                if let Some(text) = links.get(&at.join("/")) {
                    hops += 1;
                    if hops > 8 || !text_ok(text) {
                        return None;
                    }
                    at.pop();
                    for (i, p) in text.split('/').enumerate() {
                        rest.insert(i, p.to_owned());
                    }
                }
            }
        }
    }
    (!at.is_empty()).then(|| at.join("/"))
}

/// Checks a root's links against its files: each one relative and, resolved as the kernel
/// resolves it (through the other links), inside the root at a pinned file or a directory
/// holding one. A link never sits where a file is or a directory with pinned files.
fn links_ok(files: &BTreeMap<String, String>, links: &BTreeMap<String, String>) -> Result<(), String> {
    let is_dir = |path: &str| {
        let prefix = format!("{path}/");
        files.range(prefix.clone()..).next().is_some_and(|(name, _)| name.starts_with(&prefix))
    };
    for (name, target) in links {
        if !relative_ok(name) || files.contains_key(name) || is_dir(name) {
            return Err(bad(&format!("link entry {name}")));
        }
        let at = link_resolves(name, target, links).ok_or_else(|| bad(&format!("link {name} leaves its root")))?;
        if !(files.contains_key(&at) || is_dir(&at)) {
            return Err(bad(&format!("link {name} leads to nothing pinned")));
        }
    }
    Ok(())
}

fn hex_ok(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Variables the pin may not set: they choose code to load or move the engine's files, or
/// make an engine skip its own sandbox (WebKit skips bubblewrap under Snap and Flatpak, and
/// reads its kill switch and inspector servers from `WEBKIT_*`).
fn environment_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !name.starts_with("DYLD_")
        && !name.starts_with("LD_")
        && name != "SNAP"
        && !name.starts_with("SNAP_")
        && !name.starts_with("FLATPAK")
        && !name.starts_with("WEBKIT_")
        && !matches!(name, "HOME" | "PATH" | "TMPDIR" | "USER" | "LOGNAME")
}

impl Pin {
    pub fn parse(text: &[u8]) -> Result<Pin, String> {
        let value: Value = serde_json::from_slice(text).map_err(|_| bad("not JSON"))?;
        let top = object(&value, "top level")?;
        only_keys(
            top,
            &[
                "format",
                "hash",
                "engine",
                "variant",
                "build_id",
                "roots",
                "executable",
                "arguments",
                "environment",
                "profile",
            ],
            "pin",
        )?;
        if top.get("format").and_then(Value::as_str) != Some(FORMAT) {
            return Err(bad("format"));
        }
        if top.get("hash").and_then(Value::as_str) != Some(HASH) {
            return Err(bad("hash"));
        }
        let engine = string(top.get("engine").unwrap_or(&Value::Null), "engine")?;
        if engine.is_empty()
            || engine.len() > 32
            || !engine.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(bad("engine"));
        }
        let variant = match top.get("variant").and_then(Value::as_str) {
            Some("product") => Variant::Product,
            Some("test") => Variant::Test,
            _ => return Err(bad("variant")),
        };
        let build_id = string(top.get("build_id").unwrap_or(&Value::Null), "build_id")?;
        if build_id.is_empty() || build_id.len() > 64 {
            return Err(bad("build_id"));
        }

        let mut roots = Vec::new();
        let mut links = Vec::new();
        let mut count = 0usize;
        for (index, root) in top.get("roots").and_then(Value::as_array).ok_or_else(|| bad("roots"))?.iter().enumerate()
        {
            let root = object(root, "root")?;
            only_keys(root, &["root", "files", "links"], "root")?;
            let path = PathBuf::from(string(root.get("root").unwrap_or(&Value::Null), "root path")?);
            if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
                return Err(bad(&format!("root {index} is not an absolute plain path")));
            }
            let mut files = BTreeMap::new();
            for (name, digest) in object(root.get("files").unwrap_or(&Value::Null), "files")? {
                let digest = string(digest, "digest")?;
                if !relative_ok(name) || !hex_ok(digest) {
                    return Err(bad(&format!("file entry {name}")));
                }
                files.insert(name.clone(), digest.to_owned());
            }
            let mut root_links = BTreeMap::new();
            if let Some(map) = root.get("links") {
                for (name, target) in object(map, "links")? {
                    root_links.insert(name.clone(), string(target, "link")?.to_owned());
                }
            }
            links_ok(&files, &root_links)?;
            count += files.len() + root_links.len();
            roots.push((path, files));
            links.push(root_links);
        }
        if roots.is_empty() || roots.len() > 8 || count > MAX_FILES {
            return Err(bad("roots"));
        }
        for (a, (first, _)) in roots.iter().enumerate() {
            for (second, _) in &roots[a + 1..] {
                if first.starts_with(second) || second.starts_with(first) {
                    return Err(bad("roots overlap"));
                }
            }
        }

        let executable = object(top.get("executable").unwrap_or(&Value::Null), "executable")?;
        only_keys(executable, &["root", "path"], "executable")?;
        let root = executable.get("root").and_then(Value::as_u64).ok_or_else(|| bad("executable root"))? as usize;
        let path = string(executable.get("path").unwrap_or(&Value::Null), "executable path")?;
        if root >= roots.len() || !roots[root].1.contains_key(path) {
            return Err(bad("the executable is not a pinned file"));
        }

        let mut arguments = Vec::new();
        for argument in top.get("arguments").and_then(Value::as_array).ok_or_else(|| bad("arguments"))? {
            arguments.push(Self::argument(string(argument, "argument")?, &roots)?);
        }

        let mut environment = BTreeMap::new();
        if let Some(env) = top.get("environment") {
            for (name, value) in object(env, "environment")? {
                let value = string(value, "environment value")?;
                if !environment_name_ok(name) || value.contains('\0') || value.len() > 4096 {
                    return Err(bad(&format!("environment {name}")));
                }
                environment.insert(name.clone(), value.to_owned());
            }
        }

        let mut profile = ProfileFiles::default();
        if let Some(files) = top.get("profile") {
            let files = object(files, "profile")?;
            only_keys(files, &["remove", "write"], "profile")?;
            if let Some(remove) = files.get("remove") {
                for name in remove.as_array().ok_or_else(|| bad("profile remove"))? {
                    let name = string(name, "profile remove")?;
                    if !file_name_ok(name) {
                        return Err(bad("profile remove"));
                    }
                    profile.remove.push(name.to_owned());
                }
            }
            if let Some(write) = files.get("write") {
                for (name, text) in object(write, "profile write")? {
                    if !file_name_ok(name) {
                        return Err(bad("profile write"));
                    }
                    profile.write.insert(name.clone(), string(text, "profile text")?.to_owned());
                }
            }
        }

        Ok(Pin {
            engine: engine.to_owned(),
            variant,
            build_id: build_id.to_owned(),
            roots,
            links,
            executable: (root, path.to_owned()),
            arguments,
            environment,
            profile,
        })
    }

    /// `{profile}` as a whole argument, `{rootN}` or `{rootN}/<pinned file>` anywhere in an
    /// argument (for `--opt={root1}/x`), and no other braces.
    fn argument(text: &str, roots: &[(PathBuf, BTreeMap<String, String>)]) -> Result<Arg, String> {
        if text == "{profile}" {
            return Ok(Arg::Profile);
        }
        if text.contains('\0') || text.len() > 4096 {
            return Err(bad("argument"));
        }
        let mut out = String::new();
        let mut rest = text;
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            let close = after.find('}').ok_or_else(|| bad("argument braces"))?;
            let name = &after[..close];
            let index: usize = name
                .strip_prefix("root")
                .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|digits| digits.parse().ok())
                .filter(|index| *index < roots.len())
                .ok_or_else(|| bad("argument placeholder"))?;
            let tail = &after[close + 1..];
            let (root, files) = &roots[index];
            out.push_str(&root.to_string_lossy());
            // A path into a root must be a pinned file of it.
            if let Some(path) = tail.strip_prefix('/') {
                let end = path.find(['{', ',', ' ']).unwrap_or(path.len());
                if !files.contains_key(&path[..end]) {
                    return Err(bad("an argument names a file that is not pinned"));
                }
            }
            rest = tail;
        }
        if rest.contains('}') {
            return Err(bad("argument braces"));
        }
        out.push_str(rest);
        Ok(Arg::Literal(out))
    }

    /// Checks the pinned directories on disk.
    pub fn verify(&self) -> Result<Verified, String> {
        let began = Instant::now();
        let mut work = Vec::new(); // (path, piece, digest index)
        let mut expected = Vec::new(); // (path, name, digest, length, pieces, first piece index)
        let mut bytes = 0u64;
        for ((root, files), links) in self.roots.iter().zip(&self.links) {
            let canonical =
                fs::canonicalize(root).map_err(|_| format!("pin_mismatch: root missing: {}", root.display()))?;
            if canonical != *root {
                return Err(format!("pin_mismatch: root is not a canonical path: {}", root.display()));
            }
            let mut found = BTreeSet::new();
            let mut found_links = BTreeMap::new();
            walk(root, root, &mut found, &mut found_links)?;
            if let Some(extra) = found.iter().find(|name| !files.contains_key(*name)) {
                return Err(format!("pin_mismatch: file not in the pin: {extra}"));
            }
            for (name, target) in &found_links {
                match links.get(name) {
                    None => return Err(format!("pin_mismatch: not a plain file in a pinned directory: {name}")),
                    Some(pinned) if pinned != target => {
                        return Err(format!("pin_mismatch: pinned link changed: {name}"))
                    }
                    Some(_) => {}
                }
            }
            if let Some(missing) = links.keys().find(|name| !found_links.contains_key(*name)) {
                return Err(format!("pin_mismatch: pinned link missing: {missing}"));
            }
            for (name, digest) in files {
                if !found.contains(name) {
                    return Err(format!("pin_mismatch: pinned file missing: {name}"));
                }
                let path = root.join(name);
                let length = fs::symlink_metadata(&path)
                    .map_err(|_| format!("pin_mismatch: pinned file missing: {name}"))?
                    .len();
                bytes += length;
                let pieces = length.div_ceil(PIECE);
                expected.push((path.clone(), name.clone(), digest.clone(), length, pieces as usize, work.len()));
                for piece in 0..pieces {
                    work.push((path.clone(), piece, length));
                }
            }
        }

        let digests: Vec<Mutex<Option<[u8; 32]>>> = (0..work.len()).map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    let mut buffer = Vec::new();
                    loop {
                        let item = next.fetch_add(1, Ordering::Relaxed);
                        let Some((path, piece, length)) = work.get(item) else { break };
                        let offset = piece * PIECE;
                        let size = (length - offset.min(*length)).min(PIECE) as usize;
                        buffer.resize(size, 0);
                        // One descriptor per piece and only while it is read: an engine may
                        // have more files than a process may hold open. A file cut short
                        // while it is read ends in "changed", never in a fault.
                        let read = fs::File::open(path).and_then(|file| file.read_exact_at(&mut buffer, offset));
                        if read.is_ok() {
                            *digests[item].lock().expect("digest slot") = Some(Sha256::digest(&buffer).into());
                        }
                    }
                });
            }
        });

        for (path, name, digest, length, pieces, first) in &expected {
            // A file that grew while it was read would pass on its old length.
            if fs::symlink_metadata(path).map(|m| m.len()).ok() != Some(*length) {
                return Err(format!("pin_mismatch: pinned file changed: {name}"));
            }
            let mut whole = Sha256::new();
            for slot in &digests[*first..first + pieces] {
                match *slot.lock().expect("digest slot") {
                    Some(piece) => whole.update(piece),
                    None => return Err(format!("pin_mismatch: pinned file changed: {name}")),
                }
            }
            if hex(&whole.finalize()) != *digest {
                return Err(format!("pin_mismatch: pinned file changed: {name}"));
            }
        }

        let (root, path) = &self.executable;
        Ok(Verified {
            engine: self.engine.clone(),
            variant: self.variant,
            build_id: self.build_id.clone(),
            executable: self.roots[*root].0.join(path),
            arguments: self.arguments.clone(),
            environment: self.environment.clone(),
            profile: self.profile.clone(),
            took: began.elapsed(),
            files: expected.len(),
            bytes,
        })
    }
}

/// Lists the plain files under `dir` and its symbolic links (never followed, with their
/// text), refusing special files. Finder's `.DS_Store` is let through and never listed: no
/// engine reads a file of that name.
fn walk(
    root: &Path,
    dir: &Path,
    found: &mut BTreeSet<String>,
    links: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|_| format!("pin_mismatch: pinned directory unreadable: {}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|_| format!("pin_mismatch: pinned directory unreadable: {}", dir.display()))?;
        let path = entry.path();
        let kind = fs::symlink_metadata(&path)
            .map_err(|_| format!("pin_mismatch: unreadable: {}", path.display()))?
            .file_type();
        let relative = path.strip_prefix(root).map_err(|_| bad("walk"))?.to_string_lossy().into_owned();
        if kind.is_dir() {
            walk(root, &path, found, links)?;
        } else if kind.is_file() {
            if entry.file_name() != ".DS_Store" {
                found.insert(relative);
            }
        } else if kind.is_symlink() {
            let target = fs::read_link(&path).map_err(|_| format!("pin_mismatch: unreadable: {}", path.display()))?;
            let target = target.to_str().ok_or_else(|| format!("pin_mismatch: link text not UTF-8: {relative}"))?;
            links.insert(relative, target.to_owned());
        } else {
            return Err(format!("pin_mismatch: not a plain file in a pinned directory: {relative}"));
        }
        if found.len() + links.len() > MAX_FILES {
            return Err("pin_mismatch: too many files".into());
        }
    }
    Ok(())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The pin digest of one file (for tools and tests that write pins).
pub fn file_digest(path: &Path) -> std::io::Result<String> {
    let data = fs::read(path)?;
    let mut whole = Sha256::new();
    for piece in data.chunks(PIECE as usize) {
        whole.update(Sha256::digest(piece));
    }
    Ok(hex(&whole.finalize()))
}

/// Writes the `files` map of a root: every plain file under it, refusing what [`walk`]
/// refuses (for tools and tests). Its links: [`links`].
pub fn listing(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut found = BTreeSet::new();
    walk(root, root, &mut found, &mut BTreeMap::new())?;
    found.into_iter().map(|name| file_digest(&root.join(&name)).map(|d| (name, d)).map_err(|e| e.to_string())).collect()
}

/// The `links` map of a root, checked against its files as [`Pin::parse`] checks it (for
/// tools and tests).
pub fn links(root: &Path, files: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, String> {
    let mut links = BTreeMap::new();
    walk(root, root, &mut BTreeSet::new(), &mut links)?;
    links_ok(files, &links)?;
    Ok(links)
}
