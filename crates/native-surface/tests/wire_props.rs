//! Codec properties: every valid message round-trips canonically; every mutated or
//! random byte string is either rejected or is exactly the canonical encoding of a valid
//! message (no smuggled bytes, no ambiguity); decoding never panics.

mod support;

use std::collections::BTreeMap;

use native_surface::wire::*;
use proptest::prelude::*;
use support::{mutate, valid_message, Rng};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]

    #[test]
    fn valid_messages_round_trip(seed in any::<u64>(), seq in 1u64..) {
        let mut rng = Rng::new(seed);
        let msg = valid_message(&mut rng);
        let encoded = encode(seq, &msg).map_err(|e| TestCaseError::fail(format!("{e} {msg:?}")))?;
        prop_assert_eq!(encoded.len() % 8, 0);
        prop_assert!(encoded.len() <= MAX_MESSAGE);
        let envelope = decode(encoded.as_bytes()).map_err(|e| TestCaseError::fail(format!("{e} {msg:?}")))?;
        prop_assert_eq!(envelope.seq, seq);
        prop_assert_eq!(&envelope.msg, &msg);
        let again = encode(seq, &envelope.msg).unwrap();
        prop_assert_eq!(again.as_bytes(), encoded.as_bytes());
    }

    #[test]
    fn mutations_are_rejected_or_canonical(seed in any::<u64>()) {
        let mut rng = Rng::new(seed);
        let msg = valid_message(&mut rng);
        let other = valid_message(&mut rng);
        let encoded = encode(1 + rng.below(1000), &msg).unwrap();
        let donor = encode(1, &other).unwrap();
        let mut bytes = encoded.as_bytes().to_vec();
        mutate(&mut rng, &mut bytes, donor.as_bytes());
        if let Ok(envelope) = decode(&bytes) {
            prop_assert!(validate(&envelope.msg).is_ok());
            let canonical = encode(envelope.seq, &envelope.msg).unwrap();
            prop_assert_eq!(canonical.as_bytes(), &bytes[..]);
        }
    }

    #[test]
    fn random_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..5000)) {
        let _ = decode(&bytes);
    }

    #[test]
    fn random_bodies_after_valid_header_never_panic(kind in 0usize..22, body in proptest::collection::vec(any::<u8>(), 0..400)) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC.to_le_bytes());
        bytes.extend_from_slice(&(Kind::ALL[kind] as u16).to_le_bytes());
        bytes.extend_from_slice(&(body.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&1u64.to_le_bytes());
        bytes.extend_from_slice(&body);
        if let Ok(envelope) = decode(&bytes) {
            let canonical = encode(envelope.seq, &envelope.msg).unwrap();
            prop_assert_eq!(canonical.as_bytes(), &bytes[..]);
        }
    }
}

#[test]
fn direction_is_enforced() {
    let mut rng = Rng::new(7);
    for _ in 0..2000 {
        let msg = valid_message(&mut rng);
        let encoded = encode(1, &msg).unwrap();
        let own = msg.kind().direction();
        let other = if own == Direction::HostToShell { Direction::ShellToHost } else { Direction::HostToShell };
        assert!(decode_from(encoded.as_bytes(), own).is_ok());
        assert_eq!(decode_from(encoded.as_bytes(), other).unwrap_err().0, "wrong_direction");
    }
}

#[test]
fn handle_counts_follow_the_message() {
    let mut rng = Rng::new(11);
    for _ in 0..5000 {
        let msg = valid_message(&mut rng);
        let mach = expected_handles(&msg, Platform::Mach);
        let fd = expected_handles(&msg, Platform::Fd);
        match &msg {
            Msg::Connect(_) | Msg::Connected(_) => assert_eq!((mach, fd), (Ok(1), Ok(0))),
            Msg::BufferAdd(add) => match add.storage {
                Storage::IoSurface => {
                    assert_eq!(mach, Ok(1));
                    assert!(fd.is_err());
                }
                Storage::DmaBuf => {
                    assert!(mach.is_err());
                    assert_eq!(fd, Ok(add.plane_count as usize));
                }
                Storage::Shm => {
                    assert!(mach.is_err());
                    assert_eq!(fd, Ok(1));
                }
            },
            Msg::Frame(frame) => {
                let fence = frame.flags & FRAME_ACQUIRE_FENCE != 0;
                assert_eq!(fd, Ok(fence as usize));
                assert_eq!(mach.is_err(), fence);
            }
            Msg::Release(release) => {
                let fence = release.flags & RELEASE_FENCE != 0;
                assert_eq!(fd, Ok(fence as usize));
                assert_eq!(mach.is_err(), fence);
            }
            _ => assert_eq!((mach, fd), (Ok(0), Ok(0))),
        }
    }
}

/// Long deterministic mutation campaign; `FUZZ_ITERATIONS` (default 2,000,000).
/// Prints accepted/rejected counts and the rejection reasons.
#[test]
#[ignore]
fn fuzz_long() {
    let iterations: u64 = std::env::var("FUZZ_ITERATIONS").ok().and_then(|v| v.parse().ok()).unwrap_or(2_000_000);
    let mut rng = Rng::new(0x005e_ed0f_a552);
    let mut reasons: BTreeMap<&'static str, u64> = BTreeMap::new();
    let (mut accepted, mut changed_and_accepted) = (0u64, 0u64);
    let started = std::time::Instant::now();
    for _ in 0..iterations {
        let msg = valid_message(&mut rng);
        let other = valid_message(&mut rng);
        let encoded = encode(1 + rng.below(1 << 20), &msg).unwrap();
        let donor = encode(1, &other).unwrap();
        let mut bytes = encoded.as_bytes().to_vec();
        mutate(&mut rng, &mut bytes, donor.as_bytes());
        match decode(&bytes) {
            Ok(envelope) => {
                accepted += 1;
                if bytes != encoded.as_bytes() {
                    changed_and_accepted += 1;
                }
                let canonical = encode(envelope.seq, &envelope.msg).expect("accepted messages are valid");
                assert_eq!(canonical.as_bytes(), &bytes[..], "accepted a non-canonical encoding");
            }
            Err(error) => *reasons.entry(error.0).or_default() += 1,
        }
    }
    let rejected: u64 = reasons.values().sum();
    println!(
        "{{\"fuzz\":\"wire\",\"iterations\":{iterations},\"accepted\":{accepted},\"accepted_mutated_but_canonical\":{changed_and_accepted},\"rejected\":{rejected},\"distinct_reasons\":{},\"seconds\":{:.1},\"reasons\":{:?}}}",
        reasons.len(),
        started.elapsed().as_secs_f64(),
        reasons
    );
}
