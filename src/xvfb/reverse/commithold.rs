//! When a shown window's content may be committed after a configure.
//!
//! A configure that resizes X changes the surface's frame and size before X
//! has done the resize and before the client has drawn at the new size: a
//! commit then would carry a rectangle that is neither the old nor the new
//! one, or the black of a pixmap area the client has not drawn yet. So such a
//! configure (and the client's own resize, and a state configure before the
//! window's first frame) holds the next content commit until X has the size
//! asked for *and* the client has damaged the window since. A state change of
//! a shown window that leaves X at its size (a direct retile) asks the client
//! for nothing and holds nothing (`configure_states`, v_retile); before the
//! first frame such a configure, in the state the client asked for, keeps the
//! draw the client made at that size (v_firsthold). The hold is bounded (100
//! ms for a shown window; 250 ms for its first frame, which waits for the
//! client's first damage since the map), after which what there is is
//! committed: a client that never redraws cannot freeze its window.
//!
//! A window with a sync counter (`_NET_WM_SYNC_REQUEST`, `framesync`) whose
//! resize sent a request waits for the counter instead, as on GNOME's own
//! Xwayland: [`CommitHold::request`] holds the commit until the counter
//! answers and X has the size asked for, with no damage needed, bounded at
//! 1 s; the configure's own [`CommitHold::hold`] keeps that hold. Every other
//! resize (and a window without a counter, or without SYNC) keeps the bounded
//! damage wait.

use std::time::{Duration, Instant};

/// How long a shown window's commit waits after a configure that resizes X.
pub(super) const RESIZE_HOLD: Duration = Duration::from_millis(100);

/// How long a new window's first commit waits for its first damage.
pub(super) const FIRST_HOLD: Duration = Duration::from_millis(250);

/// How long a sync-counter request holds a resize (mutter's 1 s).
pub(super) const SYNC_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
struct Hold {
    since: Instant,
    /// The X size (border included) the configure asked for.
    target: (u16, u16),
    /// [`CommitHold::damage`] when the hold started: only a later damage
    /// counts as the client having drawn at the new size.
    seen: u64,
    limit: Duration,
    /// A `_NET_WM_SYNC_REQUEST` paces this resize: it ends at the counter's
    /// answer and X's target size, with no damage needed (bounded 1 s).
    requested: bool,
    /// The counter answered the request.
    answered: bool,
}

/// A shown window's bounded commit hold (`ux/commit-hold`).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CommitHold {
    hold: Option<Hold>,
    damage: u64,
    /// X's size (border included) since it was last set, the show's or a
    /// ConfigureNotify's, with [`CommitHold::damage`] then: a later damage
    /// is a draw at that size.
    sized: Option<((u16, u16), u64)>,
}

impl CommitHold {
    /// The client damaged the window (`DamageNotify`): it drew, at whatever
    /// size X has now.
    pub(super) fn damaged(&mut self) {
        self.damage = self.damage.wrapping_add(1);
    }

    /// Whether the client has drawn the window since it was shown (a
    /// `DamageNotify`, the map's exposure included).
    pub(super) fn drawn(&self) -> bool {
        self.damage != 0
    }

    /// X has `size` from now on (the show's size, or a ConfigureNotify's):
    /// a damage after this is a draw at it.
    pub(super) fn sized(&mut self, size: (u16, u16)) {
        if self.sized.is_none_or(|(s, _)| s != size) {
            self.sized = Some((size, self.damage));
        }
    }

    /// A configure that resizes a shown window's X window (or the client's
    /// own resize, or a state configure before the first frame): its content
    /// commits wait for `size` and a damage after this. `first`: the
    /// window's first frame (it waits for the map's first damage, up to
    /// [`FIRST_HOLD`]).
    pub(super) fn hold(&mut self, size: (u16, u16), now: Instant, first: bool) {
        // the resize's sync request holds it already: the counter's answer
        // ends that hold, with no damage needed
        if self.hold.is_some_and(|h| h.requested && h.target == size) {
            return;
        }
        self.hold = Some(Hold {
            since: now,
            target: size,
            seen: self.damage,
            limit: if first { FIRST_HOLD } else { RESIZE_HOLD },
            requested: false,
            answered: false,
        });
    }

    /// A configure before the window's first frame that leaves X at `size`
    /// and is in the state the client asked for (v_firsthold): the first
    /// frame waits for a draw at `size`, up to [`FIRST_HOLD`] from now, as
    /// [`CommitHold::hold`]'s does, but a draw the client made since X has
    /// had `size` counts. Such a configure asks the client for nothing, so
    /// no draw comes for it: with a fresh mark the draw the client made at
    /// its map was discarded, and the first frame waited the whole bound.
    pub(super) fn hold_first_drawn(&mut self, size: (u16, u16), now: Instant) {
        self.hold(size, now, true);
        if let (Some(h), Some((at, mark))) = (self.hold.as_mut(), self.sized)
            && !h.requested
            && at == size
        {
            h.seen = mark;
        }
    }

    /// A drag resize paced by a sync counter: X gets the target size and the
    /// frame is committed once the counter answers (no damage needed), but
    /// never after [`SYNC_TIMEOUT`].
    pub(super) fn request(&mut self, size: (u16, u16), now: Instant) {
        self.hold = Some(Hold {
            since: now,
            target: size,
            seen: self.damage,
            limit: SYNC_TIMEOUT,
            requested: true,
            answered: false,
        });
    }

    /// The sync counter answered the request: the next commit at the target
    /// size may go.
    pub(super) fn answered(&mut self) {
        if let Some(h) = self.hold.as_mut()
            && h.requested
        {
            h.answered = true;
        }
    }

    /// X did the size the configure asked for: a hold already waiting for it
    /// keeps its damage mark (the damage may have come before the notify);
    /// a new one (the client's own resize) waits for a damage after it.
    pub(super) fn x_configured(&mut self, size: (u16, u16), now: Instant, first: bool) {
        self.sized(size);
        if self.hold.is_some_and(|h| h.target == size) {
            return;
        }
        self.hold(size, now, first);
    }

    /// The window's first frame was painted by another path (tests, or a
    /// frame that no longer waits).
    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.hold = None;
    }

    /// Whether a content commit of a window now `size` X pixels must wait.
    /// Clears the hold once it is over: the caller then commits what there
    /// is (the size matches and the client drew, or the bound passed).
    pub(super) fn blocked(&mut self, now: Instant, size: (u16, u16)) -> bool {
        let Some(h) = self.hold else {
            return false;
        };
        if now.saturating_duration_since(h.since) >= h.limit {
            self.hold = None;
            return false;
        }
        if h.requested {
            if h.answered && h.target == size {
                self.hold = None;
                return false;
            }
            return true;
        }
        if h.target == size && self.damage != h.seen {
            self.hold = None;
            return false;
        }
        true
    }

    /// Whether a hold is in force (read only: [`CommitHold::blocked`] is
    /// what ends one). A bare commit of the surface meanwhile would apply the
    /// held configure before the client drew it.
    pub(super) fn holding(&self) -> bool {
        self.hold.is_some()
    }

    /// Until when a hold waits for X to have another size than `size`, the one
    /// it has: a window's frame may be made for that size already. For a
    /// commit that needs no draw of the client's, the invisible first commit
    /// of a window its counter freezes (`frame::commit_blank`). The time may
    /// have passed: nothing ends a hold while the window is frozen, as
    /// [`CommitHold::blocked`] is not asked then.
    pub(super) fn sized_by(&self, size: (u16, u16)) -> Option<Instant> {
        self.hold
            .filter(|h| h.target != size)
            .map(|h| h.since + h.limit)
    }

    /// How long until the hold gives up (for the main loop's poll timeout).
    pub(super) fn remaining(&self, now: Instant) -> Option<Duration> {
        let h = self.hold?;
        Some(
            h.limit
                .saturating_sub(now.saturating_duration_since(h.since)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed origin: the tests' bounds are exact, whatever the time
    /// between two calls.
    fn at(ms: u64) -> Instant {
        static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *BASE.get_or_init(Instant::now) + Duration::from_millis(ms)
    }

    #[test]
    fn a_configure_waits_for_the_size_and_a_damage_since() {
        let t0 = at(0);
        let mut h = CommitHold::default();
        h.hold((300, 200), t0, false);
        assert!(h.blocked(at(10), (200, 100)), "X still has the old size");
        h.damaged();
        assert!(
            h.blocked(at(20), (200, 100)),
            "a damage at the old size does not release the new size"
        );
        assert!(!h.blocked(at(30), (300, 200)), "the size and a damage");
        assert!(!h.blocked(at(40), (300, 200)), "the hold is over");
    }

    #[test]
    fn a_damage_before_the_configure_does_not_count() {
        let t0 = at(0);
        let mut h = CommitHold::default();
        h.damaged();
        h.hold((300, 200), t0, false);
        assert!(
            h.blocked(at(10), (300, 200)),
            "no damage since the configure"
        );
        h.damaged();
        assert!(!h.blocked(at(20), (300, 200)));
    }

    #[test]
    fn the_hold_gives_up_after_a_hundred_milliseconds() {
        let t0 = at(0);
        let mut h = CommitHold::default();
        h.hold((300, 200), t0, false);
        assert!(h.blocked(at(99), (200, 100)), "before the bound");
        assert!(
            !h.blocked(at(100), (200, 100)),
            "the bound passes: commit what there is, even the old size"
        );
    }

    #[test]
    fn a_sync_request_waits_for_the_answer_and_the_target_within_a_second() {
        let t0 = at(0);
        let mut h = CommitHold::default();
        h.request((300, 200), t0);
        assert!(h.blocked(at(10), (300, 200)), "not answered yet");
        h.answered();
        assert!(
            h.blocked(at(20), (200, 100)),
            "answered, but X is not at the target size"
        );
        assert!(!h.blocked(at(30), (300, 200)), "the answer and the size");
        h.request((300, 200), t0);
        assert!(h.blocked(at(999), (200, 100)), "before the 1 s bound");
        assert!(!h.blocked(at(1000), (200, 100)), "the 1 s bound thaws");
    }

    #[test]
    fn the_configures_own_hold_keeps_its_sync_request_hold() {
        // configure_size starts the request hold, configure_states then asks
        // for its hold of the same size: the counter's answer still ends it
        let t0 = at(0);
        let mut h = CommitHold::default();
        h.request((300, 200), t0);
        h.hold((300, 200), at(1), false);
        h.answered();
        assert!(
            !h.blocked(at(2), (300, 200)),
            "the answer, no damage needed"
        );
        // a hold of another size is the damage wait
        h.request((300, 200), t0);
        h.hold((400, 300), at(1), false);
        h.answered();
        assert!(h.blocked(at(2), (400, 300)), "no damage at 400x300 yet");
    }

    #[test]
    fn a_first_frame_waits_up_to_two_hundred_and_fifty_milliseconds() {
        let t0 = at(0);
        let mut h = CommitHold::default();
        h.hold((300, 200), t0, true);
        assert!(h.blocked(at(249), (300, 200)), "no damage yet");
        assert!(!h.blocked(at(250), (300, 200)), "the first frame is due");
    }

    #[test]
    fn a_first_frame_configure_at_the_size_x_keeps_counts_the_draw_since_that_size() {
        // v_firsthold: the map's hold, the client's draw, then a state
        // configure that keeps X's size: the draw counts (no draw comes for
        // it), where a fresh hold waits for another one
        let t0 = at(0);
        let mut h = CommitHold::default();
        h.hold((300, 200), t0, true);
        h.sized((300, 200));
        h.damaged();
        let mut fresh = h;
        fresh.hold((300, 200), at(5), true);
        assert!(fresh.blocked(at(6), (300, 200)), "a fresh mark waits");
        h.hold_first_drawn((300, 200), at(5));
        assert!(
            !h.blocked(at(6), (300, 200)),
            "the draw at that size counts"
        );
        // a draw before X got the size does not count
        let mut h = CommitHold::default();
        h.hold((300, 200), t0, true);
        h.sized((300, 200));
        h.damaged();
        h.x_configured((400, 300), at(2), true);
        h.hold_first_drawn((400, 300), at(5));
        assert!(h.blocked(at(6), (400, 300)), "drawn at the old size only");
        h.damaged();
        assert!(!h.blocked(at(7), (400, 300)), "a draw at the new size");
        assert!(!h.blocked(at(8), (300, 200)), "the hold is over");
        // X resized away and back before the first frame: a draw made at the
        // other size is not one at this size (its layout may differ)
        let mut h = CommitHold::default();
        h.hold((300, 200), t0, true);
        h.sized((300, 200));
        h.damaged();
        h.x_configured((300, 600), at(2), true);
        h.damaged();
        h.x_configured((300, 200), at(3), true);
        h.hold_first_drawn((300, 200), at(5));
        assert!(
            h.blocked(at(6), (300, 200)),
            "no draw since X has this size again"
        );
    }

    #[test]
    fn a_commit_without_a_draw_waits_for_the_size_alone_and_not_past_the_bound() {
        let mut h = CommitHold::default();
        assert_eq!(h.sized_by((200, 100)), None, "no hold");
        h.hold((300, 200), at(0), false);
        assert_eq!(h.sized_by((200, 100)), Some(at(100)));
        assert_eq!(h.sized_by((300, 200)), None, "X has it: no draw needed");
        assert!(h.holding(), "and the hold is the content's still");
        h.x_configured((400, 300), at(50), false);
        assert_eq!(h.sized_by((400, 300)), None, "another size came instead");
    }

    #[test]
    fn x_answering_the_size_keeps_a_damage_already_seen() {
        let t0 = at(0);
        let mut h = CommitHold::default();
        h.hold((300, 200), t0, false);
        h.damaged();
        h.x_configured((300, 200), at(5), false);
        assert!(
            !h.blocked(at(10), (300, 200)),
            "the damage since the configure counts"
        );
    }
}
