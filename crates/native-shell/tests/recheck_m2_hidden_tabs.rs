//! The recheck of M2.3 fix round 1 (docs/native/findings/m2-hidden-tabs-recheck.md), the
//! reviewer's shell probes kept as tests: a host that never answers a `freeze`, a second
//! load in a hidden period, hostile lifecycle events, random steps that end consistent.
//!   cargo test -p native-shell --test recheck_m2_hidden_tabs -- --test-threads=1

mod support;

use std::time::{Duration, Instant};

use native_engine::schema::{LifeState, Presentation};
use native_engine::Command;
use native_shell::{LifeRule, NavCause, ShellConfig, ShellEvent, ShellHold, TabId};
use serde_json::{json, Value};
use support::*;

fn open(f: &mut Fx, url: &str, visible: bool) -> TabId {
    let tab = f.shell.open_tab(slot(), url, NavCause::User, visible).unwrap();
    f.committed(tab, 1);
    tab
}

fn freezes(f: &Fx, target: u64) -> Vec<bool> {
    f.commands()
        .into_iter()
        .filter(|(_, c)| c["cmd"] == "freeze" && c["target"] == target)
        .map(|(_, c)| c["frozen"].as_bool().unwrap())
        .collect()
}

fn quick() -> LifeRule {
    LifeRule {
        freeze_after: Some(Duration::from_millis(300)),
        load_bound: Duration::from_millis(1500),
        recheck: Duration::from_millis(500),
    }
}

fn host_failed(f: &Fx) -> Vec<String> {
    f.seen
        .iter()
        .filter_map(|e| match e {
            ShellEvent::HostFailed { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

fn awake(f: &mut Fx, tab: TabId, reasons: &[&str]) {
    let target = f.target(tab);
    f.shell.test_command(tab, Command::Test(json!({"awake": reasons, "target": target})));
    let n = reasons.len();
    f.until(|s, _| (s.tab(tab).unwrap().life.awake.len() == n).then_some(()));
}

/// A host says `freezable: true` and then never answers the shell's `freeze` (the Chromium
/// host does this when a connection count never completes; a hung host does it too). The
/// shell should notice: ask again, or show the tab as held or not freezable.
#[test]
fn recheck_a_host_that_never_answers_a_freeze() {
    // Without `--lifecycle` the fake host ignores `freeze`.
    let mut f = fx_with(&[], Presentation::Frames, ShellConfig { lifecycle: quick(), ..config() });
    let tab = open(&mut f, "http://a.test/", false);
    let target = f.target(tab);
    let gen = f.tab(tab).nav.host_generation();
    f.raw(tab, &[json!({"event": "lifecycle", "target": target, "gen": gen, "state": "background", "awake": [], "freezable": true})]);
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Background)).then_some(()));
    f.run_for(Duration::from_millis(4000)); // eight rechecks
    let asked = freezes(&f, target);
    let t = f.tab(tab);
    let held = t.life.held_by(ShellHold::default(), &quick(), Instant::now());
    eprintln!(
        "RECHECK {}",
        json!({"test": "never_answers", "freeze_commands_in_4s": asked, "state": format!("{:?}", t.life.state),
               "held_by": held, "freezable": t.life.freezable, "host_failed": host_failed(&f)})
    );
    assert!(t.life.host_silent(), "the tab does not show its host as silent");
    assert!(
        asked.len() >= 2 || held.is_some() || !t.life.freezable,
        "asked {} time(s), then nothing: the tab runs in the background for good, the shell says nothing holds it",
        asked.len()
    );
}

/// `loading` holds once per hidden period. A hidden tab that had a load and later loads
/// again (the page reloads or navigates itself) gets no hold for the second load: the shell
/// asks while the new document is loading, before it can open anything that would hold it.
#[test]
fn recheck_a_second_load_in_a_hidden_period_is_held_too() {
    let mut f = fx_with(&["--lifecycle"], Presentation::Frames, ShellConfig { lifecycle: quick(), ..config() });
    let tab = open(&mut f, "http://a.test/", false);
    f.until(|s, _| s.tab(tab).unwrap().life.state.is_some().then_some(()));
    let target = f.target(tab);
    awake(&mut f, tab, &["connection", "loading"]); // loaded hidden, with a socket
    f.run_for(Duration::from_millis(300));
    awake(&mut f, tab, &["connection"]);
    f.run_for(Duration::from_millis(2500)); // past the load bound; the socket holds the tab
    assert_eq!(f.tab(tab).life.state, Some(LifeState::Background));
    // The page reloads itself: the old socket is gone, the new document is loading.
    let before = freezes(&f, target).len();
    let t0 = Instant::now();
    awake(&mut f, tab, &["loading"]);
    let log = f.log.clone();
    f.until(|_, _| {
        let asked: Vec<bool> = commands_of(&log)
            .into_iter()
            .filter(|(_, c)| c["cmd"] == "freeze" && c["target"] == target)
            .map(|(_, c)| c["frozen"] == true)
            .collect();
        (asked.len() > before && asked[before..].contains(&true)).then_some(())
    });
    let asked_after = t0.elapsed();
    eprintln!(
        "RECHECK {}",
        json!({"test": "second_load", "load_bound_ms": 1500, "freeze_asked_ms_after_the_second_load_began": asked_after.as_millis() as u64})
    );
    assert!(
        asked_after >= Duration::from_millis(1400),
        "the shell asked to freeze {} ms into the second load (bound 1500 ms)",
        asked_after.as_millis()
    );
}

/// Hostile host: lifecycle events of another generation, a flood of valid ones, malformed
/// ones. None may be fatal by rate (§7.4); malformed ones end the host by the schema.
#[test]
fn recheck_hostile_lifecycle_events() {
    let mut out = serde_json::Map::new();
    let mut f = fx(&["--lifecycle"], Presentation::Frames);
    let shown = open(&mut f, "http://a.test/", true);
    let tab = open(&mut f, "http://b.test/", false);
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Background)).then_some(()));
    let target = f.target(tab);
    let gen = f.tab(tab).nav.host_generation();
    let ev = |gen: u64, state: &str, awake: Value| json!({"event": "lifecycle", "target": target, "gen": gen, "state": state, "awake": awake, "freezable": true});
    // An older generation: dropped.
    f.raw(tab, &[ev(gen - 1, "background", json!(["audio"]))]);
    f.run_for(Duration::from_millis(200));
    out.insert("older_gen_applied".into(), json!(!f.tab(tab).life.awake.is_empty()));
    // A generation the tab has not committed.
    f.raw(tab, &[ev(gen + 1000, "background", json!(["capture"]))]);
    f.run_for(Duration::from_millis(200));
    out.insert("future_gen_applied".into(), json!(!f.tab(tab).life.awake.is_empty()));
    // A flood: 6,000 valid events that flip the state, 2,000 a second (the budget is 600).
    // Sent in small test commands so that the shell's own outbox never fills.
    let before = freezes(&f, target).len();
    let t0 = Instant::now();
    for _ in 0..300 {
        let lines: Vec<Value> = (0..20)
            .map(|i| if i % 2 == 0 { ev(gen, "frozen", json!([])) } else { ev(gen, "background", json!(["audio"])) })
            .collect();
        f.raw(tab, &lines);
        f.run_for(Duration::from_millis(10));
    }
    f.run_for(Duration::from_millis(1500));
    out.insert("flood_host_failed".into(), json!(host_failed(&f)));
    out.insert("flood_freeze_commands".into(), json!(freezes(&f, target).len() - before));
    out.insert("flood_seconds".into(), json!(t0.elapsed().as_secs_f64()));
    out.insert("other_tab_alive".into(), json!(f.tab(shown).binding.is_some() && f.tab(shown).panel.is_none()));
    out.insert("state_after_flood".into(), json!(format!("{:?} {:?}", f.tab(tab).life.state, f.tab(tab).life.awake)));
    let flood_ok = host_failed(&f).is_empty();
    // Malformed: each in a fresh shell.
    for (name, awake) in [
        ("seven_reasons", json!(["audio", "capture", "connection", "request", "question", "loading", "audio"])),
        ("unknown_reason", json!(["music"])),
        ("ten_thousand_reasons", Value::Array(vec![json!("audio"); 10_000])),
    ] {
        let mut g = fx(&["--lifecycle"], Presentation::Frames);
        let t = open(&mut g, "http://c.test/", false);
        g.until(|s, _| s.tab(t).unwrap().life.state.is_some().then_some(()));
        let target = g.target(t);
        let gen = g.tab(t).nav.host_generation();
        g.raw(t, &[json!({"event": "lifecycle", "target": target, "gen": gen, "state": "background", "awake": awake, "freezable": true})]);
        g.run_for(Duration::from_millis(800));
        out.insert(name.into(), json!({"host_failed": host_failed(&g), "tab_bound": g.tab(t).binding.is_some()}));
    }
    eprintln!("RECHECK {}", json!({"test": "hostile", "result": out}));
    assert!(flood_ok, "a flood of valid lifecycle events ended the host");
}

/// Random show, hide, navigate, reload, agent hold and awake reasons on three tabs. At the
/// end: a shown tab runs, quiet hidden tabs are frozen, no host failed, and no tab committed
/// more documents than it was navigated (I3: a thaw is never a commit).
#[test]
fn recheck_random_lifecycle_ends_consistent() {
    let rule = LifeRule {
        freeze_after: Some(Duration::from_millis(60)),
        load_bound: Duration::from_millis(200),
        recheck: Duration::from_millis(100),
    };
    let mut summary = vec![];
    for seed in [1u64, 7, 42] {
        let mut f = fx_with(&["--lifecycle"], Presentation::Frames, ShellConfig { lifecycle: rule, ..config() });
        let tabs: Vec<TabId> = (0..3).map(|i| open(&mut f, &format!("http://t{i}.test/"), i == 0)).collect();
        let mut navs = [1u64; 3];
        let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for _ in 0..250 {
            let i = next(3) as usize;
            let tab = tabs[i];
            if f.tab(tab).binding.is_none() {
                continue;
            }
            match next(8) {
                0 | 1 => drop(f.shell.set_visible(tab, true)),
                2 | 3 => drop(f.shell.set_visible(tab, false)),
                4 => {
                    let cause = if next(2) == 0 { NavCause::User } else { NavCause::Agent };
                    if f.shell.navigate(tab, &format!("http://t{i}.test/{}", next(1000)), cause).is_ok() {
                        navs[i] += 1;
                    }
                }
                5 => {
                    if f.shell.reload(tab, NavCause::User).is_ok() {
                        navs[i] += 1;
                    }
                }
                6 => f.shell.set_agent_hold(tab, next(2) == 0),
                _ => {
                    let target = f.target(tab);
                    let reasons: Vec<&str> = if next(2) == 0 { vec![] } else { vec!["connection"] };
                    f.shell.test_command(tab, Command::Test(json!({"awake": reasons, "target": target})));
                }
            }
            f.run_for(Duration::from_millis(next(40)));
        }
        for (i, tab) in tabs.iter().enumerate() {
            if f.tab(*tab).binding.is_none() {
                continue;
            }
            let target = f.target(*tab);
            f.shell.set_agent_hold(*tab, false);
            f.shell.test_command(*tab, Command::Test(json!({"awake": [], "target": target})));
            let _ = f.shell.set_visible(*tab, i == 0);
        }
        f.run_for(Duration::from_millis(1500));
        let mut row = vec![];
        for (i, tab) in tabs.iter().enumerate() {
            let t = f.tab(*tab);
            let last = t.binding.map(|b| freezes(&f, b.target).last().copied());
            row.push(json!({"tab": i, "visible": t.visible, "state": format!("{:?}", t.life.state), "last_freeze_command": last,
                            "documents": t.nav.generation(), "navigations": navs[i], "panel": format!("{:?}", t.panel)}));
            assert!(t.nav.generation() <= navs[i], "seed {seed} tab {i}: more documents than navigations");
            if t.binding.is_some() && t.panel.is_none() {
                let want = if i == 0 { LifeState::Running } else { LifeState::Frozen };
                assert_eq!(t.life.state, Some(want), "seed {seed} tab {i}: {row:?}");
            }
        }
        assert!(host_failed(&f).is_empty(), "seed {seed}: {:?}", host_failed(&f));
        summary.push(json!({"seed": seed, "tabs": row}));
    }
    eprintln!("RECHECK {}", json!({"test": "random", "result": summary}));
}
