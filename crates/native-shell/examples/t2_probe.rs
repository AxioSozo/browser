//! T2 probe: what the browser model and SQLite history cost the shell process.
//!
//! `t2_probe <mode> <scratch dir>`, mode one of:
//! - `empty`: the process with nothing built (the floor of this binary);
//! - `core`: a `Shell` with W30-1w's window state as tab entries (30 tabs over 3 identities),
//!   no strip, no history;
//! - `model`: the `Browser` with 3 spaces of 10 tabs each (pinned, selected), settings and
//!   the address bar used; history in memory off by feature or idle;
//! - `history`: `model` plus each identity's SQLite history opened in the scratch dir, 10,000
//!   visits written, then 200 address-bar suggestion queries.
//!
//! Prints one JSON line: the process's memory (macOS `phys_footprint` and RSS; Linux PSS
//! and RSS) after the mode's work. No engine starts: tabs are unloaded, so this is the
//! shell's own share of T2 (the UI toolkit's is not here, D7).

use std::path::PathBuf;
use std::time::Instant;

use native_engine::{HostSpec, SlotKey};
use native_shell::browser::Browser;
use native_shell::history::Histories;
use native_shell::{Settings, Shell, ShellConfig};

fn memory() -> (u64, u64) {
    #[cfg(target_os = "macos")]
    // SAFETY: proc_pid_rusage fills a rusage_info_v4 of our own process.
    unsafe {
        let mut info: libc::rusage_info_v4 = std::mem::zeroed();
        let ok = libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            &mut info as *mut libc::rusage_info_v4 as *mut libc::rusage_info_t,
        );
        assert_eq!(ok, 0);
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        (info.ri_phys_footprint, info.ri_resident_size)
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
        let field = |name: &str| {
            text.lines()
                .find(|l| l.starts_with(name))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
                * 1024
        };
        (field("Pss:"), field("Rss:"))
    }
}

fn slot(identity: u32) -> SlotKey {
    SlotKey { engine: "gecko".into(), identity }
}

fn shell(scratch: &std::path::Path) -> Shell {
    let mut shell = Shell::new(ShellConfig::default());
    for identity in 1..=3 {
        shell.configure_slot(
            slot(identity),
            HostSpec {
                pin: scratch.join("pin.json"),
                profile: scratch.join(format!("profile-{identity}")),
                require_sandbox: true,
                presentation: native_engine::schema::Presentation::Frames,
                log: None,
            },
        );
    }
    shell
}

fn url(i: usize) -> String {
    format!("https://site{}.example/path/{}/article-{}?ref=probe", i % 97, i % 13, i)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "model".into());
    let scratch =
        PathBuf::from(args.next().unwrap_or_else(|| std::env::temp_dir().join("t2-probe").display().to_string()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();
    let before = memory();
    let began = Instant::now();
    let mut keep: Vec<Box<dyn std::any::Any>> = Vec::new();
    let mut visits = 0u64;
    let mut queries = 0u64;
    match mode.as_str() {
        "empty" => {}
        "core" => {
            let mut s = shell(&scratch);
            for i in 0..30 {
                s.open_unloaded(slot(1 + (i / 10) as u32), &url(i), &format!("Title of tab {i}"), None).unwrap();
            }
            keep.push(Box::new(s));
        }
        "model" | "history" => {
            let histories =
                if mode == "history" { Histories::new(&scratch.join("history")) } else { Histories::in_memory() };
            let mut b = Browser::new(shell(&scratch), Settings::default(), histories, "Personal", 1);
            // W30-1w: 30 tabs in 3 spaces of 3 identities, from a saved session (the way a
            // real start gets them); every tab unloaded, none starts an engine.
            let session = serde_json::json!({"version": 1, "active": 0, "spaces": (0..3).map(|s| {
                serde_json::json!({"name": format!("space {s}"), "identity": s + 1, "pinned": 2, "selected": 3,
                    "tabs": (0..10).map(|t| serde_json::json!({"engine": "gecko", "url": url(s * 10 + t),
                        "title": format!("Title of tab {t}"), "panel": "host_failed:probe"})).collect::<Vec<_>>()})
            }).collect::<Vec<_>>()});
            let restored = b.restore_value(&session).unwrap();
            assert_eq!(restored.tabs.len(), 30);
            b.edit_address("site1");
            let _ = b.address();
            if mode == "history" {
                let now = native_shell::browser::now_ms();
                for identity in 1..=3u32 {
                    let h = b.histories().of(identity).unwrap();
                    for i in 0..(10_000 / 3) {
                        h.record_visit_for_probe(&url(i), now - (i as i64) * 60_000).unwrap();
                        visits += 1;
                    }
                }
                for q in 0..200 {
                    queries += b.suggestions(&format!("site{}", q % 97)).len() as u64;
                }
            }
            keep.push(Box::new(b));
        }
        other => panic!("unknown mode {other}"),
    }
    let after = memory();
    println!(
        "{{\"mode\":\"{mode}\",\"history_feature\":{},\"os\":\"{}\",\"footprint_or_pss\":{},\"rss\":{},\"footprint_or_pss_before\":{},\"rss_before\":{},\"visits\":{visits},\"suggestions\":{queries},\"ms\":{}}}",
        cfg!(feature = "history"),
        std::env::consts::OS,
        after.0,
        after.1,
        before.0,
        before.1,
        began.elapsed().as_millis()
    );
    drop(keep);
}
