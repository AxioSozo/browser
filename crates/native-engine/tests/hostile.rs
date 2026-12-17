//! Hostile hosts, ported from the M0 review probes (`native/webkit-host/mac-remote/tests/
//! security_channel.py`, the contract-rules reviews): malformed lines, wrong types, forged
//! ids, reordering, floods, a host that stops reading, hangs, crashes and crash loops.

mod support;

use std::time::{Duration, Instant};

use native_engine::schema::Event;
use native_engine::{Cause, Command, HostId, Refusal, Supervisor, SupervisorConfig, SupervisorEvent};
use native_surface::restart::{Decision, FailureKind, RestartLimits, Start};
use serde_json::json;
use support::*;

/// A ready host with one open target (1) whose first document committed.
fn live(fake: &Fake, config: SupervisorConfig) -> (Supervisor, HostId, Vec<SupervisorEvent>) {
    let mut sup = supervisor_with(fake, config);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    sup.target_opened(host, 1);
    sup.send(
        host,
        Command::Create { target: 1, url: "http://a.test/".into(), nav: 1, cause: Cause::User, visible: true },
    );
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, |events| {
        events.iter().any(|e| matches!(e, SupervisorEvent::Event { event: Event::Load { .. }, .. })).then_some(())
    });
    (sup, host, seen)
}

fn raw(sup: &mut Supervisor, host: HostId, line: &str) {
    sup.send(host, Command::Test(json!({"raw": line})));
}

#[test]
fn every_malformed_line_ends_the_host_as_a_host_fault() {
    let cases: Vec<(String, &str)> = vec![
        (r#"{"event":"title","target":1,"gen":1,"title":5}"#.into(), "malformed_event:bad_title"),
        (r#"{"event":"security","target":1,"gen":1,"secure_content":1}"#.into(), "malformed_event:bad_secure_content"),
        ("this is not json".into(), "malformed_event:json"),
        ("[1,2,3]".into(), "malformed_event:not_an_object"),
        ("{}".into(), "malformed_event:no_event_name"),
        (r#"{"event":"launch_missiles","target":1,"gen":1}"#.into(), "malformed_event:unknown_event"),
        (r#"{"event":"title","target":1,"gen":1,"title":"t","extra":0}"#.into(), "malformed_event:unknown_field_extra"),
        (r#"{"event":"title","target":1,"gen":1,"gen":2,"title":"t"}"#.into(), "malformed_event:duplicate_key"),
        (r#"{"event":"title","target":1,"gen":1.0,"title":"t"}"#.into(), "malformed_event:bad_gen"),
        (r#"{"event":"title","target":1,"gen":1e0,"title":"t"}"#.into(), "malformed_event:bad_gen"),
        (r#"{"event":"title","target":1,"gen":-1,"title":"t"}"#.into(), "malformed_event:bad_gen"),
        (r#"{"event":"title","target":0,"gen":1,"title":"t"}"#.into(), "malformed_event:bad_target"),
        (r#"{"event":"title","target":9007199254740993,"gen":1,"title":"t"}"#.into(), "malformed_event:bad_target"),
        (r#"{"event":"title","target":1,"gen":1,"title":["t"]}"#.into(), "malformed_event:bad_title"),
        (r#"{"event":"title","target":1,"gen":1}"#.into(), "malformed_event:missing_title"),
        (r#"{"event":"commit","target":1,"gen":0,"nav":0,"url":"http://a.test/","secure_content":false}"#.into(), "malformed_event:bad_gen"),
        (r#"{"event":"commit","target":1,"gen":2,"nav":0,"url":"http://a.test/","secure_content":false,"error":0}"#.into(), "malformed_event:bad_error"),
        (r#"{"event":"commit","target":1,"gen":2,"nav":0,"url":"http://a.test/","secure_content":false,"error":-1.5}"#.into(), "malformed_event:bad_error"),
        (r#"{"event":"commit","target":1,"gen":2,"nav":0,"url":"http://a.test/","secure_content":false,"error":"-102"}"#.into(), "malformed_event:bad_error"),
        (r#"{"event":"commit","target":1,"gen":2,"nav":0,"url":"http://a.test/","secure_content":false,"error":4294967296}"#.into(), "malformed_event:bad_error"),
        (r#"{"event":"text_input","target":1,"gen":1,"mode":"secret","x":0,"y":0,"w":1,"h":1}"#.into(), "malformed_event:bad_mode"),
        (r#"{"event":"loading","target":1,"gen":1,"loading":true,"progress":1.5}"#.into(), "malformed_event:bad_progress"),
        (format!("{}{}", "[".repeat(200), "]".repeat(200)), "malformed_event:not_an_object"),
        // Nesting past serde_json's depth limit inside a field.
        (format!(r#"{{"event":"title","target":1,"gen":1,"title":{}{}}}"#, "[".repeat(200), "]".repeat(200)), "malformed_event:json"),
        (r#"{"event":"title","target":1,"gen":1,"title":"t"} trailing"#.into(), "malformed_event:json"),
        // Forged and impossible ids.
        (r#"{"event":"title","target":77,"gen":1,"title":"t"}"#.into(), "unknown_target"),
        (r#"{"event":"completed","id":424242,"ok":true}"#.into(), "unknown_request"),
        (r#"{"event":"hello","token":"x","pid":1,"protocol":1,"engine":"fake","build_id":"fake-1","test_hooks":true,"restore_full":false,"presentation":"frames"}"#.into(), "duplicate_hello"),
        (r#"{"event":"fatal","reason":"gave up"}"#.into(), "host_reported_fatal"),
    ];
    for (line, reason) in cases {
        let fake = fake("good", &[]);
        let (mut sup, host, mut seen) = live(&fake, config());
        let pid = sup.host_pid(host).unwrap();
        raw(&mut sup, host, &line);
        let decision = until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
        let (got, kind, _) = failed(&seen).unwrap();
        assert_eq!(got, reason, "line {line:.80}");
        assert_eq!(kind, FailureKind::HostFault, "line {line:.80}");
        assert_eq!(decision, Decision::WaitForUser);
        assert!(!alive(pid));
    }
}

/// Review finding 4 (`rv4`, inverted): a string a page chooses never ends its host. A lone
/// surrogate (JavaScript strings hold them; `JSON.stringify` writes `\ud83d`) becomes
/// U+FFFD; a page's text over its bound is cut; an address over 8,192 units ends only its
/// tab.
#[test]
fn a_string_a_page_chooses_never_ends_the_host() {
    let long = format!("http://a.test/?{}", "x".repeat(8192));
    let cases = [
        ("document.title = '\\ud83d'", r#"{"event":"title","target":1,"gen":1,"title":"\ud83d"}"#.to_owned()),
        (
            "console.log('\\udc00')",
            r#"{"event":"console","target":1,"gen":1,"level":"info","message":"\udc00"}"#.to_owned(),
        ),
        (
            "alert('\\ud800')",
            r#"{"event":"dialog","target":1,"gen":1,"req":1,"kind":"alert","message":"\ud800"}"#.to_owned(),
        ),
        ("a 5,000-unit title", format!(r#"{{"event":"title","target":1,"gen":1,"title":"{}"}}"#, "t".repeat(5000))),
        (
            "location = an address of 8,207 units",
            format!(r#"{{"event":"commit","target":1,"gen":2,"nav":0,"url":"{long}","secure_content":false}}"#),
        ),
        ("history.pushState to one", format!(r#"{{"event":"url","target":1,"gen":1,"url":"{long}"}}"#)),
    ];
    for (what, line) in cases {
        let fake = fake("good", &[]);
        let (mut sup, host, mut seen) = live(&fake, config());
        seen.clear();
        raw(&mut sup, host, &line);
        let event = until(&mut sup, Duration::from_secs(5), &mut seen, |events| {
            events.iter().find_map(|e| match e {
                SupervisorEvent::Event { event, .. } if event.target() == Some(1) => Some(event.clone()),
                _ => None,
            })
        });
        run_for(&mut sup, Duration::from_millis(200), &mut seen);
        assert!(failed(&seen).is_none(), "{what}: {:?}", failed(&seen));
        assert!(sup.is_ready(host), "{what}");
        match event {
            Event::Title { title, .. } if what.starts_with("document") => assert_eq!(title, "\u{FFFD}"),
            Event::Title { title, .. } => assert_eq!(title.len(), 1024, "{what}"),
            Event::Console { message, .. } => assert_eq!(message, "\u{FFFD}"),
            Event::Request { detail: native_engine::schema::RequestDetail::Dialog { message, .. }, .. } => {
                assert_eq!(message, "\u{FFFD}")
            }
            Event::TabFault { target: 1, reason, .. } => assert_eq!(reason, "url_too_long", "{what}"),
            other => panic!("{what}: {other:?}"),
        }
    }
}

#[test]
fn an_overlong_line_ends_the_host_before_its_end_arrives() {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&fake, config());
    sup.send(host, Command::Test(json!({"raw_no_newline": format!(r#"{{"event":"title","target":1,"gen":1,"title":"{}"#, "x".repeat(70_000))})));
    until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
    assert_eq!(failed(&seen).unwrap().0, "line_too_long");
}

#[test]
fn a_host_fault_names_its_tab_only_when_it_is_open_in_that_host() {
    let first = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&first, config());
    // The shell found the fault (say, a generation that went back) in target 1's message.
    seen.extend(sup.fail_host(host, "generation_not_increasing", Some(1)));
    assert_eq!(failed(&seen).unwrap(), ("generation_not_increasing".into(), FailureKind::HostFault, Some(1)));
    let other = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&other, config());
    seen.extend(sup.fail_host(host, "generation_not_increasing", Some(99)));
    assert_eq!(failed(&seen).unwrap().2, None, "a target the host never had names no tab");
}

#[test]
fn events_of_a_closed_target_are_dropped_not_fatal() {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&fake, config());
    sup.target_closed(host, 1);
    raw(&mut sup, host, r#"{"event":"title","target":1,"gen":1,"title":"late"}"#);
    raw(&mut sup, host, r#"{"event":"content_crash","target":1,"gen":1}"#);
    run_for(&mut sup, Duration::from_millis(400), &mut seen);
    assert!(failed(&seen).is_none(), "{:?}", summary(&seen));
    assert!(sup.counters(host).unwrap().closed_target_dropped >= 2);
}

#[test]
fn a_latest_state_value_of_an_older_document_is_dropped() {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&fake, config());
    seen.clear();
    raw(&mut sup, host, r#"{"event":"title","target":1,"gen":5,"title":"new"}"#);
    raw(&mut sup, host, r#"{"event":"title","target":1,"gen":4,"title":"old"}"#);
    run_for(&mut sup, Duration::from_millis(400), &mut seen);
    let titles: Vec<String> = seen
        .iter()
        .filter_map(|e| match e {
            SupervisorEvent::Event { event: Event::Title { title, .. }, .. } => Some(title.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(titles, vec!["new"]);
    assert_eq!(sup.counters(host).unwrap().latest_stale, 1);
}

#[test]
fn a_flood_of_latest_state_is_replaced_and_the_last_value_wins() {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&fake, config());
    seen.clear();
    let began = Instant::now();
    sup.send(
        host,
        Command::Test(json!({"repeat": 20_000, "line": r#"{"event":"title","target":1,"gen":1,"title":"spam"}"#})),
    );
    // The flood is written by its own thread in the host; "last" follows once it is all out.
    until(&mut sup, Duration::from_secs(30), &mut seen, |_| {
        log_lines(&fake).iter().any(|l| l.get("flood_written_ms").is_some()).then_some(())
    });
    raw(&mut sup, host, r#"{"event":"title","target":1,"gen":1,"title":"last"}"#);
    until(&mut sup, Duration::from_secs(30), &mut seen, |events| {
        events.iter().rev().find_map(|e| match e {
            SupervisorEvent::Event { event: Event::Title { title, .. }, .. } if title == "last" => Some(()),
            _ => None,
        })
    });
    assert!(failed(&seen).is_none());
    let counters = sup.counters(host).unwrap();
    let delivered =
        seen.iter().filter(|e| matches!(e, SupervisorEvent::Event { event: Event::Title { .. }, .. })).count();
    eprintln!("20,000 titles in {:?}: {delivered} delivered, counters {counters:?}", began.elapsed());
    assert!(counters.events_read >= 20_000);
}

#[test]
fn a_flood_of_queued_events_is_read_at_the_shells_pace_and_never_ends_the_host() {
    // 20,000 console lines and 20,000 permission requests: no rate is fatal (§7.4). The
    // shell parses 32 lines per open target per refresh and queues the tab's share of 32;
    // over it, console lines go to the tab's log ring (256, the oldest dropped) and requests
    // are answered as refused (§21.8). The host
    // waits in its writer. The kill deadline (1.5 s here) is far shorter than the flood:
    // time the reader spent paused is not the host's silence.
    for line in [
        r#"{"event":"console","target":1,"gen":1,"level":"info","message":"spam"}"#,
        r#"{"event":"permission_request","target":1,"gen":1,"req":7,"kind":"camera"}"#,
    ] {
        let fake = fake("good", &[]);
        let (mut sup, host, mut seen) = live(&fake, config());
        seen.clear();
        let began = Instant::now();
        sup.send(host, Command::Test(json!({"repeat": 20_000, "line": line})));
        let mut taken = 0usize;
        let end = Instant::now() + Duration::from_secs(40);
        let handled = |sup: &Supervisor, taken: usize| {
            let c = sup.counters(host).unwrap();
            taken + (c.log_dropped + c.requests_refused) as usize
        };
        while handled(&sup, taken) < 20_000 && Instant::now() < end {
            for event in sup.poll() {
                if matches!(&event, SupervisorEvent::Event { event: Event::Console { .. } | Event::Request { .. }, .. })
                {
                    taken += 1;
                }
                seen.push(event);
            }
            sup.wait(Duration::from_millis(16));
        }
        let counters = sup.counters(host).unwrap();
        eprintln!("{line:.40}: {taken} taken in {:?}, {counters:?}", began.elapsed());
        assert!(failed(&seen).is_none(), "{:?}", failed(&seen));
        assert_eq!(taken + (counters.log_dropped + counters.requests_refused) as usize, 20_000);
        // The tab got its share every refresh. With one open target the parse credit (32)
        // equals the share, so nothing is over it here; the neighbour test is.
        assert!(taken >= 1_000, "{taken} {counters:?}");
        assert!(counters.read_pauses > 0);
        assert!(counters.waiting_peak <= 512);
        // The flood was slowed to the parse pace: 20,000 lines at 32 per 16 ms.
        assert!(began.elapsed() > Duration::from_secs(2), "{:?}", began.elapsed());
        assert!(sup.is_ready(host));
    }
}

#[test]
fn a_shell_that_falls_behind_does_not_kill_its_host() {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&fake, config());
    sup.send(
        host,
        Command::Test(
            // Loads always queue (cross-document); console lines would go to the log ring.
            json!({"repeat": 5_000, "line": r#"{"event":"load","target":1,"gen":1}"#}),
        ),
    );
    // The shell's thread is busy for twice the kill deadline: nothing is taken, the
    // reader stops at max_waiting and the heartbeats wait in the socket.
    std::thread::sleep(Duration::from_millis(3000));
    let counters = sup.counters(host).unwrap();
    assert!(counters.read_pauses_behind > 0, "{counters:?}");
    run_for(&mut sup, Duration::from_secs(4), &mut seen);
    assert!(failed(&seen).is_none(), "{:?}", failed(&seen));
    assert!(sup.is_ready(host));
}

#[test]
fn a_host_that_stops_reading_is_dropped_and_the_shell_never_blocks() {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&fake, config());
    sup.send(host, Command::Test(json!({"stop_reading": true})));
    run_for(&mut sup, Duration::from_millis(100), &mut seen);
    let began = Instant::now();
    let mut worst = Duration::ZERO;
    for n in 0..400 {
        let one = Instant::now();
        sup.send(
            host,
            Command::Navigate {
                target: 1,
                url: format!("http://a.test/{}{n}", "x".repeat(8000)),
                nav: 2 + n,
                cause: Cause::User,
            },
        );
        worst = worst.max(one.elapsed());
    }
    let total = began.elapsed();
    until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
    assert_eq!(failed(&seen).unwrap().0, "host_not_draining");
    assert!(
        worst < Duration::from_millis(20) && total < Duration::from_millis(500),
        "worst send {worst:?}, all {total:?}"
    );
}

#[test]
fn a_hung_host_is_shown_not_responding_then_killed_and_reaped() {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&fake, config());
    let pid = sup.host_pid(host).unwrap();
    sup.send(host, Command::Test(json!({"hang": true})));
    let quiet = until(&mut sup, Duration::from_secs(5), &mut seen, |events| {
        events
            .iter()
            .find_map(|e| matches!(e, SupervisorEvent::Responding { responding: false, .. }).then_some(Instant::now()))
    });
    let decision = until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
    assert_eq!(failed(&seen).unwrap(), ("host_unresponsive".into(), FailureKind::PageCausable, None));
    assert_eq!(decision, Decision::Restart);
    assert!(quiet.elapsed() < Duration::from_secs(5));
    assert!(!alive(pid));
}

#[test]
fn a_crashed_host_is_reaped_with_what_it_left_behind() {
    for action in [json!({"exit": 1}), json!({"abort": true})] {
        let fake = fake("good", &[]);
        let (mut sup, host, mut seen) = live(&fake, config());
        let pid = sup.host_pid(host).unwrap();
        sup.send(host, Command::Test(json!({"spawn_child": true})));
        let child = {
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(child) = log_lines(&fake).iter().find_map(|l| l["child"].as_u64()) {
                    break child as i32;
                }
                assert!(Instant::now() < end, "no child");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        assert!(alive(child));
        sup.send(host, Command::Test(action.clone()));
        let decision = until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
        assert_eq!(failed(&seen).unwrap(), ("host_died".into(), FailureKind::PageCausable, None), "{action}");
        assert_eq!(decision, Decision::Restart);
        assert!(!alive(pid), "{action}: host not reaped");
        // The grandchild was in the host's process group. A zombie is gone for this purpose
        // (in a container whose init never reaps, it stays one).
        let end = Instant::now() + Duration::from_secs(2);
        while running(child) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!running(child), "{action}: the host's child outlived it");
    }
}

/// A helper that left the host's process group and session (`setsid`, as a compromised
/// WebKit network process could) still ends with its host: when the supervisor kills the
/// host (a stop past its grace, a failure), and when the host dies on its own. Linux: the
/// host's cgroup, or (without one) the tree remembered while the host is busy. macOS: the
/// kill's walk of the tree, and the tree remembered on each fork (kqueue).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_helper_in_a_session_of_its_own_does_not_outlive_its_host() {
    for how in ["killed", "crashed"] {
        let fake = fake("good", &[]);
        let (mut sup, host, mut seen) = live(&fake, config());
        let pid = sup.host_pid(host).unwrap();
        sup.send(host, Command::Test(json!({"spawn_escapee": true})));
        let escapee = {
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(child) = log_lines(&fake).iter().find_map(|l| l["escapee"].as_u64()) {
                    break child as i32;
                }
                assert!(Instant::now() < end, "no escapee");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        // It really left: its own group (and session: setsid has run once it is `sleep`).
        let end = Instant::now() + Duration::from_secs(5);
        let group = |p: i32| {
            std::process::Command::new("/bin/ps")
                .args(["-o", "pgid=", "-p", &p.to_string()])
                .output()
                .ok()
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        while group(escapee) != Some(escapee.to_string()) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(group(escapee), Some(escapee.to_string()), "the escapee did not leave the host's group");
        // Linux without a cgroup: remembered by the busy-only scan (every 500 ms).
        std::thread::sleep(Duration::from_millis(800));
        match how {
            "killed" => {
                seen.extend(sup.fail_host(host, "test_kill", None));
            }
            _ => {
                sup.send(host, Command::Test(json!({"exit": 1})));
            }
        }
        until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
        assert!(!alive(pid), "{how}: host not reaped");
        let end = Instant::now() + Duration::from_secs(2);
        while running(escapee) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!running(escapee), "{how}: the helper in its own session outlived its host");
    }
}

/// A host that dies 50 ms after its hello, every time.
fn crash_loop(config: SupervisorConfig) -> (Supervisor, Fake) {
    let fake = fake("good", &[]);
    let sup = supervisor_with(&fake, config);
    (sup, fake)
}

fn start_and_crash(sup: &mut Supervisor, by: Start) -> Result<Decision, Refusal> {
    let host = sup.ensure_host(&slot(), by)?;
    let mut seen = Vec::new();
    until(sup, Duration::from_secs(5), &mut seen, ready);
    sup.send(host, Command::Test(json!({"exit": 3})));
    Ok(until(sup, Duration::from_secs(5), &mut seen, reaped))
}

#[test]
fn a_crash_loop_stops_after_three_strikes_until_the_user_reloads() {
    let (mut sup, _fake) = crash_loop(config());
    // The user's first start, then automatic restarts while the slot says so.
    let mut decision = start_and_crash(&mut sup, Start::User).unwrap();
    let mut automatic = 0;
    while decision == Decision::Restart {
        automatic += 1;
        assert!(automatic <= 3, "restarted for ever");
        decision = start_and_crash(&mut sup, Start::Automatic).unwrap();
    }
    assert_eq!(automatic, 3);
    assert_eq!(sup.slot(&slot()).unwrap().strikes, 3);
    // Neither the shell nor an agent starts another; the user does, and clears the strikes.
    assert_eq!(sup.ensure_host(&slot(), Start::Automatic), Err(Refusal::RestartLimit));
    assert_eq!(sup.ensure_host(&slot(), Start::Agent), Err(Refusal::RestartLimit));
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    assert_eq!(sup.slot(&slot()).unwrap().strikes, 0);
    assert!(sup.host_pid(host).is_some());
}

#[test]
fn an_agent_that_retries_gets_at_most_three_more_hosts() {
    let (mut sup, _fake) = crash_loop(config());
    start_and_crash(&mut sup, Start::User).unwrap();
    let mut hosts = 0;
    while start_and_crash(&mut sup, Start::Agent).is_ok() {
        hosts += 1;
        assert!(hosts <= 3);
    }
    assert_eq!(hosts, 3);
    assert_eq!(sup.ensure_host(&slot(), Start::Agent), Err(Refusal::RestartLimit));
}

#[test]
fn a_healthy_run_removes_one_strike_not_all() {
    let healthy = Duration::from_millis(400);
    let config = SupervisorConfig {
        restart: RestartLimits { max_strikes: 3, healthy_run_ns: healthy.as_nanos() as u64 },
        ..config()
    };
    let (mut sup, _fake) = crash_loop(config);
    start_and_crash(&mut sup, Start::User).unwrap();
    start_and_crash(&mut sup, Start::Automatic).unwrap();
    start_and_crash(&mut sup, Start::Automatic).unwrap();
    assert_eq!(sup.slot(&slot()).unwrap().strikes, 2);
    // A run longer than the healthy time, then a crash: one strike off, one on.
    let host = sup.ensure_host(&slot(), Start::Automatic).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    run_for(&mut sup, healthy + Duration::from_millis(100), &mut seen);
    sup.send(host, Command::Test(json!({"exit": 3})));
    let decision = until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
    assert_eq!(sup.slot(&slot()).unwrap().strikes, 2);
    assert_eq!(decision, Decision::Restart);
}

#[test]
fn no_replacement_starts_before_the_old_host_is_reaped() {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&fake, config());
    sup.send(host, Command::Test(json!({"exit": 1})));
    until(&mut sup, Duration::from_secs(5), &mut seen, failed);
    // Between the failure and the reap the slot refuses every start, the user's too.
    if reaped(&seen).is_none() {
        assert_eq!(sup.ensure_host(&slot(), Start::User), Err(Refusal::Reaping));
    }
    until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
    assert!(sup.ensure_host(&slot(), Start::User).is_ok());
}

/// Per-tab fairness (§20.16, contract §21.8): a page that floods its tab's console and
/// requests uses its own share; the other tab's events all arrive, and every request over
/// the share is answered (refused) at once, so no page waits for an answer.
#[test]
fn a_flooding_tab_uses_its_share_and_its_neighbour_gets_through() {
    // The parse credit stays §7.4's 32 reads per open target per refresh: the shares, not a
    // larger credit, are what §21.8 adds (review finding 7).
    let defaults = native_engine::channel::ChannelConfig::default();
    assert_eq!(defaults.parse_per_target, 32, "§7.4: 32 reads per open target per refresh");
    assert_eq!(defaults.reads_per_target, 32);
    // Shares off and on with the parse credit held equal (the default).
    let mut off = config();
    off.channel.reads_per_target = u32::MAX;
    let old = neighbour_under_flood(off, false);
    let new = neighbour_under_flood(config(), true);
    eprintln!("neighbour's last title under a flood, parse credit 32: shares off {old:?}, shares on {new:?}");
    #[cfg(feature = "timing-tests")]
    // The shares bound what one tab queues; its neighbour's delay is set by the parse
    // credit and the host's round-robin (§21.8), so only a ceiling is asserted.
    assert!(new < Duration::from_secs(4), "shares off {old:?}, on {new:?}");
}

/// For the record (`--ignored`): the same flood with the parse credit at 32 and 128, shares
/// off and on (§21.8's table).
#[test]
#[ignore]
fn the_neighbours_delay_by_parse_credit_and_shares() {
    for parse in [32u32, 128] {
        for round in 0..3 {
            let mut off = config();
            off.channel.reads_per_target = u32::MAX;
            off.channel.parse_per_target = parse;
            let mut on = config();
            on.channel.parse_per_target = parse;
            let (a, b) = (neighbour_under_flood(off, false), neighbour_under_flood(on, true));
            eprintln!("table: parse {parse}, run {round}: shares off {a:?}, shares on {b:?}");
        }
    }
}

fn neighbour_under_flood(config: SupervisorConfig, shares: bool) -> Duration {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = live(&fake, config);
    sup.target_opened(host, 2);
    sup.send(
        host,
        Command::Create { target: 2, url: "http://b.test/".into(), nav: 1, cause: Cause::User, visible: false },
    );
    until(&mut sup, Duration::from_secs(5), &mut seen, |events| {
        events
            .iter()
            .any(|e| matches!(e, SupervisorEvent::Event { event: Event::Load { target: 2, .. }, .. }))
            .then_some(())
    });
    seen.clear();
    let began = Instant::now();
    sup.send(host, Command::Test(json!({"repeat": 20_000, "line": r#"{"event":"console","target":1,"gen":1,"level":"info","message":"spam"}"#})));
    sup.send(host, Command::Test(json!({"repeat": 5_000, "line": r#"{"event":"permission_request","target":1,"gen":1,"req":9,"kind":"camera"}"#})));
    // The neighbour's titles, written while the flood runs.
    for n in 0..50 {
        raw(&mut sup, host, &format!(r#"{{"event":"title","target":2,"gen":1,"title":"t{n}"}}"#));
    }
    let last = until(&mut sup, Duration::from_secs(30), &mut seen, |events| {
        events.iter().any(|e| matches!(e, SupervisorEvent::Event { event: Event::Title { target: 2, title, .. }, .. } if title == "t49")).then(|| began.elapsed())
    });
    let counters = sup.counters(host).unwrap();
    eprintln!("neighbour's last title after {last:?}; counters {counters:?}");
    assert!(failed(&seen).is_none());
    if !shares {
        return last;
    }
    assert!(counters.requests_refused > 0, "{counters:?}");
    // Every refused request was answered to the host.
    until(&mut sup, Duration::from_secs(30), &mut seen, |_| {
        (log_lines(&fake).iter().filter(|l| l.get("flood_written_ms").is_some()).count() == 2).then_some(())
    });
    run_for(&mut sup, Duration::from_millis(300), &mut seen);
    let refused = sup.counters(host).unwrap().requests_refused;
    until(&mut sup, Duration::from_secs(30), &mut seen, |_| {
        let answers =
            log_lines(&fake).iter().filter(|l| l["cmd"]["cmd"] == "answer" && l["cmd"]["allow"] == false).count()
                as u64;
        (answers >= refused).then_some(())
    });
    last
}
