//! A tab's cover, panels and input gate (contract §16, §17a).
//!
//! **Cover.** A tab is covered from the moment it binds to a host and again from every
//! cross-document commit. The cover lifts only when the committed document has shown
//! itself: its `first_paint`, plus
//! - in frames mode, a content frame of that generation **of this binding** (the
//!   compositor's call, [`Cover::content_frame`], wired in M1 item 2), or
//! - in remote-layer mode, a hold of one refresh after the `first_paint` (§17a item 1).
//!
//! A `first_paint` of a document whose commit the shell has not applied yet (commits
//! collapse per refresh) is held and counts when that commit applies. A recovery (a
//! crash, a failed host, a restart) never uncovers: the panel stays until a new document
//! commits and paints.
//!
//! **Bindings.** Host generations start again with every host, so a generation alone does
//! not say which host a frame came from. The cover is bound to the tab's target (global,
//! never reused, a new one for every host the tab moves to), and a frame of any other
//! target, or one reported while the tab has no host, is ignored.

use std::time::{Duration, Instant};

use native_engine::schema::Presentation;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Panel {
    /// The tab's content process crashed; the host lives on.
    Crashed,
    /// A fault a page could have caused, found in this tab's messages: the tab was ended.
    TabFault(String),
    /// The host failed; the tab waits for the restart plan or the user.
    HostFailed(String),
    /// Three strikes: only the user's reload starts the engine again.
    RestartLimit,
    /// Not loaded since its host failed: it loads when the user selects it (I4).
    Unloaded,
}

#[derive(Clone, Debug)]
pub struct Cover {
    presentation: Presentation,
    /// The target this cover belongs to now (0: no host).
    binding: u64,
    hold: Duration,
    covered: bool,
    /// The host generation whose paint lifts the cover (0: no document yet).
    gen: u64,
    painted: bool,
    framed: bool,
    hold_until: Option<Instant>,
    early_paint: Option<u64>,
    early_frame: Option<u64>,
}

impl Cover {
    pub fn new(presentation: Presentation, hold: Duration) -> Cover {
        Cover {
            presentation,
            binding: 0,
            hold,
            covered: true,
            gen: 0,
            painted: false,
            framed: false,
            hold_until: None,
            early_paint: None,
            early_frame: None,
        }
    }

    pub fn covered(&self) -> bool {
        self.covered
    }

    /// The committed document's `first_paint` counted (the cover waits for its frame or
    /// hold now).
    pub fn painted(&self) -> bool {
        self.painted
    }

    /// The host generation whose paint lifts the cover (0: no document yet).
    pub fn generation(&self) -> u64 {
        self.gen
    }

    /// Bound to a (new) host as `target`: covered, nothing painted.
    pub fn bind(&mut self, presentation: Presentation, target: u64) {
        *self = Cover::new(presentation, self.hold);
        self.binding = target;
    }

    /// The binding this cover takes frames for (0: none).
    pub fn binding(&self) -> u64 {
        self.binding
    }

    /// A recovery in the same binding (a crashed document): covered until a new commit
    /// paints.
    pub fn recover(&mut self) {
        let (presentation, binding) = (self.presentation, self.binding);
        self.bind(presentation, binding);
    }

    /// The tab lost its host: covered, and no frame counts until the next binding.
    pub fn unbind(&mut self) {
        let presentation = self.presentation;
        self.bind(presentation, 0);
    }

    /// A cross-document commit of host generation `gen` applied.
    pub fn commit(&mut self, gen: u64, now: Instant) {
        self.covered = true;
        self.gen = gen;
        self.painted = false;
        self.framed = self.early_frame == Some(gen);
        self.hold_until = None;
        if self.early_paint == Some(gen) {
            self.paint(now);
        }
        self.early_paint = self.early_paint.filter(|g| *g > gen);
        self.early_frame = self.early_frame.filter(|g| *g > gen);
    }

    /// `first_paint` of `gen`, where `committed` is the tab's committed host generation.
    pub fn first_paint(&mut self, gen: u64, committed: u64, now: Instant) {
        if gen == committed && gen == self.gen {
            self.paint(now);
        } else if gen > committed {
            self.early_paint = Some(self.early_paint.map_or(gen, |g| g.max(gen)));
        }
    }

    /// The compositor showed a content frame of `gen` of `target` (frames mode; M1 item 2).
    /// A frame of another target (an earlier binding of this tab) is ignored.
    pub fn content_frame(&mut self, target: u64, gen: u64) {
        if target == 0 || target != self.binding {
            return;
        }
        if gen == self.gen && gen != 0 {
            self.framed = true;
        } else if gen > self.gen {
            self.early_frame = Some(self.early_frame.map_or(gen, |g| g.max(gen)));
        }
    }

    fn paint(&mut self, now: Instant) {
        self.painted = true;
        self.hold_until = Some(now + self.hold);
    }

    /// Remote-layer mode: the compositor committed the cover and `commit_ack` went out now.
    /// A `first_paint` that came before the ack (a host that did not wait for it) gets its
    /// hold again from now, so the cover never lifts before the host could have shown the
    /// committed document (§17a).
    pub fn acked(&mut self, now: Instant) {
        if self.hold_until.is_some() {
            self.hold_until = Some(now + self.hold);
        }
    }

    /// Lifts the cover when its document has shown itself and nothing else holds it.
    /// Returns true when it lifted now.
    pub fn update(&mut self, now: Instant, blocked: bool) -> bool {
        if !self.covered || blocked || !self.painted {
            return false;
        }
        let shown = match self.presentation {
            Presentation::Frames => self.framed,
            Presentation::RemoteLayer => self.hold_until.is_some_and(|t| now >= t),
        };
        if shown {
            self.covered = false;
        }
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLD: Duration = Duration::from_millis(16);

    #[test]
    fn frames_need_the_paint_and_a_frame_of_the_committed_document() {
        let now = Instant::now();
        let mut c = Cover::new(Presentation::Frames, HOLD);
        c.bind(Presentation::Frames, 7);
        assert!(!c.update(now, false));
        c.commit(1, now);
        c.content_frame(7, 1);
        assert!(!c.update(now, false), "a frame without the paint");
        c.first_paint(1, 1, now);
        assert!(c.update(now, false));
        c.commit(2, now);
        assert!(c.covered());
        // A paint of the document before: nothing.
        c.first_paint(1, 2, now);
        c.content_frame(7, 1);
        assert!(!c.update(now, false));
        c.first_paint(2, 2, now);
        assert!(!c.update(now, true), "a panel keeps it covered");
        c.content_frame(7, 2);
        assert!(c.update(now, false));
    }

    #[test]
    fn a_paint_before_its_commit_counts_when_the_commit_applies() {
        let now = Instant::now();
        let mut c = Cover::new(Presentation::Frames, HOLD);
        c.bind(Presentation::Frames, 7);
        c.commit(1, now);
        c.first_paint(3, 1, now);
        c.content_frame(7, 3);
        c.commit(2, now);
        assert!(!c.update(now, false), "held for 3, not 2");
        c.commit(3, now);
        assert!(c.update(now, false));
    }

    #[test]
    fn the_remote_layer_lifts_one_hold_after_the_paint_and_a_recovery_never_lifts() {
        let now = Instant::now();
        let mut c = Cover::new(Presentation::RemoteLayer, HOLD);
        c.bind(Presentation::RemoteLayer, 7);
        c.commit(1, now);
        c.first_paint(1, 1, now);
        assert!(!c.update(now, false));
        assert!(c.update(now + HOLD, false));
        c.recover();
        assert!(c.covered());
        assert!(!c.update(now + HOLD * 10, false));
    }

    #[test]
    fn a_paint_before_the_commit_ack_gets_its_hold_again_from_the_ack() {
        let now = Instant::now();
        let mut c = Cover::new(Presentation::RemoteLayer, HOLD);
        c.bind(Presentation::RemoteLayer, 7);
        c.commit(1, now);
        // The host painted before it was acknowledged; the ack goes out a hold later.
        c.first_paint(1, 1, now);
        c.acked(now + HOLD);
        assert!(!c.update(now + HOLD, false), "lifted at the ack: the host could not have shown it yet");
        assert!(!c.update(now + HOLD + HOLD / 2, false));
        assert!(c.update(now + HOLD * 2, false));
    }

    #[test]
    fn a_frame_of_another_binding_never_counts() {
        let now = Instant::now();
        let mut c = Cover::new(Presentation::Frames, HOLD);
        c.bind(Presentation::Frames, 7);
        c.commit(1, now);
        c.first_paint(1, 1, now);
        // The tab moved to a new host (target 8); the old binding's frame of its 1 arrives.
        c.unbind();
        c.content_frame(7, 1);
        c.content_frame(0, 1);
        c.bind(Presentation::Frames, 8);
        c.content_frame(7, 1);
        c.commit(1, now);
        c.first_paint(1, 1, now);
        assert!(!c.update(now, false), "a frame of target 7 lifted target 8's cover");
        c.content_frame(8, 1);
        assert!(c.update(now, false));
    }
}
