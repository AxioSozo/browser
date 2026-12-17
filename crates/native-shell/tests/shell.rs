//! The shell core end to end over the fake host: the navigation record, covers, faults
//! that end a tab versus a host, requests, latest-state and the restart plan.

mod support;

use std::time::{Duration, Instant};

use native_engine::schema::{LifeState, Presentation, RequestKind, TextMode};
use native_engine::Command;
use native_shell::{LifeRule, NavCause, Panel, ShellConfig, ShellEvent, TabId};
use native_surface::restart::FailureKind;
use serde_json::json;
use support::*;

fn open(f: &mut Fx, url: &str, visible: bool) -> TabId {
    let tab = f.shell.open_tab(slot(), url, NavCause::User, visible).unwrap();
    f.committed(tab, 1);
    tab
}

fn host_failed(events: &[ShellEvent]) -> Option<(String, FailureKind, Option<TabId>)> {
    events.iter().find_map(|e| match e {
        ShellEvent::HostFailed { reason, kind, tab, .. } => Some((reason.clone(), *kind, *tab)),
        _ => None,
    })
}

#[test]
fn a_typed_address_is_pending_until_it_commits_and_the_cover_lifts_only_on_its_paint_and_frame() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = f.shell.open_tab(slot(), "https://user:pw@a.test/", NavCause::User, true).unwrap();
    assert_eq!(f.tab(tab).nav.url(), "");
    assert_eq!(f.tab(tab).nav.pending().unwrap().url, "https://user:pw@a.test/");
    assert!(f.tab(tab).cover.covered() && !f.tab(tab).accepts_input());
    f.committed(tab, 1);
    let t = f.tab(tab);
    assert_eq!((t.nav.url(), t.nav.origin(), t.nav.secure()), ("https://a.test/", "https://a.test", true));
    assert_eq!(t.nav.cause(), Some(NavCause::User));
    f.until(|s, _| (s.tab(tab).unwrap().title == "title 1").then_some(()));
    // The host painted; the compositor has not shown a frame of the document yet.
    f.run_for(Duration::from_millis(100));
    assert!(f.tab(tab).cover.covered());
    let gen = f.tab(tab).nav.host_generation();
    f.shell.content_frame(f.target(tab), gen - 1);
    f.run_for(Duration::from_millis(30));
    assert!(f.tab(tab).cover.covered(), "a frame of an older document");
    f.shell.content_frame(f.target(tab), gen);
    f.until(|_, e| e.contains(&ShellEvent::Uncovered { tab }).then_some(()));
    assert!(f.tab(tab).accepts_input());

    // The page navigates by itself: covered again, the page's cause.
    let target = f.target(tab);
    f.raw(tab, &[json!({"event": "commit", "target": target, "gen": gen + 1, "nav": 0, "url": "https://a.test/next", "secure_content": true})]);
    f.committed(tab, 2);
    assert_eq!(f.tab(tab).nav.cause(), Some(NavCause::Page));
    assert!(f.tab(tab).cover.covered() && !f.tab(tab).accepts_input());
    // Navigation ids go with the cause the shell sent.
    let sent = f.wait_for_command(|_, c| c["cmd"] == "create");
    assert_eq!(sent["cause"], "user");
}

#[test]
fn page_reachable_faults_end_only_their_tab() {
    let mut f = fx(&[], Presentation::Frames);
    let a = open(&mut f, "https://a.test/", true);
    let b = open(&mut f, "https://b.test/", true);
    let (ta, tb) = (f.target(a), f.target(b));
    let gen = f.tab(a).nav.host_generation();
    // A same-document address on another origin.
    f.raw(a, &[json!({"event": "url", "target": ta, "gen": gen, "url": "https://evil.test/"})]);
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::TabFault { tab, .. } if *tab == a)).then_some(()));
    assert_eq!(f.tab(a).panel, Some(Panel::TabFault("origin_changed_without_commit".into())));
    assert_eq!(f.tab(a).nav.origin(), "https://a.test");
    assert!(f.tab(a).binding.is_none());
    // A committed address the shell does not show.
    let gen_b = f.tab(b).nav.host_generation();
    f.raw(b, &[json!({"event": "commit", "target": tb, "gen": gen_b + 1, "nav": 0, "url": "file:///etc/passwd", "secure_content": false})]);
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::TabFault { tab, reason } if *tab == b && reason == "commit_url_not_allowed")).then_some(()));
    assert_eq!(f.tab(b).nav.url(), "https://b.test/");
    // The host lives on: both tabs load again in it, under new targets.
    assert!(host_failed(&f.seen).is_none());
    f.shell.navigate(a, "https://a.test/again", NavCause::User).unwrap();
    f.committed(a, 2);
    assert_ne!(f.target(a), ta);
    f.shell.reload(b, NavCause::User).unwrap();
    f.committed(b, 2);
    assert_eq!(f.hosts_started(), 1);
    // The ended targets' late messages go nowhere.
    f.raw(a, &[json!({"event": "title", "target": ta, "gen": gen, "title": "late"})]);
    f.run_for(Duration::from_millis(200));
    assert!(host_failed(&f.seen).is_none());
}

#[test]
fn a_lie_only_a_host_can_tell_ends_the_host_naming_the_tab() {
    for (line, reason) in [
        (
            json!({"event": "commit", "gen": 9, "nav": 99, "url": "https://a.test/", "secure_content": true}),
            "unknown_navigation",
        ),
        (
            json!({"event": "commit", "gen": 1, "nav": 0, "url": "https://a.test/", "secure_content": true}),
            "generation_not_increasing",
        ),
    ] {
        let mut f = fx(&[], Presentation::Frames);
        let a = open(&mut f, "https://a.test/", true);
        let b = open(&mut f, "https://b.test/", true);
        let mut line = line.clone();
        line["target"] = json!(f.target(a));
        f.raw(a, &[line]);
        let failed = f.until(|_, e| host_failed(e));
        assert_eq!(failed, (reason.to_owned(), FailureKind::HostFault, Some(a)));
        f.until(|s, _| s.supervisor().hosts().is_empty().then_some(()));
        f.run_for(Duration::from_millis(200));
        // A host fault waits for the user: nothing starts by itself.
        assert_eq!(f.hosts_started(), 1);
        assert!(matches!(f.tab(a).panel, Some(Panel::HostFailed(_))));
        assert!(matches!(f.tab(b).panel, Some(Panel::HostFailed(_))));
        assert!(f.tab(b).cover.covered());
        f.shell.reload(b, NavCause::User).unwrap();
        f.committed(b, 2);
        assert_eq!(f.hosts_started(), 2);
    }
}

#[test]
fn requests_are_shown_only_under_their_own_documents_navigation_record() {
    let mut f = fx(&[], Presentation::Frames);
    let a = open(&mut f, "https://one.test/", true);
    let t = f.target(a);
    let g = f.tab(a).nav.host_generation();
    let request = |gen: u64, req: u64| json!({"event": "permission_request", "target": t, "gen": gen, "req": req, "kind": "camera"});
    let commit = |gen: u64, url: &str| json!({"event": "commit", "target": t, "gen": gen, "nav": 0, "url": url, "secure_content": true});
    // A request of a document that has not committed yet, then commits that may collapse.
    f.raw(
        a,
        &[
            commit(g + 1, "https://two.test/"),
            request(g + 2, 31),
            commit(g + 2, "https://three.test/"),
            request(g + 3, 41),
            commit(g + 3, "https://four.test/"),
            request(g, 21),
        ],
    );
    f.until(|s, _| (s.tab(a).unwrap().nav.host_generation() == g + 3).then_some(()));
    f.run_for(Duration::from_millis(100));
    for event in &f.seen {
        if let ShellEvent::Prompt { req, origin, .. } = event {
            let expected = match req {
                31 => "https://three.test",
                41 => "https://four.test",
                other => panic!("request {other} shown"),
            };
            assert_eq!(origin, expected);
        }
    }
    assert!(f.seen.iter().any(|e| matches!(e, ShellEvent::Prompt { req: 41, .. })));
    // The old document's request (21) and 31 (never shown under four.test) were refused.
    let answered = |f: &Fx, req: u64, allow: bool| {
        f.commands().iter().any(|(_, c)| c["cmd"] == "answer" && c["req"] == req && c["allow"] == allow)
    };
    let _ = f.wait_for_command(|_, c| c["cmd"] == "answer" && c["req"] == 21 && c["allow"] == false);
    let _ = f.wait_for_command(|_, c| c["cmd"] == "answer" && c["req"] == 31 && c["allow"] == false);
    // One prompt per kind: a second is refused at once; the user's answer goes through.
    f.raw(a, &[request(g + 3, 42)]);
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::Refused { req: 42, .. })).then_some(()));
    f.shell.answer(a, RequestKind::Permission, true);
    let _ = f.wait_for_command(|_, c| c["cmd"] == "answer" && c["req"] == 41 && c["allow"] == true);
    // A commit closes the shown prompt of the document it replaces, as refused.
    f.raw(a, &[request(g + 3, 43)]);
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::Prompt { req: 43, .. })).then_some(()));
    f.raw(a, &[commit(g + 4, "https://five.test/")]);
    f.until(|_, e| e.iter().any(|e| matches!(e, ShellEvent::PromptClosed { .. })).then_some(()));
    let _ = f.wait_for_command(|_, c| c["cmd"] == "answer" && c["req"] == 43 && c["allow"] == false);
    assert!(!answered(&f, 42, true) && !answered(&f, 43, true));
}

#[test]
fn latest_state_of_a_newer_document_waits_for_its_commit_and_secure_entry_fails_closed() {
    let config = ShellConfig { latest_per_second: 1, latest_burst: 1, ..config() };
    let mut f = fx_with(&[], Presentation::Frames, config);
    let a = open(&mut f, "https://a.test/", true);
    let t = f.target(a);
    let g = f.tab(a).nav.host_generation();
    f.run_for(Duration::from_millis(50));
    f.raw(
        a,
        &[
            json!({"event": "title", "target": t, "gen": g + 1, "title": "early"}),
            json!({"event": "commit", "target": t, "gen": g + 1, "nav": 0, "url": "https://a.test/2", "secure_content": true}),
        ],
    );
    f.until(|s, _| (s.tab(a).unwrap().title == "early").then_some(()));
    // Over budget: the text field's value waits for the refresh; the password field's
    // applies at once and nothing older follows it.
    let input = |mode: &str| json!({"event": "text_input", "target": t, "gen": g + 1, "mode": mode, "x": 0, "y": 0, "w": 10, "h": 10});
    f.raw(a, &[json!({"event": "title", "target": t, "gen": g + 1, "title": "x"}), input("text"), input("password")]);
    f.until(|s, _| s.tab(a).unwrap().secure_entry.then_some(()));
    f.run_for(Duration::from_millis(100));
    assert!(f.tab(a).secure_entry);
    assert_eq!(f.tab(a).text_mode, TextMode::Password);
    f.raw(a, &[input("email")]);
    f.until(|s, _| (!s.tab(a).unwrap().secure_entry).then_some(()));
    // A flood of titles is never fatal; the last one wins.
    f.shell.test_command(
        a,
        Command::Test(json!({"repeat": 5000, "line": json!({"event": "title", "target": t, "gen": g + 1, "title": "spam"}).to_string()})),
    );
    // The host writes the flood from a thread of its own: "last" follows once it is out.
    let log = f.log.clone();
    f.until(|_, _| log_of(&log).iter().any(|l| l.get("flood_written_ms").is_some()).then_some(()));
    f.raw(a, &[json!({"event": "title", "target": t, "gen": g + 1, "title": "last"})]);
    f.until(|s, _| (s.tab(a).unwrap().title == "last").then_some(()));
    assert!(host_failed(&f.seen).is_none());
}

#[test]
fn a_content_crash_or_hang_is_its_tabs_alone() {
    let mut f = fx(&[], Presentation::Frames);
    let a = open(&mut f, "https://a.test/", true);
    let b = open(&mut f, "https://b.test/", true);
    let (ta, tb) = (f.target(a), f.target(b));
    let (ga, gb) = (f.tab(a).nav.host_generation(), f.tab(b).nav.host_generation());
    f.shell.content_frame(f.target(b), gb);
    f.until(|s, _| s.tab(b).unwrap().accepts_input().then_some(()));
    f.raw(a, &[json!({"event": "content_crash", "target": ta, "gen": ga})]);
    f.until(|_, e| e.contains(&ShellEvent::Crashed { tab: a }).then_some(()));
    f.raw(b, &[json!({"event": "content_hang", "target": tb, "gen": gb, "responsive": false})]);
    f.until(|s, _| s.tab(b).unwrap().hung.then_some(()));
    assert!(!f.tab(b).accepts_input() && f.tab(b).panel.is_none());
    f.raw(b, &[json!({"event": "content_hang", "target": tb, "gen": gb, "responsive": true})]);
    f.until(|s, _| s.tab(b).unwrap().accepts_input().then_some(()));
    assert_eq!(f.tab(a).panel, Some(Panel::Crashed));
    assert!(host_failed(&f.seen).is_none());
    // A crash of an older document is no crash of this one.
    f.raw(b, &[json!({"event": "content_crash", "target": tb, "gen": gb - 1})]);
    f.run_for(Duration::from_millis(100));
    assert!(f.tab(b).panel.is_none());
    f.shell.reload(a, NavCause::User).unwrap();
    f.committed(a, 2);
    assert_eq!(f.tab(a).panel, None);
}

/// Three tabs in one host: a, b visible, c hidden.
fn three(extra: &[&str]) -> (Fx, TabId, TabId, TabId) {
    let mut f = fx(extra, Presentation::Frames);
    let a = open(&mut f, "https://a.test/", true);
    let b = open(&mut f, "https://b.test/", true);
    let c = open(&mut f, "https://c.test/", false);
    (f, a, b, c)
}

#[test]
fn a_failure_naming_one_tab_restores_the_other_visible_tabs_only() {
    let (mut f, a, b, c) = three(&["--restore-full"]);
    f.shell.host_fault(f.target(a), "fence_timeout");
    let restored = f.until(|_, e| {
        e.iter().find_map(|e| match e {
            ShellEvent::Restored { loading, .. } => Some(loading.clone()),
            _ => None,
        })
    });
    assert_eq!(host_failed(&f.seen), Some(("fence_timeout".into(), FailureKind::PageCausable, Some(a))));
    assert_eq!(restored, vec![b]);
    assert!(matches!(f.tab(a).panel, Some(Panel::HostFailed(_))));
    assert_eq!(f.tab(c).panel, Some(Panel::Unloaded));
    let create = f.wait_for_command(|host, c| host == 1 && c["cmd"] == "create");
    assert_eq!((create["url"].as_str(), create["cause"].as_str()), (Some("https://b.test/"), Some("restore")));
    f.committed(b, 2);
    assert_eq!(f.tab(b).nav.cause(), Some(NavCause::Restore));
    // A recovery never uncovers: b waits for its new document's paint and frame.
    f.run_for(Duration::from_millis(100));
    assert!(f.tab(b).cover.covered());
    let gen = f.tab(b).nav.host_generation();
    f.shell.content_frame(f.target(b), gen);
    f.until(|s, _| (!s.tab(b).unwrap().cover.covered()).then_some(()));
    // The hidden tab loads when the user selects it; the culprit when the user reloads it.
    f.shell.set_visible(c, true).unwrap();
    f.committed(c, 2);
    assert_eq!(f.tab(c).nav.cause(), Some(NavCause::User));
    assert!(matches!(f.tab(a).panel, Some(Panel::HostFailed(_))));
    f.shell.reload(a, NavCause::User).unwrap();
    f.committed(a, 2);
    assert_eq!(f.hosts_started(), 2);
    let causes: Vec<String> = f
        .commands()
        .into_iter()
        .filter(|(h, c)| *h == 1 && c["cmd"] == "create")
        .map(|(_, c)| format!("{}:{}", c["url"].as_str().unwrap(), c["cause"].as_str().unwrap()))
        .collect();
    assert_eq!(causes, ["https://b.test/:restore", "https://c.test/:user", "https://a.test/:user"]);
}

#[test]
fn without_restore_full_or_a_named_tab_nothing_reloads_by_itself() {
    // The host cannot load a restore: every tab keeps its panel and no host starts.
    let (mut f, a, b, c) = three(&[]);
    f.shell.host_fault(f.target(a), "fence_timeout");
    f.until(|s, _| s.supervisor().hosts().is_empty().then_some(()));
    f.run_for(Duration::from_millis(300));
    assert_eq!(f.hosts_started(), 1);
    assert!(matches!(f.tab(b).panel, Some(Panel::HostFailed(_))));
    assert_eq!(f.tab(c).panel, Some(Panel::Unloaded));
    // A crash names no tab: the same, even on a restore_full host.
    let (mut f, a, b, c) = three(&["--restore-full"]);
    f.shell.test_command(a, Command::Test(json!({"exit": 1})));
    let failed = f.until(|_, e| host_failed(e));
    assert_eq!(failed, ("host_died".into(), FailureKind::PageCausable, None));
    f.until(|s, _| s.supervisor().hosts().is_empty().then_some(()));
    f.run_for(Duration::from_millis(300));
    assert_eq!(f.hosts_started(), 1);
    for tab in [a, b, c] {
        assert!(matches!(f.tab(tab).panel, Some(Panel::HostFailed(_))), "{tab:?}");
    }
}

#[test]
fn agent_loads_cost_strikes_and_only_the_users_reload_clears_them() {
    let mut f = fx(&[], Presentation::Frames);
    let a = open(&mut f, "https://a.test/", true);
    let mut agent_hosts = 0;
    loop {
        f.shell.test_command(a, Command::Test(json!({"exit": 1})));
        f.until(|s, _| (s.tab(a).unwrap().binding.is_none() && s.supervisor().hosts().is_empty()).then_some(()));
        match f.shell.navigate(a, "https://a.test/agent", NavCause::Agent) {
            Ok(()) => {
                agent_hosts += 1;
                assert!(agent_hosts <= 3, "an agent restarted the engine for ever");
                let generation = f.tab(a).nav.generation();
                f.committed(a, generation + 1);
                assert_eq!(f.tab(a).nav.cause(), Some(NavCause::Agent));
            }
            Err(refusal) => {
                assert_eq!(refusal.reason(), "restart_limit");
                break;
            }
        }
    }
    // Each host an agent starts after a failure costs one strike: three, then no more.
    assert_eq!(agent_hosts, 3);
    assert_eq!(f.tab(a).panel, Some(Panel::RestartLimit));
    assert_eq!(f.shell.supervisor().slot(&slot()).unwrap().strikes, 3);
    f.shell.reload(a, NavCause::User).unwrap();
    assert_eq!(f.shell.supervisor().slot(&slot()).unwrap().strikes, 0);
    let generation = f.tab(a).nav.generation();
    f.committed(a, generation + 1);
}

#[test]
fn the_remote_layer_host_sees_the_cover_before_its_commit_is_acknowledged() {
    let mut f = fx(&[], Presentation::RemoteLayer);
    let a = open(&mut f, "https://a.test/", true);
    f.until(|s, _| (!s.tab(a).unwrap().cover.covered()).then_some(()));
    let _ = f.wait_for_command(|_, c| c["cmd"] == "cover" && c["on"] == false);
    let sequence: Vec<String> = f
        .commands()
        .into_iter()
        .map(|(_, c)| match c["cmd"].as_str().unwrap() {
            "cover" => format!("cover:{}", c["on"]),
            "commit_ack" => format!("commit_ack:{}", c["gen"]),
            other => other.to_owned(),
        })
        .collect();
    assert_eq!(sequence, ["create", "cover:true", "commit_ack:1", "cover:false"]);
    // A page's commit: covered again, and only then acknowledged.
    let t = f.target(a);
    f.raw(a, &[json!({"event": "commit", "target": t, "gen": 2, "nav": 0, "url": "https://a.test/2", "secure_content": true})]);
    let _ = f.wait_for_command(|_, c| c["cmd"] == "commit_ack" && c["gen"] == 2);
    let tail: Vec<String> = f
        .commands()
        .into_iter()
        .skip(4)
        .filter(|(_, c)| c["cmd"] != "test")
        .map(|(_, c)| format!("{}:{}", c["cmd"].as_str().unwrap(), c["on"]))
        .collect();
    assert_eq!(tail[..2], ["cover:true".to_owned(), "commit_ack:null".to_owned()]);
}

#[test]
fn the_console_keeps_the_last_lines_only() {
    let mut f = fx(&[], Presentation::Frames);
    let a = open(&mut f, "https://a.test/", true);
    let (t, g) = (f.target(a), f.tab(a).nav.host_generation());
    let lines: Vec<_> = (0..300)
        .map(|n| json!({"event": "console", "target": t, "gen": g, "level": "info", "message": format!("m{n}")}))
        .collect();
    f.raw(a, &lines);
    f.until(|s, _| (s.tab(a).unwrap().console.back().is_some_and(|(_, m)| m == "m299")).then_some(()));
    assert_eq!(f.tab(a).console.len(), 256);
    assert_eq!(f.tab(a).console.front().unwrap().1, "m44");
}

// ---- The lifecycle rule (contract §21.9): the shell decides when a hidden tab is frozen ----

fn life_fx() -> Fx {
    fx(&["--lifecycle"], Presentation::Frames)
}

fn freezes(f: &Fx, target: u64) -> Vec<bool> {
    f.commands()
        .into_iter()
        .filter(|(_, c)| c["cmd"] == "freeze" && c["target"] == target)
        .map(|(_, c)| c["frozen"].as_bool().unwrap())
        .collect()
}

#[test]
fn lifecycle_a_quiet_hidden_tab_is_frozen_by_the_shell_and_thawed_when_shown() {
    let mut f = life_fx();
    let tab = open(&mut f, "http://a.test/", false);
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Background)).then_some(()));
    let target = f.target(tab);
    f.run_for(Duration::from_millis(1500));
    assert!(freezes(&f, target).is_empty(), "not before the grace");
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Frozen)).then_some(()));
    assert_eq!(freezes(&f, target), vec![true]);
    f.shell.set_visible(tab, true).unwrap();
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Running)).then_some(()));
    assert_eq!(freezes(&f, target), vec![true, false]);
    // The thaw goes out before the visibility (a host runs a target before it shows it).
    let order: Vec<String> = f
        .commands()
        .into_iter()
        .filter(|(_, c)| c["target"] == target && (c["cmd"] == "freeze" || c["cmd"] == "visibility"))
        .map(|(_, c)| {
            format!("{}:{}", c["cmd"].as_str().unwrap(), c["frozen"].as_bool().or(c["visible"].as_bool()).unwrap())
        })
        .collect();
    assert_eq!(order.last().map(String::as_str), Some("visibility:true"), "{order:?}");
    assert_eq!(order[order.len() - 2], "freeze:false", "{order:?}");
}

#[test]
fn lifecycle_reasons_hold_a_hidden_tab_and_loading_only_for_its_bound() {
    let rule = LifeRule {
        freeze_after: Some(Duration::from_millis(300)),
        load_bound: Duration::from_millis(1500),
        recheck: Duration::from_millis(500),
    };
    let mut f = fx_with(&["--lifecycle"], Presentation::Frames, ShellConfig { lifecycle: rule, ..config() });
    let tab = open(&mut f, "http://a.test/", false);
    f.until(|s, _| s.tab(tab).unwrap().life.state.is_some().then_some(()));
    let target = f.target(tab);
    for reason in ["audio", "capture", "connection", "request", "question"] {
        f.shell.test_command(tab, Command::Test(json!({"awake": [reason], "target": target})));
        f.until(|s, _| (s.tab(tab).unwrap().life.awake.len() == 1).then_some(()));
        f.run_for(Duration::from_millis(900));
        assert_eq!(f.tab(tab).life.state, Some(LifeState::Background), "{reason}");
        f.shell.test_command(tab, Command::Test(json!({"awake": [], "target": target})));
        f.until(|s, _| s.tab(tab).unwrap().life.awake.is_empty().then_some(()));
    }
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Frozen)).then_some(()));
    // Shown and hidden again: a load that never ends holds it for the bound, then not.
    f.shell.set_visible(tab, true).unwrap();
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Running)).then_some(()));
    f.shell.test_command(tab, Command::Test(json!({"awake": ["loading"], "target": target})));
    f.until(|s, _| (!s.tab(tab).unwrap().life.awake.is_empty()).then_some(()));
    let before = freezes(&f, target).len();
    f.shell.set_visible(tab, false).unwrap();
    let hidden_at = Instant::now();
    f.run_for(Duration::from_millis(1200));
    assert_eq!(freezes(&f, target).len(), before, "held by the load: {:?}", freezes(&f, target));
    // Past the bound the shell asks; the fake host refuses while it reports a reason.
    let log = f.log.clone();
    f.until(|_, _| {
        let asked: Vec<bool> = support::commands_of(&log)
            .into_iter()
            .filter(|(_, c)| c["cmd"] == "freeze" && c["target"] == target)
            .map(|(_, c)| c["frozen"] == true)
            .collect();
        (asked.len() > before && asked[before]).then_some(())
    });
    assert!(hidden_at.elapsed() >= Duration::from_millis(1500), "asked after the bound only");
}

#[test]
fn lifecycle_an_agent_holds_its_hidden_tab_until_it_lets_go() {
    let mut f = life_fx();
    let tab = open(&mut f, "http://a.test/", false);
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Frozen)).then_some(()));
    let target = f.target(tab);
    // The agent navigates the frozen hidden tab: thawed at once, and kept running.
    f.shell.navigate(tab, "http://b.test/late", NavCause::Agent).unwrap();
    f.committed(tab, 2);
    assert!(f.tab(tab).life.agent_hold);
    f.run_for(Duration::from_millis(3000));
    assert_eq!(f.tab(tab).life.state, Some(LifeState::Background));
    assert_eq!(freezes(&f, target), vec![true, false]);
    f.shell.set_agent_hold(tab, false);
    f.until(|s, _| (s.tab(tab).unwrap().life.state == Some(LifeState::Frozen)).then_some(()));
}

#[test]
fn lifecycle_a_host_that_does_not_report_is_never_frozen() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = open(&mut f, "http://a.test/", false);
    f.committed(tab, 1);
    f.run_for(Duration::from_millis(2600));
    assert!(f.commands().iter().all(|(_, c)| c["cmd"] != "freeze"));
    assert_eq!(f.tab(tab).life.state, None);
}

/// M1 T3 without a front end's call (M2.4 review, finding 4): a host with no tab is stopped
/// by the shell itself after `idle_stop`, with zero processes left, and the next tab of its
/// slot starts a new host. A host with a tab is never stopped by it.
#[test]
fn the_shell_stops_a_host_idle_past_its_limit_on_its_own() {
    let config = ShellConfig { idle_stop: Some(Duration::from_millis(400)), ..config() };
    let mut f = fx_with(&[], Presentation::Frames, config);
    let tab = open(&mut f, "https://alice.test/", true);
    f.committed(tab, 1);
    // A tab bound: never idle, however long.
    f.run_for(Duration::from_millis(900));
    assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::HostEnded { .. })), "{:?}", f.seen);
    f.shell.close_tab(tab);
    let closed = Instant::now();
    let left = f.until(|_, seen| {
        seen.iter().find_map(|e| match e {
            ShellEvent::HostEnded { left, .. } => Some(left.clone()),
            _ => None,
        })
    });
    let after = closed.elapsed();
    assert_eq!(left, None, "the idle host left processes behind");
    assert!(after >= Duration::from_millis(400) && after < Duration::from_secs(3), "{after:?}");
    let again = open(&mut f, "https://alice.test/again", true);
    f.committed(again, 1);
    assert_eq!(f.hosts_started(), 2);
}

#[test]
fn history_flags_belong_to_one_tab_and_one_document() {
    let mut f = fx(&[], Presentation::Frames);
    let a = open(&mut f, "https://a.test/", true);
    let b = open(&mut f, "https://b.test/", false);
    let target = f.target(a);
    let generation = f.tab(a).nav.host_generation();
    let flags = |g, back, forward| json!({"event": "history_state", "target": target, "gen": g, "back": back, "forward": forward});
    let commit = |g| json!({"event": "commit", "target": target, "gen": g, "nav": 0, "url": "https://a.test/next", "secure_content": true});
    assert_eq!(f.tab(a).history_bounds, None);
    f.raw(a, &[flags(generation, false, false)]);
    f.until(|s, _| (s.tab(a).unwrap().history_bounds == Some((false, false))).then_some(()));
    f.raw(a, &[flags(generation + 1, true, false), commit(generation + 1)]);
    f.until(|s, _| (s.tab(a).unwrap().history_bounds == Some((true, false))).then_some(()));
    f.raw(a, &[commit(generation + 2), flags(generation + 1, false, true)]);
    f.committed(a, 3);
    f.run_for(Duration::from_millis(100));
    assert_eq!(f.tab(a).history_bounds, None);
    assert_eq!(f.tab(b).history_bounds, None);
    assert!(host_failed(&f.seen).is_none());
}
