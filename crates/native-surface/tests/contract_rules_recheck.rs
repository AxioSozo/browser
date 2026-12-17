//! Regression tests from the re-check of the contract-rules fixes
//! (`docs/native/reviews/contract-v2-rules-security.md`, section "Re-check", on branch
//! `native/review/contract-v2-rules` at `4cc5af9fa`; probes
//! `contract-v2-rules-security-probes/recheck_probes.rs`). Each probe asserted a problem
//! at `072f9b8b0`; here each is inverted and asserts the fix, and the request rule is
//! checked as a property.

use native_surface::latest::{Answer, Commits, ControlReads, Requests, CONTROL_READS_PER_TARGET_PER_REFRESH};
use native_surface::restart::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

const S: u64 = 1_000_000_000;

/// N1 (inverted). A page logs to the console, or asks for a permission, 20,000 times a
/// second through an honest host with one open tab. The shell reads at most its budget per
/// refresh and leaves the rest in the pipe (the host's writer waits); the requests beyond
/// the one pending are refused without UI. Nothing ends the host: the reader has no
/// failure at all.
#[test]
fn a_page_that_logs_or_asks_in_a_loop_never_ends_its_host() {
    let mut reads = ControlReads::default();
    let mut requests: Requests<&'static str, u64> = Requests::default();
    requests.bind(1, 1);
    let (mut written, mut read, mut shown, mut refused) = (0u64, 0u64, 0u64, 0u64);
    for _refresh in 0..(10 * 120) {
        written += 20_000 / 120;
        let mut this_refresh = 0;
        while read < written && reads.may_read(1) {
            read += 1;
            this_refresh += 1;
            // Every other message is a geolocation request, the rest console lines (a ring).
            if read % 2 == 0 {
                for answer in requests.offer(1, "geolocation", 1, read) {
                    match answer {
                        Answer::Show { .. } => shown += 1,
                        Answer::Refuse { .. } => refused += 1,
                        Answer::Close { .. } => unreachable!(),
                    }
                }
            }
        }
        assert!(this_refresh <= CONTROL_READS_PER_TARGET_PER_REFRESH as u64);
        assert!(requests.kept() <= 1);
        reads.refresh();
    }
    println!(
        "{{\"probe\":\"control_backpressure\",\"seconds\":10,\"written\":{written},\"read\":{read},\"waiting\":{},\"shown\":{shown},\"refused\":{refused}}}",
        written - read
    );
    assert_eq!(read, 10 * 120 * CONTROL_READS_PER_TARGET_PER_REFRESH as u64, "the shell read its budget every refresh");
    assert!(written > read, "the rest waits in the pipe");
    assert_eq!(shown, 1, "one prompt; the loop's other requests are refused without UI");
}

/// N2 (inverted). The tab commits the trusted site, then the attacker's document, which
/// asks for the camera at once, all within one refresh. The second commit waits for the
/// next refresh (collapse); the request names its document and waits with it, so it is
/// shown under the attacker's record. The trusted document's own prompt closes when the
/// attacker's document commits.
#[test]
fn a_request_waits_for_its_documents_commit() {
    #[derive(Debug, PartialEq)]
    enum Read {
        Commit(u64, &'static str),
        Request(&'static str, u64),
    }
    let mut commits: Commits<(u64, &'static str)> = Commits::default();
    let mut requests: Requests<&'static str, &'static str> = Requests::default();
    let mut records = BTreeMap::from([(1u64, "attacker-start")]);
    let mut record = 1u64;
    requests.bind(1, 1);
    let mut prompts = Vec::new();
    let mut closed = Vec::new();
    let mut apply = |answers: Vec<Answer<&'static str, &'static str>>,
                     records: &BTreeMap<u64, &'static str>,
                     prompts: &mut Vec<(&'static str, &'static str)>| {
        for answer in answers {
            match answer {
                // The prompt's origin is the record of the request's own generation.
                Answer::Show { kind, generation, .. } => prompts.push((kind, records[&generation])),
                Answer::Close { kind, .. } => closed.push(kind),
                Answer::Refuse { .. } => {}
            }
        }
    };
    for read in [
        Read::Commit(2, "trusted.example"),
        Read::Request("notifications", 2),
        Read::Commit(3, "attacker.example"),
        Read::Request("camera", 3),
    ] {
        match read {
            Read::Commit(generation, origin) => {
                records.insert(generation, origin);
                if let Some((generation, _)) = commits.offer(1, (generation, origin)) {
                    record = generation;
                    apply(requests.commit(1, generation), &records, &mut prompts);
                }
            }
            Read::Request(kind, generation) => apply(requests.offer(1, kind, generation, kind), &records, &mut prompts),
        }
    }
    assert_eq!(records[&record], "trusted.example", "the second commit waits for the refresh");
    assert_eq!(prompts, vec![("notifications", "trusted.example")], "the camera request waits for its commit");
    for (_, (generation, _)) in commits.refresh() {
        record = generation;
        apply(requests.commit(1, generation), &records, &mut prompts);
    }
    assert_eq!(records[&record], "attacker.example");
    assert_eq!(prompts, vec![("notifications", "trusted.example"), ("camera", "attacker.example")]);
    assert_eq!(closed, vec!["notifications"], "the commit closed the replaced document's prompt");
}

/// Finding 3, the agent half (inverted). An agent that reloads a tab whose page ends its
/// host two seconds after loading gets the first host and three more (one strike each),
/// then the slot waits for the user. Only the user's reload clears the strikes.
#[test]
fn an_agent_that_retries_gets_at_most_three_more_hosts() {
    let mut slot = HostSlot::new(RestartLimits::default());
    let (mut now, mut hosts) = (0u64, 0u32);
    while hosts < 10_000 && slot.may_start(Start::Agent) {
        slot.started(now, Start::Agent);
        hosts += 1;
        now += 2 * S;
        slot.failed(now, FailureKind::PageCausable, true);
    }
    println!("{{\"probe\":\"agent_retry\",\"hosts\":{hosts},\"strikes\":{}}}", slot.strikes());
    assert_eq!(hosts, 1 + RestartLimits::default().max_strikes);
    assert!(!slot.may_start(Start::Automatic));
    assert!(slot.may_start(Start::User));
    slot.started(now, Start::User);
    assert_eq!(slot.strikes(), 0, "the user's reload clears the strikes");
}

// ---------------------------------------------------------------------------------------
// The request rule as a property

#[derive(Clone, Debug)]
enum Op {
    /// The host commits a new document of `target` (generation + 1 or + 2).
    Commit {
        target: u8,
        skip: bool,
    },
    /// A request of `kind` from the host's newest document, or one or two before it (a
    /// stale or compromised host); the shell may not have applied its commit yet.
    Request {
        target: u8,
        kind: u8,
        delta: u8,
    },
    /// The user answers the prompt of `kind`, if one is shown.
    Answer {
        target: u8,
        kind: u8,
    },
    Refresh,
    Close {
        target: u8,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0u8..3, any::<bool>()).prop_map(|(target, skip)| Op::Commit { target, skip }),
        8 => (0u8..3, 0u8..3, 0u8..5).prop_map(|(target, kind, delta)| Op::Request { target, kind, delta }),
        2 => (0u8..3, 0u8..3).prop_map(|(target, kind)| Op::Answer { target, kind }),
        3 => Just(Op::Refresh),
        1 => (0u8..3).prop_map(|target| Op::Close { target }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    /// Over random commits (collapsed per refresh), requests of old, current and future
    /// documents, answers and closes: a request is shown only under the record the shell
    /// shows for its own generation; at most one prompt per kind and target; a commit
    /// leaves no prompt of an older document open; every request gets exactly one answer
    /// (shown then answered or closed, or refused); nothing is kept after the tabs close.
    #[test]
    fn a_request_is_shown_only_under_its_own_document(ops in prop::collection::vec(op(), 1..300)) {
        let mut commits: Commits<u64> = Commits::default();
        let mut requests: Requests<u8, u64> = Requests::default();
        // The host's newest document and the record the shell shows, per open target.
        let mut host: BTreeMap<u64, u64> = BTreeMap::new();
        let mut record: BTreeMap<u64, u64> = BTreeMap::new();
        for target in 1..=3u64 {
            host.insert(target, 1);
            record.insert(target, 1);
            requests.bind(target, 1);
        }
        let mut shown: BTreeMap<(u64, u8), (u64, u64)> = BTreeMap::new();
        let mut outstanding: BTreeSet<u64> = BTreeSet::new();
        let mut next_id = 0u64;
        let mut answers: Vec<Answer<u8, u64>> = Vec::new();
        for op in ops {
            match op {
                Op::Commit { target, skip } => {
                    let target = target as u64 + 1;
                    let Some(newest) = host.get_mut(&target) else { continue };
                    *newest += 1 + skip as u64;
                    if let Some(generation) = commits.offer(target, *newest) {
                        record.insert(target, generation);
                        answers.extend(requests.commit(target, generation));
                    }
                }
                Op::Request { target, kind, delta } => {
                    let target = target as u64 + 1;
                    let newest = host.get(&target).copied().unwrap_or(1);
                    let generation = (newest + delta.min(2) as u64).saturating_sub(2).max(1);
                    next_id += 1;
                    outstanding.insert(next_id);
                    answers.extend(requests.offer(target, kind, generation, next_id));
                }
                Op::Answer { target, kind } => {
                    let key = (target as u64 + 1, kind);
                    if let Some((_, id)) = shown.remove(&key) {
                        requests.answered(key.0, kind);
                        prop_assert!(outstanding.remove(&id));
                    }
                }
                Op::Refresh => {
                    for (target, generation) in commits.refresh() {
                        record.insert(target, generation);
                        answers.extend(requests.commit(target, generation));
                    }
                }
                Op::Close { target } => {
                    let target = target as u64 + 1;
                    if host.remove(&target).is_some() {
                        record.remove(&target);
                        commits.close(target);
                        answers.extend(requests.close(target));
                    }
                }
            }
            for answer in answers.drain(..) {
                match answer {
                    Answer::Show { target, kind, generation, value } => {
                        prop_assert_eq!(Some(&generation), record.get(&target), "a prompt under another document's record");
                        prop_assert!(shown.insert((target, kind), (generation, value)).is_none(), "two prompts of one kind");
                    }
                    Answer::Refuse { value, .. } => prop_assert!(outstanding.remove(&value), "answered twice"),
                    Answer::Close { target, kind } => {
                        let (_, id) = shown.remove(&(target, kind)).expect("closed a prompt that is not shown");
                        prop_assert!(outstanding.remove(&id));
                    }
                }
            }
            for ((target, _), (generation, _)) in &shown {
                prop_assert_eq!(Some(generation), record.get(target), "a prompt outlived its document");
            }
        }
        for target in 1..=3u64 {
            for answer in requests.close(target) {
                match answer {
                    Answer::Refuse { value, .. } => prop_assert!(outstanding.remove(&value)),
                    Answer::Close { target, kind } => {
                        let (_, id) = shown.remove(&(target, kind)).expect("closed a prompt that is not shown");
                        prop_assert!(outstanding.remove(&id));
                    }
                    Answer::Show { .. } => prop_assert!(false, "shown on close"),
                }
            }
        }
        prop_assert_eq!(requests.kept(), 0);
        prop_assert!(outstanding.is_empty(), "requests without an answer: {:?}", outstanding);
    }
}
