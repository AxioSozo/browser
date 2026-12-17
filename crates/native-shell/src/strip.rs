//! The tab strip as plain data: spaces (Zen-style workspaces), the order of their tabs,
//! pinned tabs and the selection. No widgets and no engine: the UI toolkit (D7, not
//! decided) draws from [`Strip::spaces`] and applies [`StripEvent`]s; [`crate::Browser`]
//! keeps it in step with the shell core.
//!
//! Invariants (property-tested in `tests/browser.rs`):
//! - every tab is in exactly one space, once;
//! - a space's pinned tabs come first (`pinned` of them), its other tabs after;
//! - a space with tabs has a selected tab, and it is one of its own; an empty space has
//!   none;
//! - a space has one identity: a tab never moves into a space of another identity (I2:
//!   the tab's cookies and storage live in its identity's engine profile, so the move would
//!   show one identity's page in another's space).
//!
//! - a space has at most one [`Split`]: two different tabs of its own, side by side.
//!
//! Closing the selected tab selects the tab that was selected before it in that space if
//! it is still there (Zen and Firefox keep the "owner"), else its neighbour after it, else
//! before it.
//!
//! **Split view.** The selected tab of a space is its *focused* tab: the one the address
//! bar, keys and navigation go to ([`Strip::visible`]). When it is one side of the space's
//! split, both sides are on screen ([`Strip::visible_tabs`]) and focus moves between them
//! with [`Strip::select`] or [`Strip::focus_other`]; neither side is hidden by that.
//! Selecting a third tab of the space shows that tab alone and keeps the pair; selecting
//! either side again shows both. A pair ends with [`Strip::join`], or when a side is closed
//! or moves to another space: the other side stays on screen alone and, if the side that
//! went was focused, takes the focus. A reorder within the space keeps the pair. Only the
//! active space is ever on screen: another space's pair never is.

use crate::core::TabId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SpaceId(pub u64);

/// Two tabs of one space side by side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Split {
    pub left: TabId,
    pub right: TabId,
}

impl Split {
    pub fn contains(&self, tab: TabId) -> bool {
        self.left == tab || self.right == tab
    }

    /// The other side of `tab`, if `tab` is a side.
    pub fn partner(&self, tab: TabId) -> Option<TabId> {
        if tab == self.left {
            Some(self.right)
        } else if tab == self.right {
            Some(self.left)
        } else {
            None
        }
    }

    pub fn tabs(&self) -> [TabId; 2] {
        [self.left, self.right]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Space {
    pub id: SpaceId,
    pub name: String,
    /// The identity of every tab in this space (D9).
    pub identity: u32,
    /// Pinned tabs first, then the others.
    pub tabs: Vec<TabId>,
    pub pinned: usize,
    /// The focused tab: on screen when the space is active.
    pub selected: Option<TabId>,
    /// Two tabs of this space shown side by side while one of them is selected.
    pub split: Option<Split>,
    /// Earlier selections, newest last, for "select the owner on close".
    history: Vec<TabId>,
}

impl Space {
    pub fn is_pinned(&self, tab: TabId) -> bool {
        self.tabs.iter().take(self.pinned).any(|t| *t == tab)
    }

    /// What this space shows when it is active: both sides of its split (left, right) if
    /// the selected tab is one of them, else the selected tab alone, else nothing.
    pub fn visible_tabs(&self) -> Vec<TabId> {
        match (self.selected, self.split) {
            (Some(t), Some(split)) if split.contains(t) => split.tabs().to_vec(),
            (Some(t), _) => vec![t],
            (None, _) => Vec::new(),
        }
    }

    /// The other side of `tab`'s split in this space.
    pub fn partner(&self, tab: TabId) -> Option<TabId> {
        self.split.and_then(|s| s.partner(tab))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StripEvent {
    SpaceAdded {
        space: SpaceId,
    },
    SpaceRemoved {
        space: SpaceId,
    },
    SpaceRenamed {
        space: SpaceId,
    },
    /// The active space changed: its selected tab is the one on screen.
    SpaceActivated {
        space: SpaceId,
    },
    TabAdded {
        tab: TabId,
        space: SpaceId,
        index: usize,
    },
    TabRemoved {
        tab: TabId,
        space: SpaceId,
    },
    #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
    TabReplaced { space: SpaceId, old: TabId, new: TabId },
    TabMoved {
        tab: TabId,
        space: SpaceId,
        index: usize,
    },
    Pinned {
        tab: TabId,
        pinned: bool,
    },
    /// `tab` is the selected (focused) tab of `space` now (`None`: the space is empty).
    Selected {
        space: SpaceId,
        tab: Option<TabId>,
    },
    /// `left` and `right` of `space` are side by side now (an earlier pair of the space
    /// ended first, with [`StripEvent::Joined`]).
    Split {
        space: SpaceId,
        left: TabId,
        right: TabId,
    },
    /// `space`'s split ended (join, or a side was closed or moved out).
    Joined {
        space: SpaceId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripError {
    UnknownSpace,
    UnknownTab,
    /// The tab is in the strip already.
    Duplicate,
    /// The target space has another identity (I2).
    IdentityMismatch,
    /// The last space stays.
    LastSpace,
    /// A space with tabs is not removed.
    NotEmpty,
    /// A split needs two different tabs.
    SameTab,
    /// A split needs two tabs of one space (and so of one identity, I2).
    NotSameSpace,
    /// No split is on screen.
    NotSplit,
}

#[derive(Clone, Debug)]
pub struct Strip {
    spaces: Vec<Space>,
    active: SpaceId,
    next_space: u64,
    events: Vec<StripEvent>,
}

impl Strip {
    /// A strip with one space of `identity`.
    pub fn new(name: &str, identity: u32) -> Strip {
        let mut strip = Strip { spaces: Vec::new(), active: SpaceId(1), next_space: 1, events: Vec::new() };
        strip.add_space(name, identity);
        strip.events.clear();
        strip
    }

    pub fn spaces(&self) -> &[Space] {
        &self.spaces
    }

    pub fn space(&self, id: SpaceId) -> Option<&Space> {
        self.spaces.iter().find(|s| s.id == id)
    }

    fn space_mut(&mut self, id: SpaceId) -> Result<&mut Space, StripError> {
        self.spaces.iter_mut().find(|s| s.id == id).ok_or(StripError::UnknownSpace)
    }

    pub fn active(&self) -> SpaceId {
        self.active
    }

    pub fn active_space(&self) -> &Space {
        self.space(self.active).expect("the active space exists")
    }

    /// The focused tab on screen: the selected tab of the active space. In a split it is
    /// one of the [`Strip::visible_tabs`]; the other is on screen too.
    pub fn visible(&self) -> Option<TabId> {
        self.active_space().selected
    }

    /// Every tab on screen: the active space's [`Space::visible_tabs`]. Never a tab of
    /// another space.
    pub fn visible_tabs(&self) -> Vec<TabId> {
        self.active_space().visible_tabs()
    }

    /// The split of `space`, shown or not.
    pub fn split_of(&self, space: SpaceId) -> Option<Split> {
        self.space(space).and_then(|s| s.split)
    }

    /// The space `tab` is in.
    pub fn space_of(&self, tab: TabId) -> Option<SpaceId> {
        self.spaces.iter().find(|s| s.tabs.contains(&tab)).map(|s| s.id)
    }

    pub fn tabs(&self) -> impl Iterator<Item = TabId> + '_ {
        self.spaces.iter().flat_map(|s| s.tabs.iter().copied())
    }

    /// Events since the last call, in order.
    pub fn take_events(&mut self) -> Vec<StripEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn add_space(&mut self, name: &str, identity: u32) -> SpaceId {
        let id = SpaceId(self.next_space);
        self.next_space += 1;
        self.spaces.push(Space {
            id,
            name: name.to_owned(),
            identity,
            tabs: Vec::new(),
            pinned: 0,
            selected: None,
            split: None,
            history: Vec::new(),
        });
        self.events.push(StripEvent::SpaceAdded { space: id });
        id
    }

    pub fn rename_space(&mut self, space: SpaceId, name: &str) -> Result<(), StripError> {
        self.space_mut(space)?.name = name.to_owned();
        self.events.push(StripEvent::SpaceRenamed { space });
        Ok(())
    }

    /// Removes an **empty** space (close or move its tabs first); never the last one. The
    /// active space moves to the first one if it was this.
    pub fn remove_space(&mut self, space: SpaceId) -> Result<(), StripError> {
        if self.spaces.len() == 1 {
            return Err(StripError::LastSpace);
        }
        let at = self.spaces.iter().position(|s| s.id == space).ok_or(StripError::UnknownSpace)?;
        if !self.spaces[at].tabs.is_empty() {
            return Err(StripError::NotEmpty);
        }
        self.spaces.remove(at);
        self.events.push(StripEvent::SpaceRemoved { space });
        if self.active == space {
            self.active = self.spaces[0].id;
            self.events.push(StripEvent::SpaceActivated { space: self.active });
        }
        Ok(())
    }

    pub fn activate(&mut self, space: SpaceId) -> Result<(), StripError> {
        self.space_mut(space)?;
        if self.active != space {
            self.active = space;
            self.events.push(StripEvent::SpaceActivated { space });
        }
        Ok(())
    }

    /// Adds `tab` to `space` at `index` (clamped into the unpinned part; `None`: the end).
    pub fn add(&mut self, tab: TabId, space: SpaceId, index: Option<usize>) -> Result<usize, StripError> {
        if self.space_of(tab).is_some() {
            return Err(StripError::Duplicate);
        }
        let s = self.space_mut(space)?;
        let at = index.unwrap_or(s.tabs.len()).clamp(s.pinned, s.tabs.len());
        s.tabs.insert(at, tab);
        self.events.push(StripEvent::TabAdded { tab, space, index: at });
        if self.space(space).expect("exists").selected.is_none() {
            self.set_selected(tab)?;
        }
        Ok(at)
    }

    /// Keep the exact slot, its pin, split and owner-on-close history. The
    /// browser checks the replacement's identity before calling this.
    #[cfg(any(test, all(target_os = "macos", any(feature = "preview-gecko", all(feature = "offline-gecko-reopen", debug_assertions)))))]
    pub(crate) fn replace_tab(&mut self, old: TabId, new: TabId) -> Result<(), StripError> {
        if self.space_of(new).is_some() {
            return Err(StripError::Duplicate);
        }
        let space = self.space_of(old).ok_or(StripError::UnknownTab)?;
        let s = self.space_mut(space)?;
        let replace = |id: &mut TabId| {
            if *id == old {
                *id = new;
            }
        };
        s.tabs.iter_mut().for_each(replace);
        s.history.iter_mut().for_each(replace);
        if let Some(selected) = s.selected.as_mut() {
            replace(selected);
        }
        if let Some(split) = s.split.as_mut() {
            replace(&mut split.left);
            replace(&mut split.right);
        }
        self.events.push(StripEvent::TabReplaced { space, old, new });
        Ok(())
    }

    /// Removes `tab`; if it was selected, its space selects another (module docs).
    pub fn remove(&mut self, tab: TabId) -> Result<(), StripError> {
        let space = self.space_of(tab).ok_or(StripError::UnknownTab)?;
        let s = self.space_mut(space)?;
        let at = s.tabs.iter().position(|t| *t == tab).expect("found");
        s.tabs.remove(at);
        if at < s.pinned {
            s.pinned -= 1;
        }
        s.history.retain(|t| *t != tab);
        // A side going ends the pair; the other side was on screen with it and keeps it.
        let partner = s.partner(tab);
        if partner.is_some() {
            s.split = None;
        }
        let was_selected = s.selected == Some(tab);
        let next = if was_selected {
            partner
                .or_else(|| s.history.last().copied())
                .or_else(|| s.tabs.get(at).copied())
                .or_else(|| at.checked_sub(1).and_then(|i| s.tabs.get(i).copied()))
        } else {
            s.selected
        };
        s.selected = next;
        if let Some(n) = next {
            s.history.retain(|t| *t != n);
        }
        self.events.push(StripEvent::TabRemoved { tab, space });
        if partner.is_some() {
            self.events.push(StripEvent::Joined { space });
        }
        if was_selected {
            self.events.push(StripEvent::Selected { space, tab: next });
        }
        Ok(())
    }

    /// Selects `tab` in its space (and activates that space).
    pub fn select(&mut self, tab: TabId) -> Result<(), StripError> {
        let space = self.set_selected(tab)?;
        self.activate(space)
    }

    /// Shows `left` and `right` of one space side by side (the space activates). Focus stays
    /// on the selected tab if it is one of them, else goes to `left`. An earlier pair of the
    /// space ends ([`StripEvent::Joined`]). Two tabs of different spaces are refused, so a
    /// pair never spans spaces or identities.
    pub fn split(&mut self, left: TabId, right: TabId) -> Result<(), StripError> {
        if left == right {
            return Err(StripError::SameTab);
        }
        let space = self.space_of(left).ok_or(StripError::UnknownTab)?;
        if self.space_of(right).ok_or(StripError::UnknownTab)? != space {
            return Err(StripError::NotSameSpace);
        }
        let pair = Split { left, right };
        let s = self.space_mut(space)?;
        if s.split != Some(pair) {
            if s.split.take().is_some() {
                self.events.push(StripEvent::Joined { space });
            }
            self.space_mut(space)?.split = Some(pair);
            self.events.push(StripEvent::Split { space, left, right });
        }
        let selected = self.space(space).expect("exists").selected;
        if !selected.is_some_and(|t| pair.contains(t)) {
            self.set_selected(left)?;
        }
        self.activate(space)
    }

    /// Ends `space`'s split: its focused tab stays (on screen if the space is active).
    /// `Ok(false)`: it had none.
    pub fn join(&mut self, space: SpaceId) -> Result<bool, StripError> {
        if self.space_mut(space)?.split.take().is_none() {
            return Ok(false);
        }
        self.events.push(StripEvent::Joined { space });
        Ok(true)
    }

    /// Moves the focus to the other side of the split on screen; both stay on screen.
    pub fn focus_other(&mut self) -> Result<TabId, StripError> {
        let s = self.active_space();
        let other = s.selected.and_then(|t| s.partner(t)).ok_or(StripError::NotSplit)?;
        self.set_selected(other)?;
        Ok(other)
    }

    /// Selects `tab` in its space without activating the space.
    fn set_selected(&mut self, tab: TabId) -> Result<SpaceId, StripError> {
        let space = self.space_of(tab).ok_or(StripError::UnknownTab)?;
        let s = self.space_mut(space)?;
        if s.selected != Some(tab) {
            if let Some(old) = s.selected {
                s.history.retain(|t| *t != old);
                s.history.push(old);
                // Bounded: the owner chain is short in practice.
                if s.history.len() > 64 {
                    s.history.remove(0);
                }
            }
            s.history.retain(|t| *t != tab);
            s.selected = Some(tab);
            self.events.push(StripEvent::Selected { space, tab: Some(tab) });
        }
        Ok(space)
    }

    /// Moves `tab` to `index` of `space` (another space of the same identity, or its own).
    /// A pinned tab stays in the pinned part and an unpinned one in the other part: the
    /// index is clamped into its part. A side of a split that moves to another space ends
    /// the pair (as [`Strip::remove`] does); a move within its space keeps it.
    pub fn move_tab(&mut self, tab: TabId, space: SpaceId, index: usize) -> Result<usize, StripError> {
        let from = self.space_of(tab).ok_or(StripError::UnknownTab)?;
        let identity = self.space(from).expect("exists").identity;
        if self.space(space).ok_or(StripError::UnknownSpace)?.identity != identity {
            return Err(StripError::IdentityMismatch);
        }
        let pinned = self.space(from).expect("exists").is_pinned(tab);
        if from != space {
            self.remove(tab)?;
            // `remove` reported it; the move is one event for the UI.
            self.events.retain(|e| *e != StripEvent::TabRemoved { tab, space: from });
        } else {
            let s = self.space_mut(from)?;
            let at = s.tabs.iter().position(|t| *t == tab).expect("found");
            s.tabs.remove(at);
            if pinned {
                s.pinned -= 1;
            }
        }
        let s = self.space_mut(space)?;
        let at = if pinned { index.min(s.pinned) } else { index.clamp(s.pinned, s.tabs.len()) };
        s.tabs.insert(at, tab);
        if pinned {
            s.pinned += 1;
        }
        self.events.push(StripEvent::TabMoved { tab, space, index: at });
        if from != space && self.space(space).expect("exists").selected.is_none() {
            self.set_selected(tab)?;
        }
        Ok(at)
    }

    /// Pins or unpins `tab`: it moves to the end of the pinned part, or to the start of the
    /// unpinned part.
    pub fn pin(&mut self, tab: TabId, pinned: bool) -> Result<(), StripError> {
        let space = self.space_of(tab).ok_or(StripError::UnknownTab)?;
        let s = self.space_mut(space)?;
        if s.is_pinned(tab) == pinned {
            return Ok(());
        }
        let at = s.tabs.iter().position(|t| *t == tab).expect("found");
        s.tabs.remove(at);
        if pinned {
            s.tabs.insert(s.pinned, tab);
            s.pinned += 1;
        } else {
            s.pinned -= 1;
            s.tabs.insert(s.pinned, tab);
        }
        self.events.push(StripEvent::Pinned { tab, pinned });
        Ok(())
    }

    /// Checks the invariants (for tests and debug builds).
    pub fn check(&self) -> Result<(), String> {
        let mut seen = std::collections::BTreeSet::new();
        for s in &self.spaces {
            if s.pinned > s.tabs.len() {
                return Err(format!("{:?}: pinned {} > {}", s.id, s.pinned, s.tabs.len()));
            }
            for t in &s.tabs {
                if !seen.insert(*t) {
                    return Err(format!("{t:?} twice"));
                }
            }
            match s.selected {
                Some(t) if !s.tabs.contains(&t) => return Err(format!("{:?} selects {t:?}, not its own", s.id)),
                None if !s.tabs.is_empty() => return Err(format!("{:?} has tabs and no selection", s.id)),
                _ => {}
            }
            if s.history.iter().any(|t| !s.tabs.contains(t)) {
                return Err(format!("{:?}: stale history", s.id));
            }
            if let Some(split) = s.split {
                if split.left == split.right {
                    return Err(format!("{:?}: split of one tab", s.id));
                }
                if !s.tabs.contains(&split.left) || !s.tabs.contains(&split.right) {
                    return Err(format!("{:?}: split of a tab not its own", s.id));
                }
            }
        }
        if self.space(self.active).is_none() {
            return Err("no active space".into());
        }
        Ok(())
    }

    /// Restores a space as saved (session restore): no events.
    pub(crate) fn restore_space(
        &mut self,
        name: &str,
        identity: u32,
        tabs: Vec<TabId>,
        pinned: usize,
        selected: Option<TabId>,
    ) -> SpaceId {
        let id = SpaceId(self.next_space);
        self.next_space += 1;
        let pinned = pinned.min(tabs.len());
        let selected = selected.filter(|t| tabs.contains(t)).or(tabs.first().copied());
        self.spaces.push(Space {
            id,
            name: name.to_owned(),
            identity,
            tabs,
            pinned,
            selected,
            split: None,
            history: Vec::new(),
        });
        id
    }

    /// Replaces every space by restored ones (session restore); `active` is an index.
    pub(crate) fn replace_spaces(&mut self, keep: Vec<SpaceId>, active: usize) {
        self.spaces.retain(|s| keep.contains(&s.id));
        if self.spaces.is_empty() {
            return;
        }
        self.active = self.spaces[active.min(self.spaces.len() - 1)].id;
        self.events.clear();
    }
}

#[cfg(test)]
mod split_tests {
    use super::*;
    use proptest::prelude::*;

    fn t(n: u64) -> TabId {
        TabId(n)
    }

    /// One space "Home" (identity 1) with tabs 1..=n, tab 1 selected.
    fn strip_with(n: u64) -> (Strip, SpaceId) {
        let mut strip = Strip::new("Home", 1);
        let home = strip.active();
        for i in 1..=n {
            strip.add(t(i), home, None).unwrap();
        }
        strip.take_events();
        (strip, home)
    }

    #[test]
    fn replacing_and_restoring_a_pin_preserves_selection_split_and_history() {
        let (mut s, space) = strip_with(3);
        s.pin(t(2), true).unwrap();
        s.select(t(2)).unwrap();
        s.split(t(3), t(2)).unwrap();
        let initial = s.active_space().clone();
        s.take_events();
        s.replace_tab(t(2), t(4)).unwrap();
        assert_eq!(s.visible(), Some(t(4)));
        assert!(s.active_space().is_pinned(t(4)));
        assert_eq!(s.visible_tabs(), [t(3), t(4)]);
        assert_eq!(s.take_events(), [StripEvent::TabReplaced { space, old: t(2), new: t(4) }]);
        s.check().unwrap();
        s.replace_tab(t(4), t(2)).unwrap();
        assert_eq!(s.active_space(), &initial);
        s.check().unwrap();
    }

    #[test]
    fn replacing_a_background_entry_never_selects_it_or_loses_its_history() {
        let (mut s, _) = strip_with(3);
        s.select(t(3)).unwrap();
        s.replace_tab(t(1), t(4)).unwrap();
        assert_eq!(s.visible(), Some(t(3)));
        s.remove(t(3)).unwrap();
        assert_eq!(s.visible(), Some(t(4)));
        let keep = s.active_space().clone();
        assert_eq!(s.replace_tab(t(4), t(2)), Err(StripError::Duplicate));
        assert_eq!(s.replace_tab(t(9), t(5)), Err(StripError::UnknownTab));
        assert_eq!(s.active_space(), &keep);
        s.check().unwrap();
    }

    #[test]
    fn two_tabs_of_the_active_space_are_on_screen_together() {
        let (mut strip, home) = strip_with(3);
        strip.split(t(1), t(2)).unwrap();
        assert_eq!(strip.visible(), Some(t(1)), "the selected side keeps the focus");
        assert_eq!(strip.visible_tabs(), vec![t(1), t(2)]);
        assert_eq!(strip.split_of(home), Some(Split { left: t(1), right: t(2) }));
        assert_eq!(strip.take_events(), vec![StripEvent::Split { space: home, left: t(1), right: t(2) }]);
        strip.check().unwrap();
    }

    #[test]
    fn a_split_of_two_unselected_tabs_focuses_the_left() {
        let (mut strip, home) = strip_with(3);
        strip.split(t(3), t(2)).unwrap();
        assert_eq!((strip.visible(), strip.visible_tabs()), (Some(t(3)), vec![t(3), t(2)]));
        assert_eq!(
            strip.take_events(),
            vec![
                StripEvent::Split { space: home, left: t(3), right: t(2) },
                StripEvent::Selected { space: home, tab: Some(t(3)) },
            ]
        );
    }

    #[test]
    fn focus_moves_to_the_other_side_without_hiding_the_first() {
        let (mut strip, home) = strip_with(3);
        strip.split(t(1), t(2)).unwrap();
        strip.take_events();
        assert_eq!(strip.focus_other(), Ok(t(2)));
        assert_eq!((strip.visible(), strip.visible_tabs()), (Some(t(2)), vec![t(1), t(2)]));
        assert_eq!(strip.take_events(), vec![StripEvent::Selected { space: home, tab: Some(t(2)) }]);
        // Selecting a side directly is the same focus move.
        strip.select(t(1)).unwrap();
        assert_eq!((strip.visible(), strip.visible_tabs()), (Some(t(1)), vec![t(1), t(2)]));
        strip.check().unwrap();
    }

    #[test]
    fn a_third_tab_shows_alone_and_the_pair_comes_back() {
        let (mut strip, home) = strip_with(3);
        strip.split(t(1), t(2)).unwrap();
        strip.focus_other().unwrap();
        strip.select(t(3)).unwrap();
        assert_eq!((strip.visible(), strip.visible_tabs()), (Some(t(3)), vec![t(3)]));
        assert_eq!(strip.split_of(home), Some(Split { left: t(1), right: t(2) }), "the pair is kept");
        assert_eq!(strip.focus_other(), Err(StripError::NotSplit));
        strip.select(t(1)).unwrap();
        assert_eq!((strip.visible(), strip.visible_tabs()), (Some(t(1)), vec![t(1), t(2)]));
        // A new pair with the third tab replaces the old one.
        strip.take_events();
        strip.split(t(1), t(3)).unwrap();
        assert_eq!(strip.visible_tabs(), vec![t(1), t(3)]);
        assert_eq!(
            strip.take_events(),
            vec![StripEvent::Joined { space: home }, StripEvent::Split { space: home, left: t(1), right: t(3) }]
        );
        strip.check().unwrap();
    }

    #[test]
    fn closing_a_side_falls_back_to_the_other_alone() {
        // The focused side closes: the other side takes the focus (not the owner).
        let (mut strip, home) = strip_with(3);
        strip.select(t(3)).unwrap();
        strip.split(t(1), t(2)).unwrap();
        strip.focus_other().unwrap();
        strip.take_events();
        strip.remove(t(2)).unwrap();
        assert_eq!((strip.visible(), strip.visible_tabs()), (Some(t(1)), vec![t(1)]));
        assert_eq!(strip.split_of(home), None);
        assert_eq!(
            strip.take_events(),
            vec![
                StripEvent::TabRemoved { tab: t(2), space: home },
                StripEvent::Joined { space: home },
                StripEvent::Selected { space: home, tab: Some(t(1)) },
            ]
        );
        strip.check().unwrap();

        // The other side closes: the focus stays.
        let (mut strip, home) = strip_with(3);
        strip.split(t(1), t(2)).unwrap();
        strip.take_events();
        strip.remove(t(2)).unwrap();
        assert_eq!((strip.visible(), strip.visible_tabs()), (Some(t(1)), vec![t(1)]));
        assert_eq!(
            strip.take_events(),
            vec![StripEvent::TabRemoved { tab: t(2), space: home }, StripEvent::Joined { space: home }]
        );

        // A hidden pair (a third tab on screen) ends too; what is on screen does not change.
        let (mut strip, home) = strip_with(3);
        strip.split(t(1), t(2)).unwrap();
        strip.select(t(3)).unwrap();
        strip.remove(t(1)).unwrap();
        assert_eq!((strip.visible_tabs(), strip.split_of(home)), (vec![t(3)], None));
        strip.check().unwrap();
    }

    #[test]
    fn moving_a_side_to_another_space_falls_back_to_one() {
        let (mut strip, home) = strip_with(3);
        let work = strip.add_space("Work", 1);
        strip.split(t(1), t(2)).unwrap();
        strip.take_events();
        strip.move_tab(t(1), work, 0).unwrap();
        assert_eq!((strip.active(), strip.visible(), strip.visible_tabs()), (home, Some(t(2)), vec![t(2)]));
        assert_eq!((strip.split_of(home), strip.split_of(work)), (None, None), "the pair does not follow the tab");
        assert_eq!(
            strip.take_events(),
            vec![
                StripEvent::Joined { space: home },
                StripEvent::Selected { space: home, tab: Some(t(2)) },
                StripEvent::TabMoved { tab: t(1), space: work, index: 0 },
                StripEvent::Selected { space: work, tab: Some(t(1)) },
            ]
        );
        strip.check().unwrap();
    }

    #[test]
    fn a_reorder_or_pin_within_the_space_keeps_the_pair() {
        let (mut strip, home) = strip_with(3);
        strip.split(t(1), t(2)).unwrap();
        strip.move_tab(t(2), home, 2).unwrap();
        strip.pin(t(1), true).unwrap();
        assert_eq!(strip.active_space().tabs, vec![t(1), t(3), t(2)]);
        assert_eq!(strip.visible_tabs(), vec![t(1), t(2)]);
        strip.check().unwrap();
    }

    #[test]
    fn join_ends_the_pair_and_keeps_the_focused_side() {
        let (mut strip, home) = strip_with(3);
        strip.split(t(1), t(2)).unwrap();
        strip.focus_other().unwrap();
        strip.take_events();
        assert_eq!(strip.join(home), Ok(true));
        assert_eq!((strip.visible(), strip.visible_tabs(), strip.split_of(home)), (Some(t(2)), vec![t(2)], None));
        assert_eq!(strip.take_events(), vec![StripEvent::Joined { space: home }]);
        assert_eq!(strip.join(home), Ok(false));
        assert!(strip.take_events().is_empty());
        assert_eq!(strip.focus_other(), Err(StripError::NotSplit));
        // Selecting the former partner now shows it alone.
        strip.select(t(1)).unwrap();
        assert_eq!(strip.visible_tabs(), vec![t(1)]);
        assert_eq!(strip.join(SpaceId(99)), Err(StripError::UnknownSpace));
        strip.check().unwrap();
    }

    #[test]
    fn a_split_never_leaks_into_another_space() {
        let (mut strip, home) = strip_with(2);
        let work = strip.add_space("Work", 1);
        let other = strip.add_space("Other identity", 2);
        strip.add(t(10), work, None).unwrap();
        strip.add(t(11), work, None).unwrap();
        strip.add(t(20), other, None).unwrap();
        strip.split(t(1), t(2)).unwrap();
        strip.take_events();

        // Pairs across spaces (same identity or not) are refused, with no change.
        assert_eq!(strip.split(t(1), t(10)), Err(StripError::NotSameSpace));
        assert_eq!(strip.split(t(2), t(20)), Err(StripError::NotSameSpace));
        assert_eq!(strip.split(t(1), t(1)), Err(StripError::SameTab));
        assert_eq!(strip.split(t(1), t(99)), Err(StripError::UnknownTab));
        assert!(strip.take_events().is_empty());
        assert_eq!(strip.visible_tabs(), vec![t(1), t(2)]);

        // Another space on screen shows only its own selection; the pair waits in Home.
        strip.activate(work).unwrap();
        assert_eq!((strip.visible(), strip.visible_tabs()), (Some(t(10)), vec![t(10)]));
        assert_eq!(strip.focus_other(), Err(StripError::NotSplit));
        assert_eq!((strip.split_of(work), strip.split_of(home)), (None, Some(Split { left: t(1), right: t(2) })));

        // A pair in Work: Home's pair is untouched, and only Work's is on screen.
        strip.split(t(10), t(11)).unwrap();
        assert_eq!(strip.visible_tabs(), vec![t(10), t(11)]);
        assert_eq!(strip.split_of(home), Some(Split { left: t(1), right: t(2) }));
        assert!(strip.visible_tabs().iter().all(|t| strip.space_of(*t) == Some(work)));

        // Selecting a side of Home's pair activates Home and shows that pair only.
        strip.select(t(2)).unwrap();
        assert_eq!((strip.active(), strip.visible(), strip.visible_tabs()), (home, Some(t(2)), vec![t(1), t(2)]));
        // Splitting in a non-active space activates it; its selected side keeps the focus.
        strip.join(work).unwrap();
        strip.split(t(11), t(10)).unwrap();
        assert_eq!((strip.active(), strip.visible(), strip.visible_tabs()), (work, Some(t(10)), vec![t(11), t(10)]));
        strip.check().unwrap();
    }

    #[test]
    fn single_tab_behaviour_is_unchanged_without_a_split() {
        let (mut strip, home) = strip_with(3);
        strip.select(t(2)).unwrap();
        strip.select(t(3)).unwrap();
        assert_eq!(strip.visible_tabs(), vec![t(3)]);
        strip.remove(t(3)).unwrap();
        assert_eq!(strip.visible(), Some(t(2)), "the owner, as before");
        assert_eq!(strip.visible_tabs(), vec![t(2)]);
        assert!(!strip.take_events().iter().any(|e| matches!(e, StripEvent::Split { .. } | StripEvent::Joined { .. })));
        let empty = strip.add_space("Empty", 1);
        strip.activate(empty).unwrap();
        assert_eq!((strip.visible(), strip.visible_tabs()), (None, vec![]));
        assert_eq!(strip.split_of(home), None);
    }

    #[test]
    fn a_restored_space_has_no_split() {
        let mut strip = Strip::new("Home", 1);
        let first = strip.active();
        let kept = strip.restore_space("Back", 1, vec![t(1), t(2)], 0, Some(t(2)));
        strip.replace_spaces(vec![kept], 0);
        assert!(strip.space(first).is_none());
        assert_eq!((strip.visible_tabs(), strip.split_of(kept)), (vec![t(2)], None));
        strip.check().unwrap();
    }

    #[derive(Clone, Debug)]
    enum Op {
        Add(usize),
        Remove(usize),
        Select(usize),
        Move(usize, usize, usize),
        Split(usize, usize),
        Join(usize),
        FocusOther,
        AddSpace(u32),
        Activate(usize),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => (0..4usize).prop_map(Op::Add),
            2 => (0..32usize).prop_map(Op::Remove),
            2 => (0..32usize).prop_map(Op::Select),
            2 => (0..32usize, 0..4usize, 0..12usize).prop_map(|(a, b, c)| Op::Move(a, b, c)),
            3 => (0..32usize, 0..32usize).prop_map(|(a, b)| Op::Split(a, b)),
            1 => (0..4usize).prop_map(Op::Join),
            2 => Just(Op::FocusOther),
            1 => (1..3u32).prop_map(Op::AddSpace),
            1 => (0..4usize).prop_map(Op::Activate),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

        /// Under random strip and split operations: the invariants hold; what is on screen
        /// is one or two tabs of the active space only, the focused one among them, two only
        /// as the space's pair; focus moves never change the set on screen.
        #[test]
        fn split_view_keeps_its_invariants(ops in proptest::collection::vec(op(), 1..80)) {
            let mut strip = Strip::new("Home", 1);
            let mut next = 1u64;
            let mut alive: Vec<TabId> = Vec::new();
            for op in ops {
                let spaces: Vec<SpaceId> = strip.spaces().iter().map(|s| s.id).collect();
                let pick_space = |i: usize| spaces[i % spaces.len()];
                let pick_tab = |i: usize| (!alive.is_empty()).then(|| alive[i % alive.len()]);
                let before = strip.visible_tabs();
                match op {
                    Op::Add(space) => {
                        strip.add(TabId(next), pick_space(space), None).unwrap();
                        alive.push(TabId(next));
                        next += 1;
                    }
                    Op::Remove(i) => if let Some(tab) = pick_tab(i) {
                        strip.remove(tab).unwrap();
                        alive.retain(|t| *t != tab);
                    },
                    Op::Select(i) => if let Some(tab) = pick_tab(i) {
                        strip.select(tab).unwrap();
                        prop_assert_eq!(strip.visible(), Some(tab));
                        if before.contains(&tab) {
                            prop_assert_eq!(strip.visible_tabs(), before);
                        }
                    },
                    Op::Move(i, space, index) => if let Some(tab) = pick_tab(i) {
                        let _ = strip.move_tab(tab, pick_space(space), index);
                    },
                    Op::Split(a, b) => if let (Some(a), Some(b)) = (pick_tab(a), pick_tab(b)) {
                        let same = strip.space_of(a) == strip.space_of(b);
                        match strip.split(a, b) {
                            Ok(()) => {
                                prop_assert!(same && a != b);
                                prop_assert_eq!(strip.visible_tabs(), vec![a, b]);
                            }
                            Err(StripError::SameTab) => prop_assert_eq!(a, b),
                            Err(e) => {
                                prop_assert_eq!(e, StripError::NotSameSpace);
                                prop_assert!(!same);
                                prop_assert_eq!(strip.visible_tabs(), before);
                            }
                        }
                    },
                    Op::Join(i) => { strip.join(pick_space(i)).unwrap(); }
                    Op::FocusOther => match strip.focus_other() {
                        Ok(tab) => {
                            prop_assert_eq!(strip.visible(), Some(tab));
                            prop_assert_eq!(strip.visible_tabs(), before);
                        }
                        Err(e) => {
                            prop_assert_eq!(e, StripError::NotSplit);
                            prop_assert!(before.len() < 2);
                        }
                    },
                    Op::AddSpace(identity) => { strip.add_space("s", identity); }
                    Op::Activate(i) => { strip.activate(pick_space(i)).unwrap(); }
                }
                prop_assert_eq!(strip.check(), Ok(()));
                let shown = strip.visible_tabs();
                let active = strip.active();
                prop_assert!(shown.len() <= 2);
                prop_assert!(shown.iter().all(|t| strip.space_of(*t) == Some(active)));
                prop_assert_eq!(shown.first().is_some(), strip.visible().is_some());
                if let Some(focus) = strip.visible() {
                    prop_assert!(shown.contains(&focus));
                }
                if shown.len() == 2 {
                    prop_assert_eq!(strip.split_of(active).map(|s| s.tabs().to_vec()), Some(shown.clone()));
                }
                for s in strip.spaces() {
                    if let Some(split) = s.split {
                        prop_assert!(split.tabs().iter().all(|t| strip.space_of(*t) == Some(s.id)));
                    }
                }
            }
        }
    }
}
