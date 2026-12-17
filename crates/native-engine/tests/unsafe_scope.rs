//! `unsafe` stays in the documented FFI modules (`src/sys.rs`, and the launcher's
//! `launcher/sys.rs`), and the shell core has none at all.

use std::fs;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Lines that use the keyword (not the `unsafe_code` lint name), outside comments.
fn unsafe_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .filter(|line| line.match_indices("unsafe").any(|(at, _)| !line[at + 6..].starts_with('_')))
        .map(str::to_owned)
        .collect()
}

#[test]
fn unsafe_is_only_in_the_ffi_module() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    rust_files(&crates.join("native-engine/src"), &mut files);
    rust_files(&crates.join("native-engine/launcher"), &mut files);
    rust_files(&crates.join("native-shell/src"), &mut files);
    assert!(files.len() > 8);
    let (mut in_sys, mut in_launcher) = (0, 0);
    for file in files {
        let lines = unsafe_lines(&file);
        if file.ends_with("native-engine/src/sys.rs") {
            in_sys = lines.len();
        } else if file.ends_with("native-engine/launcher/sys.rs") {
            in_launcher = lines.len();
        } else {
            assert!(lines.is_empty(), "{}: {lines:?}", file.display());
        }
    }
    assert!(in_sys > 0 && in_launcher > 0);
    let launcher = fs::read_to_string(crates.join("native-engine/launcher/main.rs")).unwrap();
    assert!(launcher.contains("#![deny(unsafe_code)]") && launcher.contains("#[allow(unsafe_code)]\nmod sys;"));
    let lib = fs::read_to_string(crates.join("native-engine/src/lib.rs")).unwrap();
    assert!(lib.contains("#![deny(unsafe_code)]") && lib.contains("#[allow(unsafe_code)]\npub mod sys;"));
    let shell = fs::read_to_string(crates.join("native-shell/src/lib.rs")).unwrap();
    assert!(shell.contains("#![forbid(unsafe_code)]"));
    let fake = fs::read_to_string(crates.join("native-engine/src/bin/axio-fake-host.rs")).unwrap();
    assert!(fake.contains("#![forbid(unsafe_code)]"));
}
