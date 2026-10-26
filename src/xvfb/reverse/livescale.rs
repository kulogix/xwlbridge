//! A shown surface across a live change of S (the desktop's scale).
//!
//! X pixels are logical pixels x S. When S changes under a shown window, its
//! X window keeps its X size (Xwayland's model: the size is the client's; a
//! toolkit that follows the new XSETTINGS resizes itself) and its surface is
//! committed again at once: the same X-pixel buffer with the viewport
//! destination and window geometry at X / S (and, for a window the bridge
//! frames, the frame at the new S). That is the surface a window opened at
//! that scale gets.
//!
//! Until the compositor has taken that commit, what it says about the
//! surface is still in terms of the state before it: a configure repeats the
//! old window geometry (the compositor repeats the current size on every
//! configure, and mutter sends one for the windows a layout change moved),
//! and pointer, touch and tablet positions are relative to the old logical
//! size. Read at the new S, the repeated size would resize the X window by
//! the scale change (a 400x300 window to 800x600 at 1 -> 2) and the
//! positions would land up to S times off. The same holds for a resize the
//! client makes itself right then (GTK does as soon as XSETTINGS' scale
//! changes): a configure repeating the size before it would undo it. So
//! every commit that changes the window geometry or S is fenced with a
//! `wl_display.sync` right after it: the compositor handles one client's
//! requests in order, so an event that comes before the fence's answer may
//! be about an older state, and none after it is. Until then:
//! - a configure whose size is the window geometry of the last commit, or of
//!   a state the compositor may still have, only repeats it: no size the
//!   compositor asks for (`repeats`);
//! - surface-local positions are taken at the S of the oldest state the
//!   compositor may still have (`input_scale`).

/// At most this many states the compositor may still have (a few commits
/// within one round trip); past it the oldest go.
const MAX_OPEN: usize = 8;

/// One shown surface's scale as committed and as the compositor has it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurfaceScale {
    /// The S of the last commit (0: nothing committed yet).
    committed: u32,
    /// The window geometry size (logical) of the last commit.
    geometry: (i32, i32),
    /// The fence sent after the latest commit of a new S or geometry.
    fence: u32,
    /// States the compositor may still have, oldest first: (the fence
    /// that retires it, its S, its window geometry size).
    open: Vec<(u32, u32, (i32, i32))>,
}

impl SurfaceScale {
    /// A commit at S `scale` with window geometry size `geometry` (logical):
    /// `Some(fence)` when its S or geometry differs from the last commit's,
    /// and the caller sends `wl_display.sync` with that fence right after it
    /// (one per resize or S change, none per frame).
    pub fn commit(&mut self, scale: u32, geometry: (i32, i32)) -> Option<u32> {
        let scale = scale.max(1);
        let changed = self.committed != 0 && (self.committed != scale || self.geometry != geometry);
        let out = if changed {
            self.fence = self.fence.wrapping_add(1);
            if self.open.len() >= MAX_OPEN {
                self.open.remove(0);
            }
            // the state this commit replaces, retired by its fence
            self.open.push((self.fence, self.committed, self.geometry));
            Some(self.fence)
        } else {
            None
        };
        self.committed = scale;
        self.geometry = geometry;
        out
    }

    /// The compositor answered fence `fence`: it has the commit the fence
    /// followed, and every state before it is gone.
    pub fn fenced(&mut self, fence: u32) {
        self.open
            .retain(|&(f, ..)| (f.wrapping_sub(fence) as i32) > 0);
    }

    /// Whether the compositor may still have a state from before the last
    /// fenced commit.
    #[cfg(test)]
    pub fn changing(&self) -> bool {
        !self.open.is_empty()
    }

    /// The S that surface-local positions on this surface are in: the
    /// oldest state's the compositor may still have, else the committed one
    /// (`current` before anything is committed).
    pub fn input_scale(&self, current: u32) -> u32 {
        match (self.open.first(), self.committed) {
            (Some(&(_, s, _)), _) => s,
            (None, 0) => current.max(1),
            (None, s) => s,
        }
    }

    /// Whether a configure of size `w` x `h` (logical) only repeats a window
    /// geometry this surface committed: the last one, or one from before an
    /// S change that the compositor may still have. That is no size the
    /// compositor asks for (it repeats the current size on every
    /// configure), so the X window keeps the size it has: taken as a
    /// request, a repeat undid a client's own resize the compositor had not
    /// seen yet (GTK resizes itself when XSETTINGS' scale changes), and a
    /// repeat of the old S's geometry resized the X window by the scale
    /// change. A configure with any other size is the compositor's.
    pub fn repeats(&self, w: i32, h: i32) -> bool {
        self.committed != 0
            && ((w, h) == self.geometry || self.open.iter().any(|&(_, _, g)| g == (w, h)))
    }

    /// The S of the last commit (0: none yet).
    pub fn committed(&self) -> u32 {
        self.committed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_need_no_fence_and_a_resize_one() {
        let mut s = SurfaceScale::default();
        assert_eq!(s.commit(1, (400, 300)), None, "the first commit");
        assert_eq!(
            s.commit(1, (400, 300)),
            None,
            "a frame: same S, same geometry"
        );
        assert!(!s.changing());
        assert!(s.repeats(400, 300), "the current geometry: a repeat");
        // the client resized itself: until the compositor has the commit, a
        // configure of the old size repeats it (taking it undid the resize)
        let f = s.commit(1, (500, 300)).expect("a new geometry: fenced");
        assert!(s.repeats(400, 300));
        assert!(s.repeats(500, 300));
        assert_eq!(s.input_scale(1), 1);
        s.fenced(f);
        assert!(!s.changing());
        assert!(
            !s.repeats(400, 300),
            "once it has it, an older size is the compositor's"
        );
        assert_eq!(s.committed(), 1);
    }

    #[test]
    fn a_client_resize_right_after_an_s_change_keeps_both_old_geometries() {
        // GTK at 1 -> 2: 312x252 at S = 1, the same X window at S = 2
        // (156x126), then GTK's own resize to twice the X size (312x252)
        let mut s = SurfaceScale::default();
        s.commit(1, (312, 252));
        let f1 = s.commit(2, (156, 126)).unwrap();
        let f2 = s.commit(2, (312, 252)).unwrap();
        // mutter's configure of the layout change carries 156x126 or 312x252:
        // neither is a size it asks for
        assert!(
            s.repeats(156, 126),
            "would shrink the X window to half GTK's size"
        );
        assert!(s.repeats(312, 252));
        assert_eq!(
            s.input_scale(2),
            1,
            "the oldest state it may have is at S = 1"
        );
        s.fenced(f1);
        assert_eq!(s.input_scale(2), 2);
        assert!(s.repeats(156, 126), "the second commit is not answered yet");
        s.fenced(f2);
        assert!(!s.repeats(156, 126));
    }

    #[test]
    fn an_s_change_is_fenced_and_the_old_geometry_is_a_repeat_until_then() {
        // a 400x300 X window at S = 1, then S = 2: geometry 200x150
        let mut s = SurfaceScale::default();
        s.commit(1, (400, 300));
        let f = s.commit(2, (200, 150)).expect("a new S: fenced");
        assert!(s.changing());
        // what the compositor says before the fence is about 400x300 at 1
        assert!(
            s.repeats(400, 300),
            "the old size, repeated: not a resize to 800x600"
        );
        assert!(s.repeats(200, 150), "the new one is the current geometry");
        assert!(!s.repeats(640, 480), "another size is the compositor's own");
        assert_eq!(
            s.input_scale(2),
            1,
            "positions are still on the 400x300 surface"
        );
        s.fenced(f);
        assert!(!s.changing());
        assert!(
            !s.repeats(400, 300),
            "after the fence 400x300 is a real request"
        );
        assert!(s.repeats(200, 150));
        assert_eq!(s.input_scale(2), 2);
    }

    #[test]
    fn two_s_changes_within_one_round_trip_keep_both_old_states() {
        let mut s = SurfaceScale::default();
        s.commit(1, (400, 300));
        let f1 = s.commit(2, (200, 150)).unwrap();
        let f2 = s.commit(1, (400, 300)).unwrap();
        // the compositor has 400x300@1 or 200x150@2 (or the new 400x300@1)
        assert!(s.repeats(200, 150));
        assert!(s.repeats(400, 300), "the current geometry again");
        assert_eq!(s.input_scale(1), 1, "the oldest it may have");
        s.fenced(f1);
        assert!(s.changing(), "the second change is not answered yet");
        assert!(s.repeats(200, 150));
        assert_eq!(s.input_scale(1), 2);
        s.fenced(f2);
        assert!(!s.changing());
        assert_eq!(s.input_scale(1), 1);
    }

    #[test]
    fn a_late_or_unknown_fence_retires_only_what_it_follows() {
        let mut s = SurfaceScale::default();
        s.commit(2, (300, 200));
        let f = s.commit(1, (600, 400)).unwrap();
        s.fenced(f.wrapping_sub(1));
        assert!(s.changing(), "an older fence");
        s.fenced(f);
        assert!(!s.changing());
        // bounded
        for i in 0..20 {
            s.commit(1 + i % 2, (100 + i as i32, 100));
        }
        assert!(s.open.len() <= MAX_OPEN);
    }

    #[test]
    fn before_any_commit_positions_are_taken_at_the_current_s() {
        let s = SurfaceScale::default();
        assert_eq!(s.input_scale(2), 2);
        assert_eq!(s.input_scale(0), 1);
        assert!(
            !s.repeats(0, 0),
            "nothing committed: every configure is the compositor's"
        );
    }
}
