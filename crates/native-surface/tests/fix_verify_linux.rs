//! Verification review of the surface-v2 fix round, Linux transport (F3): two variations
//! on "a host-supplied buffer cannot kill the shell" that the fix round's tests do not
//! cover. Both hold at e91676885.
#![cfg(target_os = "linux")]

use std::os::fd::AsRawFd;

use native_surface::fd::*;
use native_surface::wire::*;

const SIDE: u32 = 64;
const PLANE: usize = (SIDE * SIDE * 4) as usize; // 16 KiB, four pages

fn add(storage: Storage, plane_count: u8, total_bytes: u64) -> BufferAdd {
    let mut planes = [Plane::default(); MAX_PLANES];
    for plane in planes.iter_mut().take(plane_count as usize) {
        *plane = Plane { offset: 0, stride: SIDE * 4 };
    }
    BufferAdd {
        target: 1,
        total_bytes,
        modifier: MODIFIER_LINEAR,
        buffer_id: 1,
        width: SIDE,
        height: SIDE,
        fourcc: FOURCC_ARGB8888,
        role: Role::Content,
        storage,
        plane_count,
        color: ColorSpace::Srgb,
        alpha: AlphaMode::Premultiplied,
        planes,
    }
}

/// A multi-plane udmabuf registration declares `total_bytes` across its planes; only the
/// one-plane case compares it with the object. The CPU mapping must never be longer than
/// the object it maps: a read past a udmabuf's last page is SIGBUS.
#[test]
fn a_multi_plane_udmabuf_is_never_mapped_past_its_first_object() {
    let seals = libc::F_SEAL_SHRINK;
    let first = memfd("plane0", PLANE, seals).unwrap();
    let second = memfd("plane1", PLANE, seals).unwrap();
    let (Ok(a), Ok(b)) = (udmabuf(&first, PLANE), udmabuf(&second, PLANE)) else {
        println!("udmabuf unavailable; not run");
        return;
    };
    let message = add(Storage::DmaBuf, 2, 2 * PLANE as u64);
    let (buffer, facts) = validate_buffer(vec![a, b], &message).expect("two udmabuf planes validate");
    assert_eq!((facts.bytes, facts.descriptors), (2 * PLANE as u64, 2), "both objects are charged");
    let mapped = buffer.mapping.as_ref().map_or(0, |mapping| mapping.len());
    println!("{{\"two_plane_udmabuf_mapping_bytes\":{mapped},\"first_object_bytes\":{PLANE}}}");
    assert!(mapped <= PLANE, "{mapped} bytes mapped over a {PLANE}-byte object");
    // Whatever was mapped can be read to its end without a signal.
    if let Some(mapping) = &buffer.mapping {
        let mut sum = 0u64;
        for offset in (0..mapping.len()).step_by(4096) {
            sum = sum.wrapping_add(mapping.read_u64(offset).unwrap_or(0));
        }
        std::hint::black_box(sum);
    }
}

/// SHRINK|GROW seals do not stop the host punching holes (the review's point about
/// hugetlbfs). On tmpfs that must stay harmless: the shell reads zeroes, never a signal.
#[test]
fn a_hole_punched_under_the_shells_shm_mapping_reads_zero() {
    let fd = memfd("holes", PLANE, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW).unwrap();
    let host = WriteMapping::new(fd.as_raw_fd(), PLANE).unwrap();
    for offset in (0..PLANE).step_by(4096) {
        assert!(host.write_u64(offset, 0x5a5a_5a5a_5a5a_5a5a));
    }
    let host_fd = fd.try_clone().unwrap();
    let (buffer, _) = validate_buffer(vec![fd], &add(Storage::Shm, 1, PLANE as u64)).expect("sealed memfd");
    let mapping = buffer.mapping.as_ref().unwrap();
    assert_eq!(mapping.read_u64(4096), Some(0x5a5a_5a5a_5a5a_5a5a));
    let punched = unsafe {
        libc::fallocate(host_fd.as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, 0, PLANE as i64)
    };
    assert_eq!(punched, 0, "the seals blocked the hole punch: {}", std::io::Error::last_os_error());
    for offset in (0..PLANE).step_by(4096) {
        assert_eq!(mapping.read_u64(offset), Some(0), "page at {offset} after the punch");
    }
}
