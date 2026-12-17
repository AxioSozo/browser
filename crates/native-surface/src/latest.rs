//! Page-driven latest-state messages (contract §7.4, "Page-driven messages").
//!
//! A page changes its cursor, caret, title, address (same-document commits) and loading
//! state as fast as script runs, with no permission and no gesture. A rate a page
//! controls is therefore never fatal: [`Paced`] coalesces such messages instead.
//!
//! The rules, per target and kind:
//! - **Document first.** A message names the document it describes (its document
//!   generation). One for an older document than the committed one is dropped. One for a
//!   newer document is **held** (one per kind and target; a later one replaces it) and
//!   comes back from [`Paced::commit`] when that document commits, so the shell applies
//!   it in the commit's transaction, after the commit's resets. Order across the surface
//!   and control channels therefore never matters: the two are not ordered against each
//!   other (contract §4), the generation is.
//! - **Budget without failure.** A message for the committed document is delivered at once
//!   while the channel's latest-state budget has tokens. Over budget it is **deferred**:
//!   kept as the one pending value of its kind and target, replaced by any later one, and
//!   delivered by the next [`Paced::flush`] (once per display refresh). While a value is
//!   pending, later ones of the same kind and target replace it instead of overtaking it,
//!   so a kind and target never go back to an older value.
//! - Bounded: at most one pending and one held value per kind and target.

use std::collections::{BTreeMap, BTreeSet};

use crate::state::Bucket;

/// What [`Paced::offer`] did with a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Offer<V> {
    /// Apply it now.
    Deliver(V),
    /// Kept for the next [`Paced::flush`] (over budget, or behind a pending value).
    Deferred,
    /// Kept until its document commits ([`Paced::commit`]).
    Held,
    /// For an older document than the committed one (or than a value already held):
    /// dropped, never applied.
    Stale,
}

/// Latest-state coalescing for one channel: `K` names the kind (cursor, text input,
/// title, ...), `V` is the message.
#[derive(Clone, Debug)]
pub struct Paced<K: Ord + Copy, V> {
    per_second: u32,
    burst: u32,
    bucket: Option<Bucket>,
    pending: BTreeMap<(u64, K), V>,
    held: BTreeMap<(u64, K), (u64, V)>,
}

impl<K: Ord + Copy, V> Paced<K, V> {
    /// `per_second` and `burst` size the budget for immediate delivery; values over it are
    /// deferred, never refused.
    pub fn new(per_second: u32, burst: u32) -> Self {
        Paced { per_second, burst, bucket: None, pending: BTreeMap::new(), held: BTreeMap::new() }
    }

    /// A value of `kind` for `target`, describing document `generation`, while
    /// `committed` is the target's committed document.
    pub fn offer(&mut self, target: u64, kind: K, generation: u64, committed: u64, value: V, now_ns: u64) -> Offer<V> {
        use std::cmp::Ordering::*;
        match generation.cmp(&committed) {
            Less => Offer::Stale,
            Greater => {
                let key = (target, kind);
                if self.held.get(&key).is_some_and(|(held, _)| *held > generation) {
                    return Offer::Stale;
                }
                self.held.insert(key, (generation, value));
                Offer::Held
            }
            Equal => {
                let key = (target, kind);
                if let Some(slot) = self.pending.get_mut(&key) {
                    *slot = value;
                    return Offer::Deferred;
                }
                let (per_second, burst) = (self.per_second, self.burst);
                if self.bucket.get_or_insert_with(|| Bucket::new(per_second, burst, now_ns)).take(now_ns) {
                    Offer::Deliver(value)
                } else {
                    self.pending.insert(key, value);
                    Offer::Deferred
                }
            }
        }
    }

    /// A newer value of this kind and target was applied out of band (for example one that
    /// turns secure keyboard entry on): the pending one is older and must not follow it.
    pub fn supersede(&mut self, target: u64, kind: K) {
        self.pending.remove(&(target, kind));
    }

    /// Takes the deferred value of this kind and target, if any (to apply it now).
    pub fn take(&mut self, target: u64, kind: K) -> Option<V> {
        self.pending.remove(&(target, kind))
    }

    /// `target` committed document `generation`. Pending values (older document) and held
    /// values of older documents are dropped; held values of exactly this document are
    /// returned, in kind order, to apply in the commit's transaction. Held values of a
    /// still newer document stay held.
    pub fn commit(&mut self, target: u64, generation: u64) -> Vec<(K, V)> {
        self.pending.retain(|(t, _), _| *t != target);
        let keys: Vec<(u64, K)> = self
            .held
            .iter()
            .filter(|((t, _), (held, _))| *t == target && *held <= generation)
            .map(|(key, _)| *key)
            .collect();
        let mut out = Vec::new();
        for key in keys {
            let (held, value) = self.held.remove(&key).expect("collected above");
            if held == generation {
                out.push((key.1, value));
            }
        }
        out
    }

    /// Every deferred value, once (call once per display refresh).
    pub fn flush(&mut self) -> Vec<(u64, K, V)> {
        std::mem::take(&mut self.pending).into_iter().map(|((target, kind), value)| (target, kind, value)).collect()
    }

    /// The target closed: forget everything about it.
    pub fn close(&mut self, target: u64) {
        self.pending.retain(|(t, _), _| *t != target);
        self.held.retain(|(t, _), _| *t != target);
    }

    /// Values kept (pending + held).
    pub fn kept(&self) -> usize {
        self.pending.len() + self.held.len()
    }
}

/// Cross-document commits of the control channel (contract §7.4): at most one commit
/// transaction per target per display refresh, showing the last commit read. Equivalent
/// to applying every commit, because the frames and held state of a skipped document are
/// stale under the last one. `V` is the commit.
#[derive(Clone, Debug)]
pub struct Commits<V> {
    applied: BTreeSet<u64>,
    pending: BTreeMap<u64, V>,
}

impl<V> Default for Commits<V> {
    fn default() -> Self {
        Commits { applied: BTreeSet::new(), pending: BTreeMap::new() }
    }
}

impl<V> Commits<V> {
    /// A commit for `target` was read: `Some` to apply now, `None` if it waits for the next
    /// [`Commits::refresh`] (it then replaces any commit already waiting).
    pub fn offer(&mut self, target: u64, commit: V) -> Option<V> {
        if self.pending.contains_key(&target) || self.applied.contains(&target) {
            self.pending.insert(target, commit);
            return None;
        }
        self.applied.insert(target);
        Some(commit)
    }

    /// A new display refresh: the last waiting commit of each target, to apply now.
    pub fn refresh(&mut self) -> Vec<(u64, V)> {
        self.applied.clear();
        let waiting = std::mem::take(&mut self.pending);
        self.applied.extend(waiting.keys().copied());
        waiting.into_iter().collect()
    }

    pub fn close(&mut self, target: u64) {
        self.applied.remove(&target);
        self.pending.remove(&target);
    }
}

/// Messages the shell reads from one host's control pipe per open target (at least one) and
/// display refresh (contract §7.4). An honest host's latest-state kinds, commits and
/// requests of one refresh fit; console lines and request loops of a page may not, and
/// then wait in the pipe.
pub const CONTROL_READS_PER_TARGET_PER_REFRESH: u32 = 32;

/// Backpressure on the control pipe (contract §7.4). The shell reads at most
/// [`CONTROL_READS_PER_TARGET_PER_REFRESH`] messages per open target per display refresh
/// and leaves the rest in the pipe until the next refresh, so a host whose pages produce
/// more waits in its writer and the page slows its own engine. Never a failure: a page
/// drives this rate through an honest host (a `console.log` loop, a permission-request
/// loop), so only a protocol violation ends a host.
#[derive(Clone, Debug, Default)]
pub struct ControlReads {
    read: u32,
}

impl ControlReads {
    /// Whether the shell may read one more message in this refresh while `open_targets`
    /// targets are open; counts it if so. `false`: stop reading until [`ControlReads::refresh`].
    pub fn may_read(&mut self, open_targets: usize) -> bool {
        let limit =
            CONTROL_READS_PER_TARGET_PER_REFRESH.saturating_mul(open_targets.clamp(1, u32::MAX as usize) as u32);
        if self.read >= limit {
            return false;
        }
        self.read += 1;
        true
    }

    /// A new display refresh: reading may go on.
    pub fn refresh(&mut self) {
        self.read = 0;
    }
}

/// The shell's answer to a page-driven request (contract §7.4), from [`Requests`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer<K, V> {
    /// Show it now. Its document is the tab's committed one, `generation`, so the prompt's
    /// origin is the origin of the navigation record of that generation.
    Show { target: u64, kind: K, generation: u64, value: V },
    /// Answer it at once as the user's refusal, without UI: one of its kind and target is
    /// pending, its document is older than the committed one (or never committed), or its
    /// target is not open.
    Refuse { target: u64, kind: K, value: V },
    /// Close the prompt shown for this kind and target and answer it as refused: a commit
    /// replaced its document, or the target closed.
    Close { target: u64, kind: K },
}

/// Page-driven requests of the control channel (contract §7.4): permission requests,
/// dialogs, authentication prompts, menus and the rest. Each names its target and the
/// document generation that asked.
/// - **Document first, as latest-state.** A request of the committed document is shown if
///   none of its kind and target is pending, else refused. One of a newer document is
///   **held** until that document's commit applies; one of an older document is refused.
///   Collapsed commits (`Commits`) therefore never show a request under the navigation
///   record of another document.
/// - **A commit closes the old document's requests.** The commit of a new document closes
///   every prompt of the document it replaces and refuses requests held for documents that
///   never committed.
/// - **Bounded.** One shown and one held request per kind and target.
#[derive(Clone, Debug)]
pub struct Requests<K, V> {
    committed: BTreeMap<u64, u64>,
    shown: BTreeMap<(u64, K), u64>,
    held: BTreeMap<(u64, K), (u64, V)>,
}

impl<K, V> Default for Requests<K, V> {
    fn default() -> Self {
        Requests { committed: BTreeMap::new(), shown: BTreeMap::new(), held: BTreeMap::new() }
    }
}

impl<K: Ord + Copy, V> Requests<K, V> {
    /// A target opened with its first committed document.
    pub fn bind(&mut self, target: u64, generation: u64) {
        self.committed.insert(target, generation);
    }

    /// A request read from the pipe.
    pub fn offer(&mut self, target: u64, kind: K, generation: u64, value: V) -> Vec<Answer<K, V>> {
        let Some(&committed) = self.committed.get(&target) else {
            return vec![Answer::Refuse { target, kind, value }];
        };
        if generation > committed {
            return match self.held.get(&(target, kind)) {
                Some((held, _)) if *held >= generation => vec![Answer::Refuse { target, kind, value }],
                _ => match self.held.insert((target, kind), (generation, value)) {
                    Some((_, older)) => vec![Answer::Refuse { target, kind, value: older }],
                    None => vec![],
                },
            };
        }
        if generation < committed || self.shown.contains_key(&(target, kind)) {
            return vec![Answer::Refuse { target, kind, value }];
        }
        self.shown.insert((target, kind), generation);
        vec![Answer::Show { target, kind, generation, value }]
    }

    /// The user answered the prompt shown for this kind and target.
    pub fn answered(&mut self, target: u64, kind: K) {
        self.shown.remove(&(target, kind));
    }

    /// A cross-document commit of `target` applied (a `Commits` transaction): closes the
    /// prompts of the documents it replaces, refuses requests held for documents that never
    /// committed, and shows those held for this one.
    pub fn commit(&mut self, target: u64, generation: u64) -> Vec<Answer<K, V>> {
        let mut out = Vec::new();
        match self.committed.get_mut(&target) {
            Some(committed) if *committed < generation => *committed = generation,
            _ => return out,
        }
        let replaced: Vec<K> = self
            .shown
            .iter()
            .filter(|((t, _), shown)| *t == target && **shown < generation)
            .map(|((_, k), _)| *k)
            .collect();
        for kind in replaced {
            self.shown.remove(&(target, kind));
            out.push(Answer::Close { target, kind });
        }
        let due: Vec<K> = self
            .held
            .iter()
            .filter(|((t, _), (held, _))| *t == target && *held <= generation)
            .map(|((_, k), _)| *k)
            .collect();
        for kind in due {
            let (held, value) = self.held.remove(&(target, kind)).expect("collected above");
            if held == generation {
                self.shown.insert((target, kind), generation);
                out.push(Answer::Show { target, kind, generation, value });
            } else {
                out.push(Answer::Refuse { target, kind, value });
            }
        }
        out
    }

    /// The target closed: its prompts close, its held requests are refused.
    pub fn close(&mut self, target: u64) -> Vec<Answer<K, V>> {
        self.committed.remove(&target);
        let mut out = Vec::new();
        let shown: Vec<K> = self.shown.keys().filter(|(t, _)| *t == target).map(|(_, k)| *k).collect();
        for kind in shown {
            self.shown.remove(&(target, kind));
            out.push(Answer::Close { target, kind });
        }
        let held: Vec<K> = self.held.keys().filter(|(t, _)| *t == target).map(|(_, k)| *k).collect();
        for kind in held {
            let (_, value) = self.held.remove(&(target, kind)).expect("collected above");
            out.push(Answer::Refuse { target, kind, value });
        }
        out
    }

    /// Requests kept (shown + held).
    pub fn kept(&self) -> usize {
        self.shown.len() + self.held.len()
    }
}
