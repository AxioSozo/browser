//! Fixed diagnostic protocol for two 161.0.1 roles. The application supplies
//! all paths. Nothing from this record is used as a path or a switch name.
use std::ffi::CString;
use std::path::Path;

pub(super) const SIZE: usize = 84;
const START: u32 = u32::from_le_bytes(*b"AXP1");
const RELEASE: u32 = u32::from_le_bytes(*b"AXQ1");
const RETIRE: u32 = u32::from_le_bytes(*b"AXQ2");
const STOP: u32 = u32::from_le_bytes(*b"AXS2");
const NO_JIT: u32 = 1;
const GRE_OMNI: u32 = 2;
const PROFILE: u32 = 4;
const APP_DIR: u32 = 8;
const NOT_BROWSER: u32 = 16;
const LIMIT: u32 = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Role {
    Content,
    Rdd,
}

impl Role {
    pub fn mark(self) -> u8 {
        match self {
            Self::Content => b'C',
            Self::Rdd => b'R',
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::Rdd => "rdd",
        }
    }
}

#[derive(Debug)]
pub(super) struct Start {
    pub role: Role,
    pub child: u32,
    port: u32,
    flags: u32,
    prefs: u32,
    map: u32,
    js: u32,
    channel: String,
    build: String,
}

#[derive(Debug)]
pub(super) enum Request {
    Start(Start),
    Release(Role, u32, Release),
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum Release {
    // Older builds retain a second raw handle in ContentParent.
    Keep,
    Retire,
    StopContent,
}

impl Release {
    pub fn ack(self, child: u32) -> [u8; 16] {
        let tag = match self {
            Self::Keep => RELEASE,
            Self::Retire => RETIRE,
            Self::StopContent => STOP,
        };
        let mut reply = [0; 16];
        reply[..4].copy_from_slice(&tag.to_le_bytes());
        reply[4..8].copy_from_slice(&child.to_le_bytes());
        reply
    }
}

pub(super) fn reply(child: u32, pid: i32, version: i32) -> [u8; 16] {
    let mut response = [0; 16];
    response[..4].copy_from_slice(&START.to_le_bytes());
    response[4..8].copy_from_slice(&child.to_le_bytes());
    response[8..12].copy_from_slice(&pid.to_le_bytes());
    response[12..].copy_from_slice(&version.to_le_bytes());
    response
}

// Only for a validated ordinary content request that could not be admitted.
// No process exists. The sentinel cannot serve as a process identity.
pub(super) fn busy(child: u32) -> [u8; 16] {
    reply(child, 0, i32::from_le_bytes(*b"AXC1"))
}

pub(super) fn parse(b: &[u8; SIZE], expected_build: &str) -> Result<Request, &'static str> {
    let word = |n: usize| u32::from_le_bytes(b[n..n + 4].try_into().unwrap());
    let role = match word(4) {
        1 => Role::Content,
        2 => Role::Rdd,
        _ => return Err("unsupported_role"),
    };
    let child = word(8);
    if child == 0 || child > i32::MAX as u32 {
        return Err("invalid_child");
    }
    if matches!(word(0), RELEASE | RETIRE | STOP) {
        if b[12..].iter().any(|v| *v != 0) {
            return Err("invalid_release_data");
        }
        let action = match word(0) {
            RELEASE => Release::Keep,
            RETIRE => Release::Retire,
            STOP if role == Role::Content => Release::StopContent,
            _ => return Err("invalid_release_role"),
        };
        return Ok(Request::Release(role, child, action));
    }
    if word(0) != START || word(12) > i32::MAX as u32 {
        return Err("invalid_message");
    }
    let flags = word(16);
    let common = APP_DIR | PROFILE;
    if flags & common != common
        || flags & !(common | GRE_OMNI | NO_JIT | NOT_BROWSER) != 0
        || (role == Role::Rdd && (flags != common || word(28) != 0))
    {
        return Err("invalid_configuration");
    }
    if !(1..=LIMIT).contains(&word(20)) || !(1..=LIMIT).contains(&word(24)) || word(28) > LIMIT {
        return Err("invalid_size");
    }
    for (i, &v) in b[32..70].iter().enumerate() {
        let valid = match i {
            0 => v == b'{',
            37 => v == b'}',
            9 | 14 | 19 | 24 => v == b'-',
            _ => v.is_ascii_hexdigit(),
        };
        if !valid {
            return Err("invalid_channel");
        }
    }
    if !b[70..].iter().all(u8::is_ascii_digit) || b[70..] != *expected_build.as_bytes() {
        return Err("wrong_build");
    }
    Ok(Request::Start(Start {
        role,
        child,
        port: word(12),
        flags,
        prefs: word(20),
        map: word(24),
        js: word(28),
        channel: std::str::from_utf8(&b[32..70]).unwrap().into(),
        build: expected_build.into(),
    }))
}

impl Start {
    pub fn arguments(
        &self,
        root: &Path,
        app: &Path,
        profile: &Path,
        parent: i32,
    ) -> Result<Vec<CString>, &'static str> {
        if parent <= 1 {
            return Err("invalid_parent");
        }
        let mut args = Vec::<String>::new();
        let content = self.role == Role::Content;
        if content {
            args.push(if self.flags & NOT_BROWSER == 0 { "-isForBrowser" } else { "-notForBrowser" }.into());
        }
        args.extend([
            "-prefsHandle".into(),
            format!("0:{}", self.prefs),
            "-prefMapHandle".into(),
            format!("1:{}", self.map),
        ]);
        if self.js > 0 {
            args.extend(["-jsInitHandle".into(), format!("2:{}", self.js)]);
        }
        if self.flags & NO_JIT != 0 {
            args.push("-disableJit".into());
        }
        // Mandatory, generated locally. No alternate level, audio, window
        // server, file access or testing read paths in this offline build.
        args.extend(["-sbStartup".into(), "-sbAppPath".into(), root.display().to_string()]);
        if content {
            args.extend(["-sbLevel".into(), "3".into()]);
        }
        args.extend([
            "-parentBuildID".into(),
            self.build.clone(),
            "-ipcPort".into(),
            if self.js > 0 { "3" } else { "2" }.into(),
            "-initialChannelId".into(),
            self.channel.clone(),
            "-parentPid".into(),
            parent.to_string(),
        ]);
        if self.flags & GRE_OMNI != 0 {
            args.extend(["-greomni".into(), root.join("Contents/Resources/omni.ja").display().to_string()]);
        }
        args.extend([
            "-appDir".into(),
            app.display().to_string(),
            "-profile".into(),
            profile.display().to_string(),
            format!("org.mozilla.machname.{}", self.port),
            self.child.to_string(),
            if content { "tab" } else { "rdd" }.into(),
        ]);
        args.into_iter().map(|arg| CString::new(arg).map_err(|_| "invalid_arg")).collect()
    }
}
