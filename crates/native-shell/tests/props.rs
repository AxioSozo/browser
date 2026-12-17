//! Property tests of I3 over random event orders (review finding 8):
//! - the navigation record behind commit collapse: a navigation the host committed is
//!   never pending, and no navigation stays pending across another document's commit;
//! - the cover: uncovered implies the committed document of this binding painted and a
//!   frame of it, from this binding, was shown.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use native_engine::schema::Presentation;
use native_shell::nav::{Apply, NavCause, NavRecord};
use native_shell::{CommitIds, CommitQueue, Cover};
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum NavOp {
    /// The shell starts a navigation (user or agent).
    Begin(bool),
    /// The host commits: 0 the page's own, 1 the newest navigation it was given, 2 an older
    /// one it was given and has not committed.
    HostCommit(u8, usize),
    /// A display refresh.
    Refresh,
}

struct C {
    gen: u64,
    nav: u64,
}
impl CommitIds for C {
    fn gen(&self) -> u64 {
        self.gen
    }
    fn nav(&self) -> u64 {
        self.nav
    }
}

fn nav_op() -> impl Strategy<Value = NavOp> {
    prop_oneof![
        any::<bool>().prop_map(NavOp::Begin),
        (0u8..3, any::<usize>()).prop_map(|(k, i)| NavOp::HostCommit(k, i)),
        Just(NavOp::Refresh),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]

    #[test]
    fn a_committed_navigation_is_never_pending(ops in proptest::collection::vec(nav_op(), 1..60)) {
        let mut record = NavRecord::default();
        let mut queue: CommitQueue<C> = CommitQueue::default();
        let mut host_gen = 0u64;
        // Navigations given to the host and not committed by it yet.
        let mut in_flight: Vec<u64> = Vec::new();
        // Navigations whose commit the shell has processed (applied or collapsed).
        let mut processed: BTreeSet<u64> = BTreeSet::new();
        let (mut step, mut last_begin, mut last_apply) = (0u64, 0u64, 0u64);
        for op in ops {
            step += 1;
            match op {
                NavOp::Begin(user) => {
                    let nav = record.begin("https://a.test/", if user { NavCause::User } else { NavCause::Agent });
                    in_flight.push(nav);
                    last_begin = step;
                }
                NavOp::HostCommit(kind, pick) => {
                    let nav = match (kind, in_flight.len()) {
                        (_, 0) | (0, _) => 0,
                        (1, n) => in_flight.remove(n - 1),
                        (_, n) => in_flight.remove(pick % n),
                    };
                    host_gen += 1;
                    if let Some(commit) = queue.offer(1, C { gen: host_gen, nav }) {
                        prop_assert_eq!(record.apply_commit(commit.gen, commit.nav, "https://a.test/", true), Apply::Applied);
                        processed.insert(commit.nav);
                        last_apply = step;
                    }
                }
                NavOp::Refresh => {
                    for (_, commit, collapsed) in queue.refresh() {
                        prop_assert_eq!(record.apply_collapsed(&collapsed, commit.gen), Apply::Applied);
                        prop_assert_eq!(record.apply_commit(commit.gen, commit.nav, "https://a.test/", true), Apply::Applied);
                        processed.extend(collapsed.iter().map(|(_, nav)| *nav));
                        processed.insert(commit.nav);
                        last_apply = step;
                    }
                }
            }
            if let Some(pending) = record.pending() {
                prop_assert!(!processed.contains(&pending.nav), "nav {} is pending after its commit", pending.nav);
                prop_assert!(last_begin > last_apply, "pending across another document's commit");
            }
        }
        // After a last refresh, the record is at the host's latest document.
        for (_, commit, collapsed) in queue.refresh() {
            prop_assert_eq!(record.apply_collapsed(&collapsed, commit.gen), Apply::Applied);
            prop_assert_eq!(record.apply_commit(commit.gen, commit.nav, "https://a.test/", true), Apply::Applied);
        }
        prop_assert_eq!(record.host_generation(), host_gen);
    }
}

#[derive(Clone, Debug)]
enum CoverOp {
    Bind,
    Unbind,
    Commit,
    /// first_paint of the committed generation plus this offset (-1, 0, +1).
    Paint(i8),
    /// A frame of the current binding (true) or the previous one, of the committed
    /// generation plus this offset.
    Frame(bool, i8),
    Recover,
    Tick,
}

fn cover_op() -> impl Strategy<Value = CoverOp> {
    prop_oneof![
        1 => Just(CoverOp::Bind),
        1 => Just(CoverOp::Unbind),
        3 => Just(CoverOp::Commit),
        3 => (-1i8..=1).prop_map(CoverOp::Paint),
        3 => (any::<bool>(), -1i8..=1).prop_map(|(b, o)| CoverOp::Frame(b, o)),
        1 => Just(CoverOp::Recover),
        3 => Just(CoverOp::Tick),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 3000, ..ProptestConfig::default() })]

    #[test]
    fn uncovered_means_this_bindings_document_painted_and_was_shown(
        ops in proptest::collection::vec(cover_op(), 1..80)
    ) {
        let now = Instant::now();
        let mut cover = Cover::new(Presentation::Frames, Duration::from_millis(16));
        let (mut target, mut previous) = (0u64, 0u64);
        let mut next_target = 1u64;
        // The committed host generation (the navigation record's), per binding.
        let mut gen = 0u64;
        let mut painted: BTreeSet<u64> = BTreeSet::new();
        let mut framed: BTreeSet<(u64, u64)> = BTreeSet::new();
        // A commit applied since the last bind or recovery.
        let mut committed_since_reset = false;
        let offset = |gen: u64, o: i8| gen.saturating_add_signed(o as i64);
        for op in ops {
            match op {
                CoverOp::Bind => {
                    previous = target;
                    target = next_target;
                    next_target += 1;
                    cover.bind(Presentation::Frames, target);
                    gen = 0;
                    painted.clear();
                    committed_since_reset = false;
                }
                CoverOp::Unbind => {
                    previous = target;
                    target = 0;
                    cover.unbind();
                    gen = 0;
                    painted.clear();
                    committed_since_reset = false;
                }
                CoverOp::Commit if target != 0 => {
                    gen += 1;
                    cover.commit(gen, now);
                    committed_since_reset = true;
                }
                CoverOp::Commit => {}
                CoverOp::Paint(o) if target != 0 => {
                    let g = offset(gen, o);
                    painted.insert(g);
                    cover.first_paint(g, gen, now);
                }
                CoverOp::Paint(_) => {}
                CoverOp::Frame(current, o) => {
                    let t = if current { target } else { previous };
                    let g = offset(gen, o);
                    framed.insert((t, g));
                    cover.content_frame(t, g);
                }
                CoverOp::Recover => {
                    cover.recover();
                    committed_since_reset = false;
                }
                CoverOp::Tick => {
                    cover.update(now, false);
                }
            }
            if !cover.covered() {
                prop_assert!(target != 0 && gen > 0 && committed_since_reset);
                prop_assert!(painted.contains(&gen), "uncovered without the paint of {}", gen);
                prop_assert!(framed.contains(&(target, gen)), "uncovered without a frame of {} from target {}", gen, target);
            }
        }
    }
}
