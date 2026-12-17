//! Commit collapse that remembers what it collapsed.
//!
//! [`native_surface::latest::Commits`] applies at most one cross-document commit per target
//! per refresh: a commit that waits is replaced by a later one (§7.4). The replaced commit
//! still happened in the host: its generation and the navigation it settled must reach the
//! navigation record, or a navigation the host committed stays pending for good. This
//! wrapper keeps `(gen, nav)` of every commit replaced while waiting and hands them over
//! with the commit that replaced them.

use std::collections::BTreeMap;

use native_surface::latest::Commits;

/// One refreshed commit: its target, the commit, and the `(gen, nav)` of the commits it
/// replaced while waiting, in the order read.
pub type Refreshed<V> = (u64, V, Vec<(u64, u64)>);

/// What collapse needs to know of a commit.
pub trait CommitIds {
    fn gen(&self) -> u64;
    fn nav(&self) -> u64;
}

pub struct CommitQueue<V> {
    inner: Commits<V>,
    waiting: BTreeMap<u64, (u64, u64)>,
    collapsed: BTreeMap<u64, Vec<(u64, u64)>>,
}

impl<V> Default for CommitQueue<V> {
    fn default() -> Self {
        CommitQueue { inner: Commits::default(), waiting: BTreeMap::new(), collapsed: BTreeMap::new() }
    }
}

impl<V: CommitIds> CommitQueue<V> {
    /// A commit for `target` was read: `Some` to apply now (nothing collapsed before it),
    /// `None` if it waits for the next [`CommitQueue::refresh`].
    pub fn offer(&mut self, target: u64, commit: V) -> Option<V> {
        let ids = (commit.gen(), commit.nav());
        let now = self.inner.offer(target, commit);
        if now.is_none() {
            if let Some(replaced) = self.waiting.insert(target, ids) {
                self.collapsed.entry(target).or_default().push(replaced);
            }
        }
        now
    }

    /// A new display refresh: per target, the last waiting commit and the `(gen, nav)` of
    /// those it replaced, in the order read.
    pub fn refresh(&mut self) -> Vec<Refreshed<V>> {
        self.waiting.clear();
        let mut collapsed = std::mem::take(&mut self.collapsed);
        self.inner
            .refresh()
            .into_iter()
            .map(|(target, commit)| {
                let before = collapsed.remove(&target).unwrap_or_default();
                (target, commit, before)
            })
            .collect()
    }

    pub fn close(&mut self, target: u64) {
        self.inner.close(target);
        self.waiting.remove(&target);
        self.collapsed.remove(&target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct C(u64, u64);
    impl CommitIds for C {
        fn gen(&self) -> u64 {
            self.0
        }
        fn nav(&self) -> u64 {
            self.1
        }
    }

    #[test]
    fn what_collapsed_comes_with_the_commit_that_replaced_it() {
        let mut q = CommitQueue::default();
        assert!(q.offer(1, C(1, 1)).is_some());
        assert!(q.offer(1, C(2, 2)).is_none());
        assert!(q.offer(1, C(3, 3)).is_none());
        assert!(q.offer(1, C(4, 0)).is_none());
        assert!(q.offer(2, C(9, 0)).is_some());
        let out = q.refresh();
        assert_eq!(out.len(), 1);
        let (target, last, before) = &out[0];
        assert_eq!((*target, last.0, last.1, before.clone()), (1, 4, 0, vec![(2, 2), (3, 3)]));
        assert!(q.refresh().is_empty());
        // Closed: nothing of it comes back.
        assert!(q.offer(3, C(1, 0)).is_some());
        assert!(q.offer(3, C(2, 0)).is_none());
        assert!(q.offer(3, C(3, 0)).is_none());
        q.close(3);
        assert!(q.refresh().is_empty());
    }
}
