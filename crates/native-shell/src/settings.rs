//! The shell's settings: a small typed store in the profile directory (`settings.json`).
//!
//! - **Typed, with defaults.** Every setting has a type, a range and a default. A value of
//!   the wrong type or out of range falls back to its default and is reported in
//!   [`Loaded::notes`]; it never stops the shell from starting. Unknown keys are dropped
//!   (and noted), so a value nobody reads never lingers.
//! - **Versioned.** The file carries `version`. An older file is migrated in memory and
//!   written back in the current version on the next save. A file of a **newer** version
//!   (a newer shell ran this profile) is read as far as this shell understands it and is
//!   never overwritten: [`SettingsStore::save`] refuses (`newer_version`), so a downgrade
//!   loses nothing.
//! - **No secrets.** Nothing here is secret, by type: there is no field for a password, a
//!   token or a key (D9: those live in the OS keychain). A search template with userinfo
//!   (`https://user:pw@…`) is refused, because that would be one.
//! - **Atomic and private.** Saved as a new file (`O_EXCL`, mode 0600, no symlink
//!   followed), synced, then renamed over the old one. A file that is not JSON is moved
//!   aside to `settings.json.bad` and the defaults apply.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::origin;

/// The settings file's current version.
///
/// Version 2 records an explicit Gecko preference. Versions 0 and 1 used
/// `"gecko"` for the default before the user chose an engine. Other choices
/// can still be saved as version 1. Omitting an unset choice lets earlier
/// versions read and save the file without reporting a malformed value.
pub const SETTINGS_VERSION: u64 = 2;
/// The oldest version that can say everything except an explicit Gecko choice.
const SETTINGS_VERSION_COMPAT: u64 = 1;
/// A settings file larger than this is not read (it is not one this shell wrote).
const MAX_FILE: u64 = 64 * 1024;
const FILE: &str = "settings.json";

/// An engine the user chose for new tabs ([`Settings::default_engine`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineChoice {
    Gecko,
    Chromium,
    WebKit,
}

impl EngineChoice {
    pub fn name(self) -> &'static str {
        match self {
            EngineChoice::Gecko => "gecko",
            EngineChoice::Chromium => "chromium",
            EngineChoice::WebKit => "webkit",
        }
    }
    pub fn from_name(name: &str) -> Option<EngineChoice> {
        match name {
            "gecko" => Some(EngineChoice::Gecko),
            "chromium" => Some(EngineChoice::Chromium),
            "webkit" => Some(EngineChoice::WebKit),
            _ => None,
        }
    }
}

/// Where typed text that is not an address goes. Only a template: the shell builds the
/// address and the engine loads it like any typed address. The shell itself never calls it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchProvider {
    pub name: String,
    /// An `https` address with `{query}` once, in its query or fragment.
    pub template: String,
}

impl SearchProvider {
    /// The address that searches `text`: `{query}` replaced by `text`, form-encoded.
    pub fn address(&self, text: &str) -> String {
        self.template.replacen("{query}", &form_encode(text), 1)
    }

    fn valid(&self) -> bool {
        let name_ok =
            !self.name.is_empty() && self.name.chars().count() <= 64 && !self.name.chars().any(char::is_control);
        name_ok && valid_template(&self.template)
    }
}

/// The search template rules: `https`, a canonical address once `{query}` is filled in,
/// `{query}` exactly once and after the path, no userinfo (a secret in an address).
pub fn valid_template(template: &str) -> bool {
    if template.len() > 1024 || template.matches("{query}").count() != 1 || !template.starts_with("https://") {
        return false;
    }
    let at = template.find("{query}").expect("counted");
    let Some(tail) = template.find(['?', '#']) else { return false };
    if at < tail {
        return false;
    }
    let filled = template.replacen("{query}", "q", 1);
    // The parser drops userinfo from `display`: equal means there was none.
    origin::parse(&filled).is_some_and(|a| a.display == filled && a.https)
}

/// `application/x-www-form-urlencoded`: unreserved bytes as they are, space as `+`, every
/// other byte of the UTF-8 text percent-encoded.
pub fn form_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub search: SearchProvider,
    /// What a new tab loads: `about:blank` or a canonical `http(s)` address.
    pub homepage: String,
    /// Reopen the last session's tabs at start (only the visible one loads).
    pub restore_session: bool,
    /// Discard a hidden tab after this many seconds (ADR-5). `None`: never by time. There
    /// is deliberately no fixed default yet (ADR-5: "do not ship a fixed 30 s default").
    pub discard_hidden_after_s: Option<u32>,
    pub suggest_history: bool,
    pub suggest_open_tabs: bool,
    /// 1..=12.
    pub max_suggestions: u8,
    /// The engine new tabs open in, if the user chose one. `None`: nothing chosen, new tabs
    /// open in the first engine this copy runs. Never set without a user's choice: a newly
    /// available engine (Gecko) must not take over new tabs on its own.
    pub default_engine: Option<EngineChoice>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            search: SearchProvider { name: "DuckDuckGo".into(), template: "https://duckduckgo.com/?q={query}".into() },
            homepage: "about:blank".into(),
            restore_session: true,
            discard_hidden_after_s: None,
            suggest_history: true,
            suggest_open_tabs: true,
            max_suggestions: 8,
            default_engine: None,
        }
    }
}

impl Settings {
    /// The settings as a JSON object, in the oldest version that says them (see
    /// [`SETTINGS_VERSION`]): version 2 only for an explicit Gecko choice.
    pub fn to_json(&self) -> Value {
        let version =
            if self.default_engine == Some(EngineChoice::Gecko) { SETTINGS_VERSION } else { SETTINGS_VERSION_COMPAT };
        let mut settings = json!({
            "version": version,
            "search": {"name": self.search.name, "template": self.search.template},
            "homepage": self.homepage,
            "restore_session": self.restore_session,
            "discard_hidden_after_s": self.discard_hidden_after_s,
            "suggest_history": self.suggest_history,
            "suggest_open_tabs": self.suggest_open_tabs,
            "max_suggestions": self.max_suggestions,
        });
        // Older versions also understand absence, but report a null choice as malformed.
        if let Some(engine) = self.default_engine {
            settings["default_engine"] = json!(engine.name());
        }
        settings
    }

    /// Reads a settings object of any version up to this one, migrating older ones. Values
    /// that are wrong keep their defaults; each is noted.
    pub fn from_json(value: &Value) -> (Settings, u64, Vec<String>) {
        let mut notes = Vec::new();
        let mut out = Settings::default();
        let Some(object) = value.as_object() else {
            notes.push("not_an_object".into());
            return (out, SETTINGS_VERSION, notes);
        };
        let mut object = object.clone();
        let version = match object.remove("version") {
            None => 0,
            Some(Value::Number(n)) if n.as_u64().is_some() => n.as_u64().expect("checked"),
            Some(_) => {
                notes.push("bad_version".into());
                0
            }
        };
        if version == 0 {
            migrate_v0(&mut object, &mut notes);
        }
        if let Some(search) = object.remove("search") {
            let provider = search.as_object().and_then(|s| {
                Some(SearchProvider {
                    name: s.get("name")?.as_str()?.to_owned(),
                    template: s.get("template")?.as_str()?.to_owned(),
                })
            });
            match provider.filter(SearchProvider::valid) {
                Some(provider) => out.search = provider,
                None => notes.push("bad_search".into()),
            }
        }
        take(&mut object, "homepage", &mut notes, |v| {
            v.as_str()
                .filter(|h| *h == "about:blank" || origin::parse(h).is_some_and(|a| a.display == *h))
                .map(|h| out.homepage = h.to_owned())
        });
        take(&mut object, "restore_session", &mut notes, |v| v.as_bool().map(|b| out.restore_session = b));
        take(&mut object, "discard_hidden_after_s", &mut notes, |v| match v {
            Value::Null => {
                out.discard_hidden_after_s = None;
                Some(())
            }
            v => v.as_u64().filter(|s| (10..=86_400).contains(s)).map(|s| out.discard_hidden_after_s = Some(s as u32)),
        });
        take(&mut object, "suggest_history", &mut notes, |v| v.as_bool().map(|b| out.suggest_history = b));
        take(&mut object, "suggest_open_tabs", &mut notes, |v| v.as_bool().map(|b| out.suggest_open_tabs = b));
        take(&mut object, "max_suggestions", &mut notes, |v| {
            v.as_u64().filter(|n| (1..=12).contains(n)).map(|n| out.max_suggestions = n as u8)
        });
        take(&mut object, "default_engine", &mut notes, |v| match v {
            Value::Null => {
                out.default_engine = None;
                Some(())
            }
            // Up to version 1, "gecko" was the default written for "nothing chosen".
            v => v.as_str().and_then(EngineChoice::from_name).map(|e| {
                out.default_engine = (e != EngineChoice::Gecko || version >= 2).then_some(e);
            }),
        });
        for key in object.keys() {
            notes.push(format!("unknown_{key}"));
        }
        (out, version, notes)
    }
}

/// Takes `key` if present; `apply` returns `None` when the value is wrong (default kept).
fn take(object: &mut Map<String, Value>, key: &str, notes: &mut Vec<String>, apply: impl FnOnce(&Value) -> Option<()>) {
    if let Some(value) = object.remove(key) {
        if apply(&value).is_none() {
            notes.push(format!("bad_{key}"));
        }
    }
}

/// Version 0 (the M1 prototype's file, no `version`): the search address was `search_url`
/// with `%s` for the query, and `restore` meant `restore_session`.
fn migrate_v0(object: &mut Map<String, Value>, notes: &mut Vec<String>) {
    if let Some(url) = object.remove("search_url") {
        match url.as_str() {
            Some(url) if url.matches("%s").count() == 1 => {
                let template = url.replacen("%s", "{query}", 1);
                object.insert("search".into(), json!({"name": "Custom", "template": template}));
            }
            _ => notes.push("bad_search_url".into()),
        }
    }
    if let Some(restore) = object.remove("restore") {
        object.insert("restore_session".into(), restore);
    }
}

/// What [`SettingsStore::load`] found.
#[derive(Clone, Debug)]
pub struct Loaded {
    /// The version of the file read (0: none, or the prototype's).
    pub version: u64,
    /// Values that were wrong, keys this version does not know, a file moved aside.
    pub notes: Vec<String>,
}

/// The settings of one profile directory.
pub struct SettingsStore {
    path: PathBuf,
    settings: Settings,
    /// A newer shell wrote the file: never overwrite it.
    read_only: bool,
}

impl SettingsStore {
    /// Reads `<profile>/settings.json`; a missing file gives the defaults.
    pub fn load(profile: &Path) -> io::Result<(SettingsStore, Loaded)> {
        let path = profile.join(FILE);
        let mut notes = Vec::new();
        let text = match read_bounded(&path, MAX_FILE) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                notes.push("too_large".into());
                None
            }
            Err(error) => return Err(error),
        };
        let parsed = text.as_deref().map(serde_json::from_str::<Value>);
        let (settings, version) = match parsed {
            None => (Settings::default(), 0),
            Some(Ok(value)) => {
                let (settings, version, more) = Settings::from_json(&value);
                notes.extend(more);
                (settings, version)
            }
            Some(Err(_)) => {
                notes.push("not_json".into());
                let _ = fs::rename(&path, profile.join(format!("{FILE}.bad")));
                (Settings::default(), 0)
            }
        };
        let read_only = version > SETTINGS_VERSION;
        if read_only {
            notes.push("newer_version".into());
        }
        Ok((SettingsStore { path, settings, read_only }, Loaded { version, notes }))
    }

    pub fn get(&self) -> &Settings {
        &self.settings
    }

    /// Changes the settings in memory; [`SettingsStore::save`] writes them. A change that
    /// breaks a rule (a bad search template) is refused and nothing changes.
    pub fn set(&mut self, settings: Settings) -> Result<(), &'static str> {
        let (checked, _, notes) = Settings::from_json(&settings.to_json());
        if !notes.is_empty() || checked != settings {
            return Err("invalid_settings");
        }
        self.settings = settings;
        Ok(())
    }

    /// Commit one user choice. Never carry a failed write into the next
    /// unrelated change, even if the storage problem has cleared by then.
    pub fn commit(&mut self, settings: Settings) -> io::Result<()> {
        let previous = self.settings.clone();
        self.set(settings).map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))?;
        if let Err(error) = self.save() {
            self.settings = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn save(&self) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::other("newer_version"));
        }
        let text = serde_json::to_string_pretty(&self.settings.to_json()).expect("json") + "\n";
        write_atomic(&self.path, text.as_bytes())
    }
}

/// Reads a file of at most `max` bytes without following a symlink.
pub(crate) fn read_bounded(path: &Path, max: u64) -> io::Result<String> {
    let file = fs::OpenOptions::new().read(true).custom_flags(libc_o_nofollow()).open(path)?;
    if file.metadata()?.len() > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    let mut text = String::new();
    file.take(max + 1).read_to_string(&mut text)?;
    if text.len() as u64 > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    Ok(text)
}

/// A new file next to `path` (`O_EXCL`, 0600, no symlink followed), synced, renamed over it.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("no directory"))?;
    fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| io::Error::other("bad name"))?;
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut file =
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc_o_nofollow()).open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)
}

/// `O_NOFOLLOW` from libc: its value differs by architecture (x86_64 Linux `0x20000`,
/// aarch64 Linux `0x8000`, where `0x20000` is `O_LARGEFILE`; macOS `0x100`), so it is
/// never written out here (review finding 8).
const fn libc_o_nofollow() -> i32 {
    libc::O_NOFOLLOW
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review finding 8: no symlink is followed, by read or by write, on any target (the
    /// flag is libc's own for the target this is built for).
    #[test]
    fn no_symlink_is_followed() {
        assert_eq!(libc_o_nofollow(), libc::O_NOFOLLOW);
        let d = dir("symlink");
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let target = d.join("elsewhere.json");
        fs::write(&target, "{}").unwrap();
        let link = d.join("settings.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = read_bounded(&link, 1024).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP), "{err}");
        // The temporary file of a write is not followed either.
        let name = format!(".settings.json.{}.tmp", std::process::id());
        let planted = d.join("planted");
        std::os::unix::fs::symlink(&planted, d.join(&name)).unwrap();
        write_atomic(&link, b"{}").unwrap();
        assert!(!planted.exists(), "the write went through a planted symlink");
        assert_eq!(fs::read_to_string(&target).unwrap(), "{}");
    }

    fn dir(what: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("axio-settings-{}-{what}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn failed_default_change_does_not_leak_into_a_later_search_change() {
        let d = dir("failed-choice");
        let (mut store, _) = SettingsStore::load(&d).unwrap();
        let initial = store.get().clone();
        let mut next = initial.clone();
        next.default_engine = Some(EngineChoice::Chromium);
        // A directory cannot be replaced by the file. Fail the real rename
        // without filling a disk or changing permissions.
        fs::create_dir(d.join(FILE)).unwrap();
        assert!(store.commit(next).is_err());
        assert_eq!(store.get(), &initial);
        fs::remove_dir(d.join(FILE)).unwrap();
        let mut second = store.get().clone();
        second.search.name = "Example".into();
        second.search.template = "https://example.org/?q={query}".into();
        store.commit(second.clone()).unwrap();
        let (reopened, _) = SettingsStore::load(&d).unwrap();
        assert_eq!(reopened.get(), &second);
        assert_eq!(reopened.get().default_engine, initial.default_engine);
    }

    #[test]
    fn defaults_save_and_load_round_trip() {
        let d = dir("roundtrip");
        let (mut store, loaded) = SettingsStore::load(&d).unwrap();
        assert_eq!((loaded.version, loaded.notes.len()), (0, 0));
        assert_eq!(store.get(), &Settings::default());
        let s = Settings {
            max_suggestions: 5,
            discard_hidden_after_s: Some(600),
            default_engine: Some(EngineChoice::WebKit),
            ..Settings::default()
        };
        store.set(s.clone()).unwrap();
        store.save().unwrap();
        let (again, loaded) = SettingsStore::load(&d).unwrap();
        assert_eq!((again.get(), loaded.version, loaded.notes.len()), (&s, SETTINGS_VERSION_COMPAT, 0));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(d.join(FILE)).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn wrong_values_keep_their_defaults_and_unknown_keys_are_dropped() {
        let v = json!({"version": 1, "max_suggestions": 99, "restore_session": "yes", "homepage": "javascript:x",
            "discard_hidden_after_s": 1, "default_engine": "trident", "api_token": "x", "suggest_history": false});
        let (s, _, notes) = Settings::from_json(&v);
        assert_eq!(s.max_suggestions, 8);
        assert!(s.restore_session && s.homepage == "about:blank" && s.discard_hidden_after_s.is_none());
        assert!(!s.suggest_history);
        for note in [
            "bad_max_suggestions",
            "bad_restore_session",
            "bad_homepage",
            "bad_discard_hidden_after_s",
            "bad_default_engine",
            "unknown_api_token",
        ] {
            assert!(notes.iter().any(|n| n == note), "{note}: {notes:?}");
        }
    }

    #[test]
    fn version_0_migrates_and_a_newer_file_is_never_overwritten() {
        let (s, version, notes) =
            Settings::from_json(&json!({"search_url": "https://search.test/?q=%s", "restore": false}));
        assert_eq!((version, notes.len()), (0, 0));
        assert_eq!(s.search.template, "https://search.test/?q={query}");
        assert!(!s.restore_session);
        let d = dir("newer");
        fs::write(d.join(FILE), r#"{"version": 9, "max_suggestions": 3, "future": 1}"#).unwrap();
        let (store, loaded) = SettingsStore::load(&d).unwrap();
        assert_eq!(store.get().max_suggestions, 3);
        assert!(loaded.notes.iter().any(|n| n == "newer_version"));
        assert!(store.save().is_err());
        assert!(fs::read_to_string(d.join(FILE)).unwrap().contains("future"));
        // Not JSON: moved aside, defaults.
        let d = dir("bad");
        fs::write(d.join(FILE), "{nope").unwrap();
        let (store, loaded) = SettingsStore::load(&d).unwrap();
        assert_eq!(store.get(), &Settings::default());
        assert!(loaded.notes.contains(&"not_json".into()) && d.join("settings.json.bad").exists());
    }

    #[test]
    fn search_templates_carry_no_secret_and_queries_are_encoded() {
        assert!(valid_template("https://duckduckgo.com/?q={query}"));
        assert!(valid_template("https://s.test/search#q={query}"));
        for bad in [
            "http://s.test/?q={query}",
            "https://user:pw@s.test/?q={query}",
            "https://s.test/{query}",
            "https://{query}.test/?x",
            "https://s.test/?q={query}&r={query}",
            "https://s.test/?q=",
            "javascript:{query}",
        ] {
            assert!(!valid_template(bad), "{bad}");
        }
        let p = Settings::default().search;
        assert_eq!(p.address("a b&c=d/é"), "https://duckduckgo.com/?q=a+b%26c%3Dd%2F%C3%A9");
        let mut store = SettingsStore::load(&dir("set")).unwrap().0;
        let mut s = Settings::default();
        s.search.template = "https://user:pw@s.test/?q={query}".into();
        assert_eq!(store.set(s), Err("invalid_settings"));
    }
}
