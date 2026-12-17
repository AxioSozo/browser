//! A real host's surface producer: the Chromium host's Linux platform layer
//! (`native/chromium-host/v2/selftest_linux.cc`, no CEF), bridged to the shell's control
//! channel by the fake host (`--bridge`). Its `normal` case paints gen 2 red, commits gen 3,
//! paints three more gen-2 red frames (old pixels under the new address), then gen 3 green
//! with its first_paint.
//!
//!   AXIO_CHROMIUM_SELFTEST=<out>/axio-selftest cargo test -p native-compositor \
//!       --test chromium -- --ignored [AXIO_CHROMIUM_SHM=1 for the shm path]

mod support;

use std::path::PathBuf;
use std::time::Duration;

use native_shell::NavCause;
use support::*;

fn rgb(bgra: u32) -> (u8, u8, u8) {
    ((bgra >> 16) as u8, (bgra >> 8) as u8, bgra as u8)
}
fn red(px: u32) -> bool {
    let (r, g, b) = rgb(px);
    r > 200 && g < 60 && b < 60
}
fn green(px: u32) -> bool {
    let (r, g, b) = rgb(px);
    g > 200 && r < 60 && b < 60
}

#[test]
#[ignore = "needs AXIO_CHROMIUM_SELFTEST (the chromium-host selftest producer)"]
fn the_chromium_platform_layer_never_shows_an_old_pixel_under_a_new_address() {
    let producer = PathBuf::from(std::env::var("AXIO_CHROMIUM_SELFTEST").expect("AXIO_CHROMIUM_SELFTEST"));
    let shm = std::env::var("AXIO_CHROMIUM_SHM").is_ok_and(|v| !v.is_empty());
    let env: Vec<(&str, &str)> = if shm { vec![("AXIO_TEST_FORCE_SHM", "1")] } else { vec![] };
    let mut f = fx_bridge(&producer, &env);
    let tab = f.shell.open_tab(slot(), "https://gen2.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    f.until_for(10, |f| (f.tab(tab).nav.host_generation() == 3 && !f.tab(tab).cover.covered()).then_some(()));
    f.run_for(Duration::from_millis(300));
    let gen2_shown = f.frames.iter().filter(|s| s.committed == 2 && !s.report.covered).count();
    let gen3_shown = f.frames.iter().filter(|s| s.committed == 3 && !s.report.covered).count();
    for s in &f.frames {
        if s.committed == 3 {
            assert!(!red(s.center), "a red gen-2 pixel under {}: {s:?}", s.url);
            if !s.report.covered {
                assert!(green(s.center), "uncovered gen 3 is not green: {s:?}");
            }
        }
        if s.committed == 2 && !s.report.covered {
            assert!(red(s.center), "uncovered gen 2 is not red: {s:?}");
        }
    }
    let path = f
        .log()
        .iter()
        .find_map(|l| (l["producer"]["event"] == "ready").then(|| l["producer"]["path"].to_string()))
        .unwrap_or_default();
    let stats = f.c.stats();
    eprintln!(
        "chromium selftest ({}, buffer path {path}): gen2 shown {gen2_shown} refreshes, gen3 shown {gen3_shown}, presents {}, releases {}, timing {}",
        if shm { "shm" } else { "default storage" },
        stats.presents,
        stats.releases,
        f.c.timing().summary().json()
    );
    assert!(gen2_shown > 0 && gen3_shown > 0);
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
    assert!(stats.channel_failures.is_empty(), "{:?}", stats.channel_failures);
}
