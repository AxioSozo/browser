//! Spawn, hello and readiness with the fake host.

mod support;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::time::{Duration, Instant};

use native_engine::pin::Variant;
use native_engine::schema::Event;
use native_engine::{Cause, Command, Refusal, Supervisor, SupervisorConfig, SupervisorEvent};
use native_surface::restart::{Decision, FailureKind, Start};
use support::*;

#[test]
fn a_good_host_gets_only_the_channel_a_built_environment_and_the_pinned_argv() {
    // A variable of the shell's own environment must not reach the host.
    std::env::set_var("AXIO_CANARY_SECRET", "do-not-inherit");
    let fake = fake("good", &["--engine", "fake"]);
    // The profile's old preference files go; a link in user.js's place is replaced, its
    // target untouched.
    fs::create_dir_all(&fake.profile).unwrap();
    fs::set_permissions(&fake.profile, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(fake.profile.join("prefs.js"), b"user_pref('security.sandbox.content.level', 0);\n").unwrap();
    let outside = fake.dir.join("outside.txt");
    fs::write(&outside, b"keep").unwrap();
    symlink(&outside, fake.profile.join("user.js")).unwrap();

    let mut sup = supervisor(&fake);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    if let Some(SupervisorEvent::Ready { spawn_to_hello, pin_check, .. }) =
        seen.iter().find(|e| matches!(e, SupervisorEvent::Ready { .. }))
    {
        eprintln!("timing: pin check {pin_check:?}, spawn to hello {spawn_to_hello:?}");
    }
    let start = log_lines(&fake).into_iter().find(|l| l["start"] == true).expect("start line");
    let fds: Vec<u64> = start["fds"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect();
    // 0-2, the channel at 3, and the descriptor the listing itself opened.
    assert!(fds == [0, 1, 2, 3] || fds == [0, 1, 2, 3, 4], "inherited descriptors: {fds:?}");
    let env: Vec<String> = start["env"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
    assert!(
        !env.iter().any(|k| k == "AXIO_CANARY_SECRET" || k.starts_with("DYLD_") || k.starts_with("LD_")),
        "{env:?}"
    );
    let mut expected = vec!["HOME", "PATH", "AXIO_FAKE"];
    expected.retain(|k| !env.iter().any(|e| e == k));
    assert!(expected.is_empty(), "missing {expected:?} in {env:?}");
    assert!(
        // CoreFoundation sets __CF_USER_TEXT_ENCODING inside every new macOS process at its
        // start; the shell's envp does not carry it. Linux marks the tree.
        env.iter().all(|k| {
            ["HOME", "USER", "LOGNAME", "TMPDIR", "PATH", "AXIO_FAKE"].contains(&k.as_str())
                || (cfg!(target_os = "macos") && k == "__CF_USER_TEXT_ENCODING")
                || (cfg!(target_os = "linux") && k == "AXIO_HOST_TREE")
        }),
        "{env:?}"
    );
    let args: Vec<&str> = start["args"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(&args[1..], ["--scenario", "good", "--heartbeat-ms", "100", "--engine", "fake"]);
    assert!(args[0].ends_with("axio-fake-host") && args[0].starts_with(fake_root().to_str().unwrap()));

    assert!(!fake.profile.join("prefs.js").exists());
    assert_eq!(fs::read_to_string(fake.profile.join("user.js")).unwrap(), "// written by the shell\n");
    assert!(!fs::symlink_metadata(fake.profile.join("user.js")).unwrap().file_type().is_symlink());
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
    assert!(sup.is_ready(host));
}

/// Review finding 8: the descriptor rule must be able to fail. The shell holds three
/// descriptors that are not close-on-exec (an ordinary child inherits them, the control);
/// the host gets 0-3 and nothing else (4 is the one its own listing opens).
#[test]
fn a_descriptor_the_shell_left_inheritable_never_reaches_the_host() {
    let planted = [150u64, 151, 200];
    let mut pipe = [0i32; 2];
    // SAFETY: pipe() fills two descriptors; dup2, close and fcntl take plain integers.
    unsafe {
        assert_eq!(libc::pipe(pipe.as_mut_ptr()), 0);
        assert_eq!(libc::dup2(pipe[0], 150), 150);
        assert_eq!(libc::dup2(pipe[1], 151), 151);
        assert_eq!(libc::dup2(pipe[0], 200), 200);
        libc::close(pipe[0]);
        libc::close(pipe[1]);
        assert_eq!(libc::fcntl(150, libc::F_GETFD) & libc::FD_CLOEXEC, 0);
    }
    let listing = std::process::Command::new("/bin/ls").arg("/dev/fd").output().unwrap();
    let ordinary: Vec<u64> =
        String::from_utf8_lossy(&listing.stdout).split_whitespace().filter_map(|n| n.parse().ok()).collect();
    assert!(planted.iter().all(|fd| ordinary.contains(fd)), "control: an ordinary child got {ordinary:?}");
    let fake = fake("good", &[]);
    let mut sup = supervisor(&fake);
    sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    // SAFETY: closes the three descriptors planted above.
    unsafe {
        for fd in planted {
            libc::close(fd as i32);
        }
    }
    let start = log_lines(&fake).into_iter().find(|l| l["start"] == true).expect("start line");
    let fds: Vec<u64> = start["fds"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect();
    assert!(fds == [0, 1, 2, 3] || fds == [0, 1, 2, 3, 4], "the host started with {fds:?}");
}

#[test]
fn a_profile_others_can_write_is_refused_before_anything_starts() {
    let fake = fake("good", &[]);
    fs::create_dir_all(&fake.profile).unwrap();
    fs::set_permissions(&fake.profile, fs::Permissions::from_mode(0o770)).unwrap();
    let mut sup = supervisor(&fake);
    assert!(matches!(sup.ensure_host(&slot(), Start::User), Err(Refusal::Profile(_))));
    assert!(sup.hosts().is_empty() && !fake.log.exists());
}

#[test]
fn commands_wait_until_the_host_is_ready() {
    let fake = fake("good", &[]);
    let mut sup = supervisor(&fake);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    sup.target_opened(host, 1);
    // Sent before the hello was checked: held until then.
    sup.send(
        host,
        Command::Create { target: 1, url: "http://a.test/".into(), nav: 1, cause: Cause::User, visible: true },
    );
    assert!(!sup.is_ready(host));
    let mut seen = Vec::new();
    let commit = until(&mut sup, Duration::from_secs(5), &mut seen, |events| {
        events.iter().find_map(|e| match e {
            SupervisorEvent::Event { event: Event::Commit { target: 1, gen: 1, url, .. }, .. } => Some(url.clone()),
            _ => None,
        })
    });
    assert_eq!(commit, "http://a.test/");
    let ready_at = seen.iter().position(|e| matches!(e, SupervisorEvent::Ready { .. })).unwrap();
    let completed_at =
        seen.iter().position(|e| matches!(e, SupervisorEvent::Event { event: Event::Completed { .. }, .. })).unwrap();
    assert!(ready_at < completed_at);
    assert_eq!(commands_seen(&fake), vec!["create"]);
}

fn expect_refused_start(scenario: &str, reason: &str, kind: FailureKind) {
    let fake = fake(scenario, &[]);
    let mut sup = supervisor(&fake);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    sup.target_opened(host, 1);
    sup.send(
        host,
        Command::Create { target: 1, url: "http://a.test/".into(), nav: 1, cause: Cause::User, visible: true },
    );
    let pid = sup.host_pid(host).unwrap();
    let mut seen = Vec::new();
    let decision = until(&mut sup, Duration::from_secs(8), &mut seen, reaped);
    let (got, got_kind, target) = failed(&seen).unwrap();
    assert_eq!((got.as_str(), got_kind, target), (reason, kind, None), "{scenario}");
    assert!(!seen.iter().any(|e| matches!(e, SupervisorEvent::Ready { .. })), "{scenario} became ready");
    assert!(!commands_seen(&fake).contains(&"create".to_owned()), "{scenario}: an unchecked host received an address");
    // Never started again by itself: a refused start is no restart.
    assert_eq!(decision, if kind == FailureKind::HostFault { Decision::WaitForUser } else { Decision::Restart });
    assert!(sup.hosts().is_empty());
    assert!(!alive(pid), "{scenario}: the host was not reaped");
}

#[test]
fn a_host_whose_hello_is_wrong_is_ended_before_it_sees_an_address() {
    for (scenario, reason) in [
        ("wrong_token", "bad_hello"),
        ("wrong_pid", "bad_hello"),
        ("protocol_2", "bad_hello"),
        ("hello_bad_type", "malformed_event:bad_test_hooks"),
        ("fatal_at_start", "host_refused_to_start"),
        ("wrong_engine", "hello_engine_mismatch"),
        ("wrong_build", "hello_build_mismatch"),
        ("wrong_presentation", "presentation_mismatch"),
    ] {
        expect_refused_start(scenario, reason, FailureKind::HostFault);
    }
    expect_refused_start("exit_at_start", "host_died", FailureKind::PageCausable);
    expect_refused_start("no_hello", "connect_timeout", FailureKind::PageCausable);
}

#[test]
fn a_product_supervisor_refuses_a_host_with_test_hooks() {
    // A product pin of a test host: the pin passes, the hello does not.
    let fake = fake_with("good", &[], Variant::Product);
    let mut sup = Supervisor::new(SupervisorConfig { allow_test_hosts: false, ..config() });
    sup.configure_slot(slot(), spec(&fake));
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    // Test commands never leave a product supervisor.
    assert_eq!(sup.send(host, Command::Test(serde_json::json!({"exit": 0}))), None);
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
    assert_eq!(failed(&seen).unwrap().0, "test_host_in_product");
}

#[test]
fn a_pin_whose_variant_the_hello_contradicts_is_refused_even_where_test_hosts_are_allowed() {
    // The pin says product; the host's own hello says it has test hooks (M2.4 review,
    // proposal 6: the variant is never taken from a build id's name, and the host agrees).
    let fake = fake_with("good", &[], Variant::Product);
    let mut sup = Supervisor::new(config());
    sup.configure_slot(slot(), spec(&fake));
    sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
    assert_eq!(failed(&seen).unwrap().0, "hello_variant_mismatch");
}

#[test]
fn a_host_that_says_it_is_sandboxed_is_asked_about_at_the_kernel() {
    let fake = fake("says_sandboxed", &[]);
    let mut sup = Supervisor::new(config());
    let mut spec = spec(&fake);
    spec.require_sandbox = true;
    sup.configure_slot(slot(), spec);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    sup.target_opened(host, 1);
    sup.send(
        host,
        Command::Create { target: 1, url: "http://a.test/".into(), nav: 1, cause: Cause::User, visible: true },
    );
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
    assert_eq!(failed(&seen).unwrap().0, "host_not_sandboxed");
    assert!(!commands_seen(&fake).contains(&"create".to_owned()), "an unsandboxed host received an address");

    // Without the requirement the verdict is still reported, and it is the kernel's.
    let mut sup = supervisor(&fake);
    sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    let report = until(&mut sup, Duration::from_secs(5), &mut seen, |events| {
        events.iter().find_map(|e| match e {
            SupervisorEvent::Ready { sandbox, .. } => Some(sandbox.clone()),
            _ => None,
        })
    });
    assert_eq!(report.host_said, Some(true));
    assert!(report.verdict.is_err(), "{report:?}");
}

#[test]
fn a_stopped_host_leaves_no_process_and_costs_no_strike() {
    let fake = fake("good", &[]);
    let mut sup = supervisor(&fake);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    let pid = sup.host_pid(host).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    let began = Instant::now();
    sup.stop_host(host);
    // Reap first: no second host while the first is going.
    assert_eq!(sup.ensure_host(&slot(), Start::User), Err(Refusal::Reaping));
    until(&mut sup, Duration::from_secs(5), &mut seen, |e| {
        e.iter().any(|e| matches!(e, SupervisorEvent::Stopped { .. })).then_some(())
    });
    assert!(began.elapsed() < Duration::from_secs(2));
    assert!(!alive(pid));
    assert!(sup.hosts().is_empty());
    assert_eq!(sup.slot(&slot()).unwrap().strikes, 0);
    assert!(failed(&seen).is_none());
}
