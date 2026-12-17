//! Linux handle validation: every malformed descriptor is rejected and every received
//! descriptor is closed (counted through /proc/self/fd). Run with `--test-threads 1`:
//! the descriptor count is process-wide.
#![cfg(target_os = "linux")]

mod support;

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use native_surface::fd::*;
use native_surface::wire::*;
use std::result::Result;
use support::{mutate, Rng};

const W: u32 = 64;
const H: u32 = 32;
const STRIDE: u32 = 256;
const BYTES: usize = 4096 * 3; // >= STRIDE * H, page aligned

/// Every test counts this process's open descriptors, so they must not run at the same
/// time (plain `cargo test` runs them on several threads and the counts then disagree).
static DESCRIPTORS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn me() -> u32 {
    std::process::id()
}

fn add(storage: Storage, total_bytes: u64) -> BufferAdd {
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[0] = Plane { offset: 0, stride: STRIDE };
    BufferAdd {
        target: 1,
        total_bytes,
        modifier: MODIFIER_LINEAR,
        buffer_id: 1,
        width: W,
        height: H,
        fourcc: FOURCC_ARGB8888,
        role: Role::Content,
        storage,
        plane_count: 1,
        color: ColorSpace::Srgb,
        alpha: AlphaMode::Premultiplied,
        planes,
    }
}

fn frame(fence: bool) -> Frame {
    Frame {
        target: 1,
        frame_id: 1,
        document_generation: 1,
        navigation_generation: 1,
        begin_frame_seq: 1,
        input_seq: 0,
        paint_time_ns: 1,
        send_time_ns: 1,
        identity: 7,
        buffer_id: 1,
        config_seq: 1,
        role: Role::Content,
        flags: if fence { FRAME_ACQUIRE_FENCE } else { 0 },
        content_width: W,
        content_height: H,
        logical_width: W,
        logical_height: H,
        scale_120: 120,
        popup_x: 0,
        popup_y: 0,
        damage: vec![],
    }
}

fn sealed(bytes: usize) -> OwnedFd {
    memfd("t", bytes, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW).unwrap()
}

fn raw_open(path: &str, flags: libc::c_int) -> OwnedFd {
    let path = std::ffi::CString::new(path).unwrap();
    let fd = unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC, 0o600) };
    assert!(fd >= 0, "open {path:?}");
    unsafe { OwnedFd::from_raw_fd(fd) }
}

fn pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

fn eventfd() -> OwnedFd {
    unsafe { OwnedFd::from_raw_fd(libc::eventfd(0, libc::EFD_CLOEXEC)) }
}

/// A sealed udmabuf and its backing memfd, when /dev/udmabuf is usable.
fn dmabuf(bytes: usize) -> Option<(OwnedFd, OwnedFd)> {
    let backing = memfd("d", bytes, libc::F_SEAL_SHRINK).ok()?;
    let dmabuf = udmabuf(&backing, bytes).ok()?;
    Some((dmabuf, backing))
}

fn shm_result(fd: OwnedFd, total: u64) -> Result<u64, &'static str> {
    validate_buffer(vec![fd], &add(Storage::Shm, total)).map(|(_, facts)| facts.bytes)
}

fn dmabuf_result(fd: OwnedFd, total: u64) -> Result<u64, &'static str> {
    validate_buffer(vec![fd], &add(Storage::DmaBuf, total)).map(|(_, facts)| facts.bytes)
}

#[test]
fn shm_cases() {
    let _serial = DESCRIPTORS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let before = open_fd_count();
    let total = STRIDE as u64 * H as u64;
    {
        let good = sealed(BYTES);
        let mapping = WriteMapping::new(good.as_raw_fd(), BYTES).unwrap();
        assert!(mapping.write_u64(0, 0xfeed));
        let open = open_fd_count();
        let (buffer, facts) = validate_buffer(vec![good], &add(Storage::Shm, total)).unwrap();
        assert_eq!(facts.bytes, BYTES as u64);
        assert_eq!(buffer.read_stamp(), Some(0xfeed), "receiver reads the producer's pages");
        // F4: the shm descriptor is closed once mapped; the buffer costs no descriptor.
        assert!(buffer.fds.is_empty() && facts.descriptors == 0);
        assert_eq!(open_fd_count(), open - 1, "the shm descriptor stayed open");
        let read = buffer.mapping.as_ref().unwrap();
        assert_eq!(read.read_u64(4), None, "unaligned read");
        assert_eq!(read.read_u64(total as usize), None, "read past the mapping");
        let mut copy = [0u8; 8];
        assert!(read.copy_into(0, &mut copy) && u64::from_le_bytes(copy) == 0xfeed);
        assert!(!read.copy_into(total as usize - 4, &mut copy), "copy past the mapping");
    }
    let unsealed = memfd("t", BYTES, 0).unwrap();
    assert_eq!(shm_result(unsealed, total), Err("not_sealed"));
    let shrink_only = memfd("t", BYTES, libc::F_SEAL_SHRINK).unwrap();
    assert_eq!(shm_result(shrink_only, total), Err("not_sealed"));
    assert_eq!(shm_result(sealed(4096), total), Err("handle_too_small"));
    let dir = std::env::temp_dir().join(format!("axs2-{}", me()));
    std::fs::write(&dir, vec![0u8; BYTES]).unwrap();
    let file = raw_open(dir.to_str().unwrap(), libc::O_RDWR);
    std::fs::remove_file(&dir).unwrap();
    assert_eq!(shm_result(file, total), Err("not_sealed"), "regular file");
    if let Ok(shm) = std::fs::File::create_new(format!("/dev/shm/axs2-{}", me())) {
        shm.set_len(BYTES as u64).unwrap();
        std::fs::remove_file(format!("/dev/shm/axs2-{}", me())).unwrap();
        assert_eq!(shm_result(OwnedFd::from(shm), total), Err("not_sealed"), "/dev/shm file");
    }
    let (read_end, write_end) = pipe();
    assert_eq!(shm_result(read_end, total), Err("not_sealed"));
    drop(write_end);
    assert_eq!(shm_result(eventfd(), total), Err("not_sealed"));
    assert_eq!(shm_result(raw_open("/dev/null", libc::O_RDWR), total), Err("not_sealed"));
    let (a, b) = socketpair().unwrap();
    assert_eq!(shm_result(a, total), Err("not_sealed"));
    drop(b);
    // A sealed memfd reopened write-only: seals pass (per inode), the read map fails.
    let good = sealed(BYTES);
    let write_only = raw_open(&format!("/proc/self/fd/{}", good.as_raw_fd()), libc::O_WRONLY);
    assert_eq!(shm_result(write_only, total), Err("mmap_failed"));
    drop(good);
    // Storage the platform does not have.
    assert_eq!(
        validate_buffer(vec![sealed(BYTES)], &add(Storage::IoSurface, total)).map(|_| ()),
        Err("storage_not_on_platform")
    );
    assert_eq!(open_fd_count(), before, "descriptors leaked");
}

#[test]
fn dmabuf_and_fence_cases() {
    let _serial = DESCRIPTORS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let before = open_fd_count();
    let total = STRIDE as u64 * H as u64;
    let Some((good, backing)) = dmabuf(BYTES) else {
        println!("{{\"skipped\":\"/dev/udmabuf not usable\"}}");
        return;
    };
    {
        let writer = WriteMapping::new(backing.as_raw_fd(), BYTES).unwrap();
        assert!(writer.write_u64(0, 0xabcd));
        let (buffer, facts) = validate_buffer(vec![good], &add(Storage::DmaBuf, total)).unwrap();
        assert_eq!(facts.bytes, BYTES as u64);
        assert_eq!(facts.descriptors, 1, "a dma-buf plane stays open (GPU import, fence export)");
        assert!(buffer.mapping.is_some(), "udmabuf is CPU-mapped");
        assert_eq!(buffer.read_stamp(), Some(0xabcd));
        // F3: the shell collects pending writes without waiting; nothing is queued here.
        let writes = buffer.pending_writes().unwrap().expect("a dma-buf exports its writes");
        assert_eq!(fence_signalled(&writes), Ok(true));
    }
    assert_eq!(dmabuf_result(sealed(BYTES), total), Err("not_dmabuf"), "memfd as dmabuf");
    let (small, _small_backing) = dmabuf(4096).unwrap();
    assert_eq!(dmabuf_result(small, total), Err("handle_too_small"));
    let (source, _source_backing) = dmabuf(BYTES).unwrap();
    let fence = export_sync_file(&source, true).unwrap();
    assert_eq!(validate_fence(&fence), Ok(1), "exported stub fence is signalled");
    assert!(fence_wait(&fence, 10));
    assert_eq!(dmabuf_result(fence, total), Err("not_dmabuf"), "fence as dmabuf");
    let (other, _other_backing) = dmabuf(BYTES).unwrap();
    assert_eq!(validate_fence(&other), Err("not_a_fence"), "dmabuf as fence");
    assert_eq!(validate_fence(&sealed(BYTES)), Err("not_a_fence"));
    assert_eq!(validate_fence(&eventfd()), Err("not_a_fence"), "other anon inode");
    let (read_end, write_end) = pipe();
    assert_eq!(validate_fence(&read_end), Err("not_a_fence"));
    drop((read_end, write_end));
    // Plane count and descriptor count must agree.
    let mut two = add(Storage::DmaBuf, total);
    two.plane_count = 2;
    two.planes[1] = Plane { offset: 0, stride: STRIDE };
    let (one, _one_backing) = dmabuf(BYTES).unwrap();
    assert_eq!(validate_buffer(vec![one], &two).map(|_| ()), Err("handle_count"));
    drop((source, other, backing));
    drop((_small_backing, _source_backing, _other_backing, _one_backing));
    assert_eq!(open_fd_count(), before, "descriptors leaked");
}

fn encoded(seq: u64, msg: &Msg) -> Vec<u8> {
    encode(seq, msg).unwrap().as_bytes().to_vec()
}

fn outcome(received: Received) -> Result<(Msg, usize), &'static str> {
    match received {
        Received::Message { envelope, fds, .. } => Ok((envelope.msg, fds.len())),
        Received::Fatal(reason) | Received::Ignored(reason) => Err(reason),
        Received::Closed => Err("closed"),
        Received::WouldBlock => Err("would_block"),
    }
}

#[test]
fn socket_cases() {
    let _serial = DESCRIPTORS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let before = open_fd_count();
    let (shell, host) = socketpair().unwrap();
    let (s, h) = (shell.as_raw_fd(), host.as_raw_fd());
    let total = STRIDE as u64 * H as u64;
    let add_bytes = encoded(1, &Msg::BufferAdd(add(Storage::Shm, total)));
    let recv = || outcome(receive(s, me(), Direction::HostToShell, true));
    let memfds: Vec<OwnedFd> = (0..8).map(|_| sealed(BYTES)).collect();
    let raws: Vec<RawFd> = memfds.iter().map(|f| f.as_raw_fd()).collect();

    send(h, &add_bytes, &raws[..1], false).unwrap();
    assert!(matches!(recv(), Ok((Msg::BufferAdd(_), 1))));
    send(h, &add_bytes, &[], false).unwrap();
    assert_eq!(recv().map(|_| ()), Err("handle_count"));
    send(h, &add_bytes, &raws[..2], false).unwrap();
    assert_eq!(recv().map(|_| ()), Err("handle_count"));
    send(h, &add_bytes, &raws[..5], false).unwrap();
    assert_eq!(recv().map(|_| ()), Err("handle_count"));
    // More than MAX_FDS: the control buffer truncates (the kernel closes the rest).
    let mut many = raws.clone();
    many.truncate(8);
    send_many(h, &add_bytes, &many);
    assert_eq!(recv().map(|_| ()), Err("too_many_descriptors"));
    // A fence flag without a fence, a fence without the flag.
    send(h, &encoded(1, &Msg::Frame(frame(true))), &[], false).unwrap();
    assert_eq!(recv().map(|_| ()), Err("handle_count"));
    send(h, &encoded(1, &Msg::Frame(frame(false))), &raws[..1], false).unwrap();
    assert_eq!(recv().map(|_| ()), Err("handle_count"));
    send(h, &encoded(1, &Msg::Frame(frame(true))), &raws[..1], false).unwrap();
    assert!(matches!(recv(), Ok((Msg::Frame(_), 1))), "count matches; the type is checked by validate_fence");
    // Garbage, oversize, wrong direction, empty.
    send(h, &[0xffu8; 64], &raws[..1], false).unwrap();
    assert_eq!(recv().map(|_| ()), Err("bad_magic"));
    // Our own sender refuses an oversize message; a hostile one sends it anyway.
    let oversize = vec![0u8; MAX_MESSAGE + 200];
    assert_eq!(send(h, &oversize, &[], false).map_err(|e| e.kind()), Err(std::io::ErrorKind::InvalidInput));
    let sent = unsafe { libc::send(h, oversize.as_ptr() as *const libc::c_void, oversize.len(), 0) };
    assert_eq!(sent, oversize.len() as isize);
    assert_eq!(recv().map(|_| ()), Err("message_too_large"));
    let release = Msg::Release(Release { target: 1, frame_id: 1, buffer_id: 1, flags: 0 });
    send(h, &encoded(1, &release), &[], false).unwrap();
    assert_eq!(recv().map(|_| ()), Err("wrong_direction"));
    send(h, &[], &[], false).unwrap();
    assert!(recv().is_err());
    // The wrong process: a forked child with the same socket is ignored, never fatal.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        let _ = send(h, &add_bytes, &raws[..1], false);
        unsafe { libc::_exit(0) };
    }
    let mut status = 0;
    unsafe { libc::waitpid(pid, &mut status, 0) };
    assert_eq!(recv().map(|_| ()), Err("wrong_sender"));
    // Expected pid mismatch the other way round.
    send(h, &add_bytes, &raws[..1], false).unwrap();
    assert_eq!(outcome(receive(s, me() + 1, Direction::HostToShell, true)).map(|_| ()), Err("wrong_sender"));
    assert_eq!(recv().map(|_| ()), Err("would_block"));
    drop(host);
    assert_eq!(recv().map(|_| ()), Err("closed"));
    drop((shell, memfds));
    assert_eq!(open_fd_count(), before, "descriptors leaked");
}

/// SCM_RIGHTS with more descriptors than [`send`] allows.
fn send_many(socket: RawFd, bytes: &[u8], fds: &[RawFd]) {
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut libc::c_void, iov_len: bytes.len() };
    let mut control = [0u64; 32];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    let data_len = (fds.len() * 4) as u32;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(data_len) } as usize;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(data_len) as usize;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(cmsg) as *mut RawFd, fds.len());
        assert_eq!(libc::sendmsg(socket, &msg, 0), bytes.len() as isize);
    }
}

/// Random descriptors under random (mostly valid) BUFFER_ADD / FRAME messages: nothing
/// malformed is accepted and no received descriptor outlives its iteration.
#[test]
fn random_fd_campaign() {
    let _serial = DESCRIPTORS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let iterations: u64 = std::env::var("FD_FUZZ_ITERATIONS").ok().and_then(|v| v.parse().ok()).unwrap_or(3000);
    let mut rng = Rng::new(0xfd5eed ^ iterations);
    let total = STRIDE as u64 * H as u64;
    let (shell, host) = socketpair().unwrap();
    let (s, h) = (shell.as_raw_fd(), host.as_raw_fd());
    // The pool: (label, descriptor). Kept open for the whole campaign.
    let mut pool: Vec<(&str, OwnedFd)> = vec![
        ("memfd_ok", sealed(BYTES)),
        ("memfd_unsealed", memfd("u", BYTES, 0).unwrap()),
        ("memfd_small", sealed(4096)),
        ("eventfd", eventfd()),
        ("null", raw_open("/dev/null", libc::O_RDWR)),
    ];
    let (read_end, write_end) = pipe();
    pool.push(("pipe", read_end));
    let mut backings = vec![write_end];
    if let Some((good, backing)) = dmabuf(BYTES) {
        let fence = export_sync_file(&good, true).unwrap();
        pool.push(("dmabuf_ok", good));
        pool.push(("sync_file", fence));
        backings.push(backing);
        let (small, small_backing) = dmabuf(4096).unwrap();
        pool.push(("dmabuf_small", small));
        backings.push(small_backing);
    }
    let baseline = open_fd_count();
    let mut accepted = std::collections::BTreeMap::<String, u64>::new();
    let mut reasons = std::collections::BTreeMap::<&'static str, u64>::new();
    let mut skipped = 0u64;
    for _ in 0..iterations {
        let msg = if rng.below(2) == 0 {
            let mut message = add(rng.pick(&[Storage::Shm, Storage::DmaBuf]), total);
            message.height = rng.pick(&[H, H * 2, H * 64]);
            message.total_bytes = STRIDE as u64 * message.height as u64;
            Msg::BufferAdd(message)
        } else {
            Msg::Frame(frame(rng.bool()))
        };
        let Ok(encoded) = encode(1, &msg) else {
            skipped += 1;
            continue;
        };
        let mut payload = encoded.as_bytes().to_vec();
        if rng.below(3) == 0 {
            let donor = payload.clone();
            mutate(&mut rng, &mut payload, &donor);
        }
        let count = rng.pick(&[0usize, 1, 1, 1, 1, 2, 5]);
        let chosen: Vec<usize> = (0..count).map(|_| rng.below(pool.len() as u64) as usize).collect();
        let fds: Vec<RawFd> = chosen.iter().map(|&i| pool[i].1.as_raw_fd()).collect();
        let labels: Vec<&str> = chosen.iter().map(|&i| pool[i].0).collect();
        send(h, &payload, &fds, false).unwrap();
        match receive(s, me(), Direction::HostToShell, true) {
            Received::Message { envelope, fds, .. } => match &envelope.msg {
                Msg::BufferAdd(add) => match validate_buffer(fds, add) {
                    Ok((buffer, facts)) => {
                        let label = labels[0];
                        let expected = match add.storage {
                            Storage::Shm => "memfd_ok",
                            Storage::DmaBuf => "dmabuf_ok",
                            Storage::IoSurface => "none",
                        };
                        let ok = labels.iter().all(|l| *l == expected) && add.total_bytes <= BYTES as u64;
                        assert!(ok, "accepted {labels:?} for {add:?}");
                        assert!(facts.bytes >= add.total_bytes);
                        drop(buffer);
                        *accepted.entry(format!("buffer_add/{label}")).or_default() += 1;
                    }
                    Err(reason) => *reasons.entry(reason).or_default() += 1,
                },
                Msg::Frame(frame) if frame.flags & FRAME_ACQUIRE_FENCE != 0 => match validate_fence(&fds[0]) {
                    Ok(_) => {
                        assert_eq!(labels[0], "sync_file", "accepted {} as a fence", labels[0]);
                        *accepted.entry("frame/fence".into()).or_default() += 1;
                    }
                    Err(reason) => *reasons.entry(reason).or_default() += 1,
                },
                other => {
                    assert!(fds.is_empty(), "{other:?} came with descriptors");
                    *accepted.entry(format!("{:?}", other.kind())).or_default() += 1;
                }
            },
            Received::Fatal(reason) | Received::Ignored(reason) => *reasons.entry(reason).or_default() += 1,
            Received::Closed | Received::WouldBlock => panic!("message lost"),
        }
        assert_eq!(open_fd_count(), baseline, "descriptor leaked ({labels:?})");
    }
    drop((pool, backings, shell, host));
    println!(
        "{{\"fuzz\":\"fd_handles\",\"iterations\":{iterations},\"skipped_invalid_template\":{skipped},\"accepted\":{accepted:?},\"rejected\":{},\"reasons\":{reasons:?}}}",
        reasons.values().sum::<u64>()
    );
}
