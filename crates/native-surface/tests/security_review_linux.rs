//! Security review of engine-surface-v2 (docs/native/reviews/surface-v2-security.md):
//! Linux transport (SCM_RIGHTS, memfd).
//!
//! L1 and L2 FAILED at 97e154638 (reproducers); the fix round made them pass. Fix round 2
//! rewrote the L1 limit test to open real descriptors for a measured worst case, so it can
//! fail again (the fix round's version restated the ledger's formula). The tests
//! change this process's descriptor limit, so they hold one lock.
#![cfg(target_os = "linux")]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Mutex;

use native_surface::fd::*;
use native_surface::state::{Ledger, Limits};
use native_surface::wire::*;

static PROCESS: Mutex<()> = Mutex::new(());

fn shm_add(width: u32, height: u32) -> BufferAdd {
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[0] = Plane { offset: 0, stride: width * 4 };
    BufferAdd {
        target: 1,
        total_bytes: width as u64 * 4 * height as u64,
        modifier: MODIFIER_LINEAR,
        buffer_id: 1,
        width,
        height,
        fourcc: FOURCC_ARGB8888,
        role: Role::Content,
        storage: Storage::Shm,
        plane_count: 1,
        color: ColorSpace::Srgb,
        alpha: AlphaMode::Premultiplied,
        planes,
    }
}

fn status_kb(field: &str) -> u64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap();
    text.lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

/// L1 (mechanism; still true). When the shell process is out of descriptors, the kernel
/// cannot install an honest host's BUFFER_ADD descriptor and reports MSG_CTRUNC, which
/// fails that channel (the message is lost). The fix keeps the shell from getting there:
/// see `protocol_limits_fit_the_descriptor_limit`.
#[test]
fn descriptor_pressure_in_the_shell_fails_an_honest_channel() {
    let _guard = PROCESS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (shell, host) = socketpair().unwrap();
    let add = shm_add(64, 64);
    let memfd = memfd("honest", add.total_bytes as usize, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW).unwrap();
    let encoded = encode(1, &Msg::BufferAdd(add)).unwrap();
    send(host.as_raw_fd(), encoded.as_bytes(), &[memfd.as_raw_fd()], false).unwrap();
    drop(memfd);

    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
    let original = limit;
    // No descriptor number is free any more (what a peer that pinned ours looks like).
    // Open descriptors stay valid below a lowered limit; only new ones are refused.
    limit.rlim_cur = 0;
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let received = receive(shell.as_raw_fd(), std::process::id(), Direction::HostToShell, true);
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &original) }, 0);

    match received {
        Received::Fatal(reason) => assert_eq!(reason, "too_many_descriptors"),
        Received::Message { .. } => {
            panic!("the descriptor was installed although no number was free")
        }
        _ => panic!("unexpected receive result"),
    }
}

/// L1 (fixed). The worst case a host can force through the receiver, in real descriptors,
/// fits the shell's descriptor limit for every channel the process ledger admits, with
/// the shell's own reserve left over. The worst case is measured, not computed from the
/// ledger's formula: one receiver is driven as far as a host can drive it (every buffer
/// it accepts as a one-descriptor dma-buf, a fenced frame waiting in every role of every
/// target, one message in flight), the descriptors the transport then holds are counted
/// from the receiver's own state, and that many real descriptors are opened for each
/// admitted channel. If the receiver lets a host hold more than the ledger reserved, or
/// the ledger hands out more than the limit allows, opening them fails with EMFILE.
#[test]
fn protocol_limits_fit_the_descriptor_limit() {
    use native_surface::state::{Action, HandleFacts, HandleKey, Receiver};
    let _guard = PROCESS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    const RESERVE: usize = 256;
    /// What the Linux transport holds per waiting frame: the explicit acquire fence and
    /// the buffer's exported write fence (bench `await_fence`).
    const FENCES_PER_WAITING_FRAME: usize = 2;
    let limits = Limits::default();

    // One channel driven to its worst case.
    let me = std::process::id();
    let mut rx = Receiver::new(limits, [5; 32], me, CAPS_MASK);
    let mut seq = 0u64;
    let mut host = |rx: &mut Receiver, msg: Msg, facts: Option<HandleFacts>| {
        seq += 1;
        let envelope = decode(encode(seq, &msg).unwrap().as_bytes()).unwrap();
        let mut out = Vec::new();
        rx.on_message(&envelope, me, facts, 1, &mut out).map(|_| out)
    };
    let connect = Connect {
        token: [5; 32],
        host_pid: me,
        version_major: VERSION_MAJOR,
        version_minor: 0,
        capabilities: CAPS_MASK,
    };
    host(&mut rx, Msg::Connect(connect), None).unwrap();
    let mut buffers = Vec::new();
    'targets: for target in 1..=limits.max_targets as u64 {
        rx.bind_target(target, 1, (1, 1), 1).unwrap();
        let config = TargetConfig {
            target,
            config_seq: 1,
            logical_width: 64,
            logical_height: 64,
            scale_120: 120,
            color: ColorSpace::Srgb,
            flags: CONFIG_VISIBLE | CONFIG_FOCUSED,
            frame_rate: 120,
        };
        rx.note_config(&config).unwrap();
        for (role, buffer_id) in [(Role::Content, 1u32), (Role::Popup, 2)] {
            let mut add = shm_add(64, 64);
            (add.target, add.buffer_id, add.role, add.storage) = (target, buffer_id, role, Storage::DmaBuf);
            let mut facts = HandleFacts::new(HandleKey(9, target * 4 + buffer_id as u64), add.total_bytes);
            facts.descriptors = 1;
            if rx.registered_descriptors() + 1 > limits.max_channel_descriptors {
                break 'targets; // the next one fails the channel ("descriptor_budget")
            }
            host(&mut rx, Msg::BufferAdd(add), Some(facts)).expect("registration within the budget");
            buffers.push((target, buffer_id, role));
        }
    }
    let mut frame_id = 0;
    for (target, buffer_id, role) in buffers {
        let tick = rx.begin_frame(target, 1, 8_333_333).unwrap().map_or(0, |tick| tick.sequence);
        frame_id += 1;
        let frame = Frame {
            target,
            frame_id,
            document_generation: 1,
            navigation_generation: 1,
            begin_frame_seq: tick,
            input_seq: 0,
            paint_time_ns: 0,
            send_time_ns: 0,
            identity: 1,
            buffer_id,
            config_seq: 1,
            role,
            flags: FRAME_ACQUIRE_FENCE,
            content_width: 64,
            content_height: 64,
            logical_width: 64,
            logical_height: 64,
            scale_120: 120,
            popup_x: 0,
            popup_y: 0,
            damage: vec![],
        };
        let out = host(&mut rx, Msg::Frame(frame), None).expect("a fenced frame");
        assert!(out.iter().any(|a| matches!(a, Action::AwaitFence { .. })), "the frame did not wait: {out:?}");
    }
    let held = rx.registered_descriptors() + rx.waiting_frames() * FENCES_PER_WAITING_FRAME;
    let worst = held + MAX_PLANES + 1; // plus one message in flight (4 planes + 1 fence)

    // Every channel the process ledger admits, at that worst case, in real descriptors.
    let mut before = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) }, 0);
    let ledger = Ledger::for_process(u64::MAX / 2, RESERVE);
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
    let mut channels = Vec::new();
    while let Ok(reservation) = ledger.open_channel(&limits) {
        channels.push(reservation);
    }
    let probe = memfd("descriptor-probe", 4096, 0).unwrap();
    let mut held_fds: Vec<OwnedFd> = Vec::with_capacity(channels.len() * worst + RESERVE);
    let mut failed_at = None;
    for index in 0..channels.len() * worst + RESERVE / 2 {
        let fd = unsafe { libc::fcntl(probe.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            failed_at = Some(index);
            break;
        }
        held_fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    let opened = held_fds.len();
    drop(held_fds);
    println!(
        "{{\"worst_case_per_channel\":{worst},\"registered\":{},\"waiting_frames\":{},\"reserved_per_channel\":{},\"soft_limit_before\":{},\"soft_limit\":{},\"hard_limit\":{},\"channels_admitted\":{},\"real_descriptors_opened\":{opened}}}",
        rx.registered_descriptors(),
        rx.waiting_frames(),
        limits.channel_descriptors(),
        before.rlim_cur,
        limit.rlim_cur,
        limit.rlim_max,
        channels.len()
    );
    assert_eq!(rx.waiting_frames() as u64, frame_id, "every fenced frame is waiting");
    assert_eq!(
        failed_at, None,
        "{} admitted channels x {worst} descriptors (+{} of the shell's reserve) ran out at {failed_at:?} (soft limit {})",
        channels.len(),
        RESERVE / 2,
        limit.rlim_cur
    );
    assert!(
        channels.len() >= 4,
        "three engines and several identities need at least 4 channels; {} fit",
        channels.len()
    );
    drop(channels);
    assert!(ledger.open_channel(&limits).is_ok(), "closed channels return their reservation");
}

/// L2. hugetlbfs files are accepted as Shm. A fault on a hugetlb mapping raises SIGBUS
/// when the huge page pool is empty (after the host punches a hole, or with
/// MAP_NORESERVE semantics), and no seal prevents that. No engine needs hugetlb buffers.
#[test]
fn a_hugetlb_memfd_is_not_accepted_as_shm() {
    let _guard = PROCESS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let name = std::ffi::CString::new("huge").unwrap();
    let raw =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING | libc::MFD_HUGETLB) };
    if raw < 0 {
        println!("memfd_create(MFD_HUGETLB) unavailable: {}", std::io::Error::last_os_error());
        return;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // 512 x 1024 BGRA = 2 MiB, one huge page.
    let add = shm_add(512, 1024);
    assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), add.total_bytes as libc::off_t) }, 0);
    assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW,) }, 0);
    let result = validate_buffer(vec![fd], &add).map(|_| ());
    println!("hugetlb memfd: {result:?}");
    assert_eq!(result, Err("not_shm"), "the hugetlbfs file got past the filesystem check (to mmap or beyond)");
}

/// L3 (fact; passes today). A sealed memfd may be sparse. The pages appear when the
/// shell reads them and count as the shell's resident memory, so the kernel's
/// out-of-memory killer sees a large shell next to a small host.
#[test]
fn reading_a_sparse_host_buffer_is_charged_to_the_shell() {
    let _guard = PROCESS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // 4096 x 4096 BGRA = 64 MiB, never written by the "host".
    let add = shm_add(4096, 4096);
    let fd = memfd("sparse", add.total_bytes as usize, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW).unwrap();
    let (buffer, facts) = validate_buffer(vec![fd], &add).expect("a sparse sealed memfd is accepted");
    assert_eq!(facts.bytes, add.total_bytes);
    let before = status_kb("RssShmem:");
    let mapping = buffer.mapping.as_ref().unwrap();
    let mut sum = 0u64;
    for offset in (0..mapping.len()).step_by(4096) {
        sum = sum.wrapping_add(mapping.read_u64(offset).unwrap_or(0));
    }
    let after = status_kb("RssShmem:");
    println!(
        "{{\"sparse_bytes\":{},\"shell_rss_shmem_kb_before\":{before},\"after\":{after},\"sum\":{sum}}}",
        add.total_bytes
    );
    assert!(
        after - before >= 60 * 1024,
        "expected about 64 MiB of new shmem RSS in the reader, got {} kB",
        after - before
    );
}
