//! The saved engine for new tabs: nothing chosen stays nothing chosen, so an engine that
//! becomes available (Gecko next to WebKit and Chromium) never takes over new tabs on its
//! own, while a user's explicit Gecko choice survives a save and a restart.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use native_shell::settings::{EngineChoice, Settings, SettingsStore, SETTINGS_VERSION};
use serde_json::{json, Value};

struct TestDir(PathBuf);

impl std::ops::Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn dir(what: &str) -> TestDir {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("axio-default-engine-{}-{what}-{id}", std::process::id()));
    fs::create_dir(&d).unwrap();
    TestDir(d)
}

fn saved(d: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(d.join("settings.json")).unwrap()).unwrap()
}

#[test]
fn a_new_profile_has_no_engine_chosen() {
    assert_eq!(Settings::default().default_engine, None);
    let d = dir("new");
    let (store, loaded) = SettingsStore::load(&d).unwrap();
    assert_eq!((store.get().default_engine, loaded.notes.len()), (None, 0));
    // Saving it (any other change) still says "nothing chosen", in the old version.
    store.save().unwrap();
    let file = saved(&d);
    assert_eq!((file["version"].as_u64(), file.get("default_engine")), (Some(1), None), "{file:#}");
    assert_eq!(SettingsStore::load(&d).unwrap().0.get().default_engine, None);
}

#[test]
fn a_legacy_gecko_is_nothing_chosen_and_keeps_everything_else() {
    // What the shell wrote before: Gecko as the default, next to the user's own values.
    for legacy in [
        json!({"version": 1, "default_engine": "gecko", "max_suggestions": 4, "restore_session": false,
            "search": {"name": "Example", "template": "https://example.org/?q={query}"}}),
        json!({"default_engine": "gecko", "max_suggestions": 4, "restore": false,
            "search_url": "https://example.org/?q=%s"}),
        json!({"version": 1, "max_suggestions": 4, "restore_session": false,
            "search": {"name": "Example", "template": "https://example.org/?q={query}"}}),
    ] {
        let d = dir("legacy");
        fs::write(d.join("settings.json"), legacy.to_string()).unwrap();
        let (mut store, loaded) = SettingsStore::load(&d).unwrap();
        assert!(loaded.notes.is_empty(), "{legacy}: {:?}", loaded.notes);
        let s = store.get().clone();
        assert_eq!(s.default_engine, None, "{legacy}");
        assert_eq!((s.max_suggestions, s.restore_session), (4, false), "{legacy}");
        assert_eq!(s.search.template, "https://example.org/?q={query}", "{legacy}");
        // An unrelated change is saved without inventing an engine choice.
        let mut next = s.clone();
        next.suggest_history = false;
        store.commit(next.clone()).unwrap();
        let file = saved(&d);
        assert_eq!((file["version"].as_u64(), file.get("default_engine")), (Some(1), None), "{file:#}");
        assert_eq!(SettingsStore::load(&d).unwrap().0.get(), &next);
    }
}

#[test]
fn an_explicit_gecko_choice_survives_save_and_restart() {
    let d = dir("gecko");
    let (mut store, _) = SettingsStore::load(&d).unwrap();
    let mut s = store.get().clone();
    s.default_engine = Some(EngineChoice::Gecko);
    store.commit(s.clone()).unwrap();
    let file = saved(&d);
    assert_eq!((file["version"].as_u64(), file["default_engine"].as_str()), (Some(SETTINGS_VERSION), Some("gecko")));
    let (again, loaded) = SettingsStore::load(&d).unwrap();
    assert_eq!((again.get(), loaded.notes.len()), (&s, 0));
    // Choosing another engine afterwards goes back to the old version: nothing is lost.
    let mut back = s.clone();
    back.default_engine = Some(EngineChoice::WebKit);
    let (mut again, _) = SettingsStore::load(&d).unwrap();
    again.commit(back.clone()).unwrap();
    assert_eq!(saved(&d)["version"].as_u64(), Some(1));
    assert_eq!(SettingsStore::load(&d).unwrap().0.get(), &back);
}

#[test]
fn webkit_and_chromium_choices_read_the_same_in_every_version() {
    for (name, choice) in [("webkit", EngineChoice::WebKit), ("chromium", EngineChoice::Chromium)] {
        for version in [json!(null), json!(1), json!(2)] {
            let mut v = json!({"default_engine": name});
            if !version.is_null() {
                v["version"] = version.clone();
            }
            let (s, _, notes) = Settings::from_json(&v);
            assert_eq!((s.default_engine, notes.len()), (Some(choice), 0), "{v}");
        }
    }
    // Explicitly nothing chosen, in any version.
    for v in [json!({"version": 1, "default_engine": null}), json!({"version": 2, "default_engine": null})] {
        let (s, _, notes) = Settings::from_json(&v);
        assert_eq!((s.default_engine, notes.len()), (None, 0), "{v}");
    }
    // A wrong value keeps "nothing chosen", never Gecko.
    let (s, _, notes) = Settings::from_json(&json!({"version": 2, "default_engine": "trident"}));
    assert_eq!(s.default_engine, None);
    assert!(notes.iter().any(|n| n == "bad_default_engine"), "{notes:?}");
}

#[test]
fn a_file_from_a_newer_shell_is_still_never_overwritten() {
    let d = dir("newer");
    fs::write(d.join("settings.json"), r#"{"version": 3, "default_engine": "gecko"}"#).unwrap();
    let (store, loaded) = SettingsStore::load(&d).unwrap();
    assert_eq!(store.get().default_engine, Some(EngineChoice::Gecko));
    assert!(loaded.notes.iter().any(|n| n == "newer_version"));
    assert!(store.save().is_err());
}
