use super::*;
use std::process::{Command, Stdio};

#[test]
fn graphics_setup_is_process_local_and_can_finish_after_the_requester_is_gone() {
    let mut first = Graphics::default();
    first.begin(b"unrelated manifest");
    assert!(!first.requested && GRAPHICS_START.get().is_none());
    first.schedule();
    assert!(first.requested);
    drop(first);
    let mut second = Graphics::default();
    second.schedule();
    assert!(!second.requested);
    // Only the test waits. The completion record is published after the
    // private IOSurface is released and contains no pointer to its owner.
    let &(created, begin, elapsed) = GRAPHICS_DONE.wait();
    assert!(created);
    assert!(begin + elapsed <= GRAPHICS_START.get().unwrap().elapsed().as_micros());
    println!("private graphics setup took {elapsed} us");
}

#[test]
fn pending_confirmations_wake_without_consuming_the_command_or_role_bytes() {
    let (mut shell, mut host) = UnixStream::pair().unwrap();
    shell.set_read_timeout(Some(TICK)).unwrap();
    let (mut a, mut c1) = UnixStream::pair().unwrap();
    let (mut b, mut c2) = UnixStream::pair().unwrap();
    a.set_nonblocking(true).unwrap();
    b.set_nonblocking(true).unwrap();
    let mut mark = [0];
    let wait = |s: &UnixStream, a: &UnixStream, b: &UnixStream, limit| {
        sys::wait_first_or_other(s.as_fd(), [a.as_fd(), b.as_fd()].into_iter(), limit).unwrap()
    };
    assert!(!wait(&shell, &a, &b, Duration::ZERO));
    assert_eq!(b.read(&mut mark).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    c2.write_all(b"b").unwrap();
    // Reproduce the old read after the nonblocking role check.
    let start = Instant::now();
    let err = shell.read(&mut mark).unwrap_err();
    assert!(matches!(err.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock));
    let old = start.elapsed();
    let now = Instant::now();
    assert!(!wait(&shell, &a, &b, TICK));
    println!("pending mark: command_only_us={} both_us={}", old.as_micros(), now.elapsed().as_micros());
    b.read_exact(&mut mark).unwrap();
    assert_eq!(&mark, b"b");
    c1.write_all(b"a").unwrap();
    host.write_all(b"x").unwrap();
    assert!(wait(&shell, &a, &b, TICK));
    shell.read_exact(&mut mark).unwrap();
    assert_eq!(&mark, b"x");
    a.read_exact(&mut mark).unwrap();
    assert_eq!(&mark, b"a");
    drop(c1);
    assert!(!wait(&shell, &a, &b, TICK));
    assert_eq!(a.read(&mut mark).unwrap(), 0);
    drop(host);
    assert!(wait(&shell, &a, &b, TICK));
    assert_eq!(shell.read(&mut mark).unwrap(), 0);
}

#[test]
fn interrupted_start_is_never_an_ordinary_shutdown() {
    let timing = ShutdownTiming::default();
    let start = Instant::now();
    let earlier = start.checked_sub(Duration::from_micros(1)).unwrap();
    let done = (start + Duration::from_micros(1), "owner_change");
    let reap = Some(Duration::from_micros(666));
    assert!(timing.cancellation(done, reap, true).is_none());
    timing.first_escalation.set(("connecting_drop", start)).unwrap();
    assert!(timing.summary(done, Some(done.0)).is_none());
    assert!(timing.cancellation((earlier, "eof"), reap, true).is_none());
    assert!(timing.cancellation(done, None, true).is_none());
    assert_eq!(
        timing.cancellation(done, reap, true).unwrap(),
        "\nAXCANCEL phase=connecting reason=shell_drop end=owner_change tree_empty=true kill_to_reap_us=666\n"
    );
    assert!(timing.cancellation(done, reap, false).unwrap().contains("tree_empty=false"));
    timing.request();
    assert!(timing.cancellation(done, reap, true).is_none());
    let failed = ShutdownTiming::default();
    failed.escalate("protocol");
    failed.escalate("connecting_drop");
    assert!(failed.cancellation((Instant::now(), "eof"), reap, true).is_none());
}

#[test]
fn ordinary_stop_records_only_the_first_observed_deadline() {
    let timing = ShutdownTiming::default();
    let start = Instant::now();
    let done = start + Duration::from_micros(1234);
    let reaped = done + Duration::from_micros(6);
    assert!(timing.summary((done, "eof"), Some(reaped)).is_none());
    timing.request.set(start).unwrap();
    timing.request();
    assert_eq!(
        timing.summary((done, "eof"), Some(reaped)).unwrap(),
        "\nAXSTOP role_loop_us=1234 end=eof reap_seen_us=1240 escalation=none escalation_us=0\n"
    );
    timing.first_escalation.set(("stop_timeout", done)).unwrap();
    timing.escalate("owner_timeout");
    assert_eq!(
        timing.summary((reaped, "owner_change"), None).unwrap(),
        "\nAXSTOP role_loop_us=1240 end=owner_change reap_seen_us=0 escalation=stop_timeout escalation_us=1234\n"
    );
}

fn msg(tag: &[u8; 4], role: u32, child: u32) -> [u8; request::SIZE] {
    let mut b = [0; request::SIZE];
    b[..4].copy_from_slice(tag);
    b[4..8].copy_from_slice(&role.to_le_bytes());
    b[8..12].copy_from_slice(&child.to_le_bytes());
    b
}

#[test]
fn ordinary_content_pressure_never_authorizes_a_launch_or_weakens_limits() {
    let mut ids = ChildIds::default();
    assert!(ids.admit(102));
    for (reserved, live) in [(MAX_LIVE, MAX_LIVE), (MAX_TOTAL, 2), (MAX_TOTAL, MAX_LIVE)] {
        let response = capacity_reply(Role::Content, 102, reserved, live).unwrap().unwrap();
        assert_eq!(&response[..4], b"AXP1");
        assert_eq!(&response[4..8], &102u32.to_le_bytes());
        assert_eq!(&response[8..12], &[0; 4]);
        assert_eq!(&response[12..], b"AXC1");
        assert!(capacity_reply(Role::Rdd, 102, reserved, live).is_err());
    }
    assert!(!ids.admit(102));
    assert!(ids.admit(103));
    assert_eq!(capacity_reply(Role::Content, 103, MAX_TOTAL - 1, MAX_LIVE - 1), Ok(None));
    for (reserved, live) in [(1, 2), (MAX_TOTAL + 1, 0), (MAX_TOTAL, MAX_LIVE + 1)] {
        assert!(capacity_reply(Role::Content, 104, reserved, live).is_err());
    }
}

#[test]
fn no_replay_when_a_slot_has_been_freed() {
    let mut ids = ChildIds::default();
    assert!(!ids.admit(0));
    assert!(ids.admit(10));
    assert!(ids.admit(7)); // different launch threads
    assert!(!ids.admit(10));
    assert!(!ids.admit(7));
    assert!(ids.admit(135));
    assert!(ids.admit(8)); // oldest bit in the window
    assert!(!ids.admit(6));
    for id in 136..10000 {
        assert!(ids.admit(id));
        assert!(!ids.admit(id));
        assert!(!ids.admit(id - 128));
    }
    assert!(ids.admit(i32::MAX as u32));
    assert!(!ids.admit(i32::MAX as u32 + 1));
    assert!(!ids.admit(1));
}

#[test]
fn release_contracts_are_distinct_and_cannot_specify_a_pid() {
    for (tag, op) in [(b"AXQ1", Release::Keep), (b"AXQ2", Release::Retire), (b"AXS2", Release::StopContent)] {
        for role in [1, 2] {
            let b = msg(tag, role, 83);
            if role == 2 && op == Release::StopContent {
                assert!(request::parse(&b, BUILD).is_err());
                continue;
            }
            let Request::Release(r, id, actual) = request::parse(&b, BUILD).unwrap() else { panic!() };
            assert_eq!(r, if role == 1 { Role::Content } else { Role::Rdd });
            assert_eq!(actual, op);
            assert_eq!(id, 83);
            let ack = actual.ack(id);
            assert_eq!(&ack[..4], tag);
            assert_eq!(&ack[4..8], &83u32.to_le_bytes());
            assert_eq!(&ack[8..], &[0; 8]);
            for offset in 12..b.len() {
                let mut invalid = b;
                invalid[offset] = 1;
                assert!(request::parse(&invalid, BUILD).is_err());
            }
        }
        for bad in [msg(tag, 0, 1), msg(tag, 3, 1), msg(tag, 1, 0), msg(tag, 1, u32::MAX)] {
            assert!(request::parse(&bad, BUILD).is_err());
        }
    }
}

#[test]
fn exact_role_start_and_separate_profile() {
    let mut b = msg(b"AXP1", 1, 83);
    for (i, w) in [5u32, 15, 32, 12, 8].into_iter().enumerate() {
        b[12 + 4 * i..16 + 4 * i].copy_from_slice(&w.to_le_bytes());
    }
    b[32..70].copy_from_slice(b"{12345678-9abc-4def-8123-456789abcdef}");
    b[70..].copy_from_slice(BUILD.as_bytes());
    let start = |b: &[u8; request::SIZE]| {
        let Request::Start(start) = request::parse(b, BUILD).ok()? else { return None };
        Some(start)
    };
    let content = start(&b).unwrap();
    let args = content.arguments(Path::new("/engine"), Path::new("/app"), Path::new("/scratch"), 44).unwrap();
    let args: Vec<_> = args.iter().map(|x| x.to_str().unwrap()).collect();
    for pair in [
        ["-profile", "/scratch"],
        ["-appDir", "/app"],
        ["-sbLevel", "3"],
        ["-sbAppPath", "/engine"],
        ["-parentPid", "44"],
    ] {
        assert_eq!(args.windows(2).filter(|v| *v == pair).count(), 1);
    }
    assert!(args.contains(&"-sbStartup"));
    assert_eq!(args.last(), Some(&"tab"));
    for (at, v) in [(4, 3), (8, 0), (16, 8), (16, 0x80), (20, 0), (24, 0), (33, 0), (36, b'/'), (42, b'Z'), (82, b'X')]
    {
        let mut bad = b;
        bad[at] = v;
        assert!(start(&bad).is_none());
    }
    b[4] = 2;
    assert!(start(&b).is_none());
    b[16] = 12;
    b[28] = 0;
    assert_eq!(start(&b).unwrap().role, Role::Rdd);
}

#[test]
fn kernel_exit_is_bound_while_the_direct_child_is_alive() {
    // A single, fixed local stream copier. No files, network or signals.
    let mut child = Command::new("/bin/cat")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let id = Identity::record(pid).unwrap();
    assert!(Identity { version: id.version.wrapping_add(1), ..id }.watch().is_err());
    assert!(Identity { unique: id.unique.wrapping_add(1), ..id }.watch().is_err());
    let watch = id.watch().unwrap();
    assert_eq!(id.verified_exit(&watch), Err("retire_without_exit"));
    drop(child.stdin.take());
    sys::wait_exit_keep(pid).unwrap();
    let after = sys::proc_info(pid);
    println!(
        "held exit has_proc_info={} matches_before_exit={}",
        after.is_some(),
        after.is_some_and(|p| p.unique == id.unique && p.version == id.version && p.zombie)
    );
    assert!(id.verified_exit(&sys::ProcQueue::new().unwrap()).is_err());
    id.verified_exit(&watch).unwrap();
    assert!(id.verified_exit(&watch).is_err());
    assert!(child.wait().unwrap().success());
    assert!(id.verified_exit(&watch).is_err());
}
