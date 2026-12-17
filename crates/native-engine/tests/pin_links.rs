//! Pinned links (M2.4 review, finding 3; the review's probe as a test):
//!   cargo test -p native-engine --test pin_links
//! "A link must be relative and stay inside its root" (pin.rs). The file system follows the
//! links on the way before a `..` applies; the check must resolve them the same way (before
//! the fix it folded `..` into the text first and accepted a link to `<root>/../lib`).

mod support;

use std::fs;
use std::os::unix::fs::symlink;

use native_engine::pin::{Pin, ProfileFiles, Variant};
use native_engine::supervisor::write_pin;
use support::*;

/// outer/root is the pinned directory; outer/lib is outside it and in no pin.
fn tree() -> (std::path::PathBuf, std::path::PathBuf) {
    let outer = scratch("links-outer");
    let root = outer.join("root");
    for dir in ["bin", "c", "lib", "a"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("bin/engine"), b"#!/bin/sh\n").unwrap();
    fs::write(root.join("c/data"), b"data").unwrap();
    fs::write(root.join("lib/code.so"), b"pinned code").unwrap();
    fs::create_dir_all(outer.join("lib")).unwrap();
    fs::write(outer.join("lib/code.so"), b"code nobody pinned").unwrap();
    (outer, root)
}

fn write(root: &std::path::Path) -> Result<(), String> {
    write_pin(
        &root.with_extension("pin.json"),
        "chromium",
        Variant::Product,
        "b1",
        &[root.to_path_buf()],
        (0, "bin/engine"),
        &[],
        &[],
        &ProfileFiles::default(),
    )
}

#[test]
fn a_link_that_leaves_the_root_through_another_link_is_refused() {
    let (outer, root) = tree();
    // a/b -> ../c is a plain link to a directory of the root.
    symlink("../c", root.join("a/b")).unwrap();
    // a/lib -> b/../../lib: by its text it is <root>/lib (a pinned directory). The file
    // system goes through a/b first: <root>/c/../../lib = <outer>/lib, outside the root.
    symlink("b/../../lib", root.join("a/lib")).unwrap();
    let through_link = fs::canonicalize(root.join("a/lib")).unwrap();
    assert_eq!(through_link, fs::canonicalize(outer.join("lib")).unwrap(), "the link leaves the root");
    assert_eq!(fs::read(root.join("a/lib/code.so")).unwrap(), b"code nobody pinned");

    let written = write(&root);
    let verified = written
        .clone()
        .and_then(|()| Pin::parse(&fs::read(root.with_extension("pin.json")).unwrap()))
        .and_then(|pin| pin.verify().map(|v| v.files));
    assert!(
        written.is_err() || verified.is_err(),
        "a product pin was written and verified ({verified:?} files) with a link to {} in it",
        through_link.display()
    );
}

#[test]
fn what_the_link_reaches_can_change_without_the_pin_noticing() {
    let (outer, root) = tree();
    symlink("../c", root.join("a/b")).unwrap();
    symlink("b/../../lib", root.join("a/lib")).unwrap();
    if write(&root).is_err() {
        return; // refused when written: nothing to change
    }
    let pin = Pin::parse(&fs::read(root.with_extension("pin.json")).unwrap()).unwrap();
    if pin.verify().is_err() {
        return;
    }
    fs::write(outer.join("lib/code.so"), b"other code, after the pin").unwrap();
    fs::write(outer.join("lib/extra.so"), b"a file no pin lists").unwrap();
    assert!(pin.verify().is_err(), "the engine's a/lib/ changed and gained a file; the pin still verifies");
}

#[test]
fn a_link_through_another_link_that_stays_inside_is_pinned() {
    let (_outer, root) = tree();
    symlink("../c", root.join("a/b")).unwrap();
    // <root>/a/b -> <root>/c; then .. is <root>; then c/data.
    symlink("b/../c/data", root.join("a/data")).unwrap();
    assert_eq!(fs::read(root.join("a/data")).unwrap(), b"data");
    write(&root).unwrap();
    let pin = Pin::parse(&fs::read(root.with_extension("pin.json")).unwrap()).unwrap();
    pin.verify().unwrap();
}
