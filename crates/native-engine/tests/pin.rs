//! The pin: whole directories, the executable and arguments from the pin, nothing else.

mod support;

use std::fs;
use std::os::unix::fs::symlink;

use native_engine::pin::{self, Pin, ProfileFiles, Variant};
use native_engine::supervisor::write_pin;
use native_engine::{Refusal, Supervisor};
use sha2::{Digest, Sha256};
use support::*;

fn tree() -> std::path::PathBuf {
    let dir = scratch("tree");
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::create_dir_all(dir.join("app/defaults/pref")).unwrap();
    fs::write(dir.join("bin/engine"), b"#!/bin/sh\n").unwrap();
    fs::write(dir.join("app/application.ini"), b"[App]\n").unwrap();
    fs::write(dir.join("app/defaults/pref/prefs.js"), b"pref('a', 1);\n").unwrap();
    dir
}

fn pin_of(dir: &std::path::Path, arguments: &[&str]) -> Pin {
    let out = dir.with_extension("pin.json");
    write_pin(
        &out,
        "gecko",
        Variant::Product,
        "b1",
        &[dir.to_path_buf()],
        (0, "bin/engine"),
        arguments,
        &[],
        &ProfileFiles::default(),
    )
    .unwrap();
    Pin::parse(&fs::read(&out).unwrap()).unwrap()
}

#[test]
fn a_pinned_tree_verifies_and_gives_the_pinned_argv() {
    let dir = tree();
    let pin = pin_of(&dir, &["-app", "{root0}/app/application.ini", "-profile", "{profile}", "-no-remote"]);
    let verified = pin.verify().unwrap();
    assert_eq!(verified.files, 3);
    let argv = verified.argv(std::path::Path::new("/p/rofile"));
    assert_eq!(
        argv,
        vec![
            dir.join("bin/engine").to_string_lossy().into_owned(),
            "-app".into(),
            dir.join("app/application.ini").to_string_lossy().into_owned(),
            "-profile".into(),
            "/p/rofile".into(),
            "-no-remote".into(),
        ]
    );
}

#[test]
fn an_extra_file_a_changed_file_a_missing_file_and_a_link_are_refused() {
    let dir = tree();
    let pin = pin_of(&dir, &[]);
    // A loose preference file the engine would read.
    fs::write(dir.join("app/defaults/pref/zz-extra.js"), b"pref('network.proxy.allow_bypass', true);\n").unwrap();
    assert!(pin.verify().unwrap_err().contains("file not in the pin: app/defaults/pref/zz-extra.js"));
    fs::remove_file(dir.join("app/defaults/pref/zz-extra.js")).unwrap();
    pin.verify().unwrap();

    fs::write(dir.join("app/application.ini"), b"[App]\nchanged\n").unwrap();
    assert!(pin.verify().unwrap_err().contains("pinned file changed: app/application.ini"));
    fs::write(dir.join("app/application.ini"), b"[App]\n").unwrap();

    // Same size, other bytes.
    fs::write(dir.join("bin/engine"), b"#!/bin/zz\n").unwrap();
    assert!(pin.verify().unwrap_err().contains("pinned file changed: bin/engine"));
    fs::write(dir.join("bin/engine"), b"#!/bin/sh\n").unwrap();

    fs::rename(dir.join("app/application.ini"), dir.join("app.ini")).unwrap();
    let error = pin.verify().unwrap_err();
    assert!(error.contains("pinned file missing") || error.contains("not in the pin"), "{error}");
    fs::rename(dir.join("app.ini"), dir.join("app/application.ini")).unwrap();

    symlink("/etc/hosts", dir.join("app/link")).unwrap();
    assert!(pin.verify().unwrap_err().contains("not a plain file in a pinned directory: app/link"));
    fs::remove_file(dir.join("app/link")).unwrap();
    pin.verify().unwrap();
}

#[test]
fn arguments_and_environment_come_only_from_a_well_formed_pin() {
    let dir = tree();
    let base = pin_of(&dir, &[]);
    drop(base);
    let text = fs::read_to_string(dir.with_extension("pin.json")).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let cases: Vec<(&str, serde_json::Value)> = vec![
        ("arguments", serde_json::json!(["{root0}/app/not-pinned.ini"])),
        ("arguments", serde_json::json!(["{root1}/x"])),
        ("arguments", serde_json::json!(["{home}"])),
        ("arguments", serde_json::json!(["a}b"])),
        ("environment", serde_json::json!({"DYLD_INSERT_LIBRARIES": "/tmp/x.dylib"})),
        ("environment", serde_json::json!({"LD_PRELOAD": "/tmp/x.so"})),
        ("environment", serde_json::json!({"PATH": "/tmp"})),
        ("environment", serde_json::json!({"SNAP": "/snap/made-up/1"})),
        ("environment", serde_json::json!({"SNAP_NAME": "made-up"})),
        ("environment", serde_json::json!({"SNAP_REVISION": "1"})),
        ("environment", serde_json::json!({"FLATPAK_ID": "org.example.MadeUp"})),
        ("environment", serde_json::json!({"WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS": "1"})),
        ("environment", serde_json::json!({"WEBKIT_FORCE_SANDBOX": "0"})),
        ("environment", serde_json::json!({"WEBKIT_INSPECTOR_SERVER": "127.0.0.1:9333"})),
        ("executable", serde_json::json!({"root": 0, "path": "bin/not-there"})),
        ("profile", serde_json::json!({"write": {"../user.js": "x"}})),
        ("extra", serde_json::json!(1)),
    ];
    for (field, bad) in cases {
        let saved = value.get(field).cloned();
        value[field] = bad.clone();
        let error = Pin::parse(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(error.starts_with("pin_malformed"), "{field} = {bad}: {error}");
        match saved {
            Some(v) => value[field] = v,
            None => {
                value.as_object_mut().unwrap().remove(field);
            }
        }
    }
    Pin::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
}

#[test]
fn the_digest_is_sha256_over_the_digests_of_4_mib_pieces() {
    let dir = scratch("digest");
    let big: Vec<u8> = (0..(5u32 << 20)).map(|i| (i * 7 % 251) as u8).collect();
    fs::write(dir.join("big"), &big).unwrap();
    fs::write(dir.join("empty"), b"").unwrap();
    let mut whole = Sha256::new();
    whole.update(Sha256::digest(&big[..4 << 20]));
    whole.update(Sha256::digest(&big[4 << 20..]));
    assert_eq!(pin::file_digest(&dir.join("big")).unwrap(), pin::hex(&whole.finalize()));
    // An empty file has no pieces: the digest of nothing (as make_pin.py and engine_pin.m).
    assert_eq!(pin::file_digest(&dir.join("empty")).unwrap(), pin::hex(&Sha256::digest(b"")));
}

#[test]
fn a_test_build_and_a_changed_engine_never_start_in_a_product_supervisor() {
    let fake = fake("good", &[]);
    let mut product = Supervisor::new(native_engine::SupervisorConfig { allow_test_hosts: false, ..config() });
    product.configure_slot(slot(), spec(&fake));
    match product.ensure_host(&slot(), native_surface::restart::Start::User) {
        Err(Refusal::Pin(why)) => assert!(why.contains("test build"), "{why}"),
        other => panic!("{other:?}"),
    }
    // Any change in the pinned directory refuses the start, before anything is spawned.
    let mut sup = supervisor(&fake);
    let root = fake_root();
    fs::write(root.join("stray.js"), b"x").unwrap();
    let refused = sup.ensure_host(&slot(), native_surface::restart::Start::User);
    fs::remove_file(root.join("stray.js")).unwrap();
    assert!(matches!(&refused, Err(Refusal::Pin(why)) if why.contains("not in the pin")), "{refused:?}");
    assert!(sup.hosts().is_empty());
}

/// A macOS app with an embedded framework in the layout code signing requires: the
/// framework's top-level entries and `Versions/Current` are relative links inside the root.
fn framework_tree() -> std::path::PathBuf {
    let dir = tree();
    let fw = dir.join("app/X.framework");
    fs::create_dir_all(fw.join("Versions/A/Resources")).unwrap();
    fs::write(fw.join("Versions/A/X"), b"library").unwrap();
    fs::write(fw.join("Versions/A/Resources/Info.plist"), b"<plist/>").unwrap();
    symlink("A", fw.join("Versions/Current")).unwrap();
    symlink("Versions/Current/X", fw.join("X")).unwrap();
    symlink("Versions/Current/Resources", fw.join("Resources")).unwrap();
    dir
}

#[test]
fn links_inside_the_root_are_pinned_with_their_text() {
    let dir = framework_tree();
    let pin = pin_of(&dir, &[]);
    let verified = pin.verify().unwrap();
    assert_eq!(verified.files, 5);
    let text = fs::read_to_string(dir.with_extension("pin.json")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["roots"][0]["links"]["app/X.framework/Versions/Current"], "A");
    assert_eq!(value["roots"][0]["links"]["app/X.framework/Resources"], "Versions/Current/Resources");

    // Another text, a missing link, an extra link: all refused.
    let current = dir.join("app/X.framework/Versions/Current");
    fs::remove_file(&current).unwrap();
    symlink("../Versions/A", &current).unwrap();
    assert!(pin.verify().unwrap_err().contains("pinned link changed: app/X.framework/Versions/Current"));
    fs::remove_file(&current).unwrap();
    assert!(pin.verify().unwrap_err().contains("pinned link missing: app/X.framework/Versions/Current"));
    symlink("A", &current).unwrap();
    pin.verify().unwrap();
    symlink("A", dir.join("app/X.framework/Versions/Other")).unwrap();
    assert!(pin
        .verify()
        .unwrap_err()
        .contains("not a plain file in a pinned directory: app/X.framework/Versions/Other"));
    fs::remove_file(dir.join("app/X.framework/Versions/Other")).unwrap();
    pin.verify().unwrap();
}

#[test]
fn a_link_out_of_the_root_or_to_nothing_pinned_is_refused() {
    let write = |dir: &std::path::Path| {
        write_pin(
            &dir.with_extension("pin.json"),
            "gecko",
            Variant::Product,
            "b1",
            &[dir.to_path_buf()],
            (0, "bin/engine"),
            &[],
            &[],
            &ProfileFiles::default(),
        )
    };
    for (name, target) in
        [("app/abs", "/etc/hosts"), ("app/up", "../../outside"), ("app/nothing", "not-there"), ("app/loop", "loop")]
    {
        let dir = tree();
        symlink(target, dir.join(name)).unwrap();
        let error = write(&dir).unwrap_err();
        assert!(error.starts_with("pin_malformed: link"), "{name} -> {target}: {error}");
    }
    // A pin that names such a link is refused when parsed.
    let dir = tree();
    write(&dir).unwrap();
    let path = dir.with_extension("pin.json");
    let mut value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    for target in ["/etc/hosts", "../../x", "../app/application.ini/x"] {
        value["roots"][0]["links"] = serde_json::json!({"app/l": target});
        let error = Pin::parse(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(error.starts_with("pin_malformed: link"), "{target}: {error}");
    }
    value["roots"][0]["links"] = serde_json::json!({"app/l": "application.ini"});
    Pin::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
}
