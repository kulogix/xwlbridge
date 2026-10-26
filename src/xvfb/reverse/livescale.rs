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
//!   compositor asks for (`repeats`). That holds only while the bridge has
//!   taken no configure as the compositor's request since that state was
//!   committed: once the compositor asked for another size, a configure of
//!   the old one is a request again (a maximise and its restore within a
//!   frame: the restore asks for the geometry from before the maximise,
//!   which the bridge still has committed while X is being resized);
//! - surface-local positions are taken at the S of the oldest state the
//!   compositor may still have (`input_scale`, `local_to_logical`).

/// At most this many states the compositor may still have (a few commits
/// within one round trip); past it the oldest go.
const MAX_OPEN: usize = 8;

/// A state the compositor may still have (`SurfaceScale::open`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Open {
    /// The fence that retires it: sent after the commit that replaced it.
    fence: u32,
    /// Its S.
    scale: u32,
    /// Its window geometry size (logical).
    geometry: (i32, i32),
    /// `SurfaceScale::requests` when it was committed.
    since: u32,
}

/// One shown surface's scale as committed and as the compositor has it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurfaceScale {
    /// Which showing of a window this is (a window unmapped and shown again
    /// gets a new one): a fence sent for the one before retires nothing here.
    generation: u32,
    /// The S of the last commit (0: nothing committed yet).
    committed: u32,
    /// The window geometry size (logical) of the last commit.
    geometry: (i32, i32),
    /// How many configures were taken as the compositor's request
    /// (`requested`; wrapping).
    requests: u32,
    /// `requests` when the last commit's state (its S and geometry) was
    /// first committed. Frames of the same state do not move it.
    since: u32,
    /// The fence sent after the latest commit of a new S or geometry.
    fence: u32,
    /// States the compositor may still have, oldest first.
    open: Vec<Open>,
}

impl SurfaceScale {
    /// The scale state of showing `generation` of a window (each showing
    /// gets its own number).
    pub fn new(generation: u32) -> SurfaceScale {
        SurfaceScale {
            generation,
            ..SurfaceScale::default()
        }
    }

    /// The showing this state belongs to (what a fence carries).
    pub fn generation(&self) -> u32 {
        self.generation
    }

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
            self.open.push(Open {
                fence: self.fence,
                scale: self.committed,
                geometry: self.geometry,
                since: self.since,
            });
            Some(self.fence)
        } else {
            None
        };
        if changed || self.committed == 0 {
            self.since = self.requests;
        }
        self.committed = scale;
        self.geometry = geometry;
        out
    }

    /// The compositor answered fence `fence` of showing `generation`: it has
    /// the commit the fence followed, and every state before it is gone. A
    /// fence of another showing (the window was unmapped and shown again
    /// within a round trip) retires nothing.
    pub fn fenced(&mut self, generation: u32, fence: u32) {
        if generation != self.generation {
            return;
        }
        self.open
            .retain(|o| (o.fence.wrapping_sub(fence) as i32) > 0);
    }

    /// A configure of size `w` x `h` (logical) was taken as the compositor's
    /// request (it was no repeat, and it has a size): from now on no state
    /// committed before it is repeated by a configure (`repeats`), except
    /// the committed one when that is the size asked for (a restore within
    /// the frame of its maximise: X keeps that size, and the compositor's
    /// next configures of it repeat it, so they do not undo a resize the
    /// client then makes itself).
    pub fn requested(&mut self, w: i32, h: i32) {
        self.requests = self.requests.wrapping_add(1);
        if self.committed != 0 && (w, h) == self.geometry {
            self.since = self.requests;
        }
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
            (Some(o), _) => o.scale,
            (None, 0) => current.max(1),
            (None, s) => s,
        }
    }

    /// The logical desktop-local position of surface-local `local` on a
    /// surface with a viewport (its buffer is X pixels, its destination
    /// logical) whose X window is at `origin` (X pixels), at S `current`:
    /// the X origin / S plus `local` in the units of the S the compositor
    /// measured it at (`input_scale`): X = origin + local x that S.
    pub fn local_to_logical(
        &self,
        origin: (i16, i16),
        local: (f64, f64),
        current: u32,
    ) -> (f64, f64) {
        let scale = f64::from(current.max(1));
        let k = f64::from(self.input_scale(current)) / scale;
        (
            f64::from(origin.0) / scale + local.0 * k,
            f64::from(origin.1) / scale + local.1 * k,
        )
    }

    /// Whether a configure of size `w` x `h` (logical) only repeats a window
    /// geometry this surface committed: the last one, or one from before an
    /// S change or resize that the compositor may still have, and in either
    /// case with no configure taken as a request since it was committed.
    /// Such a configure is no size the compositor asks for (it repeats the
    /// current size on every configure), so the X window keeps the size it
    /// has: taken as a request, a repeat undid a client's own resize the
    /// compositor had not seen yet (GTK resizes itself when XSETTINGS'
    /// scale changes), and a repeat of the old S's geometry resized the X
    /// window by the scale change. A configure with any other size, or one
    /// that comes after the compositor asked for another size, is the
    /// compositor's (a restore right after a maximise asks for the size
    /// from before it).
    pub fn repeats(&self, w: i32, h: i32) -> bool {
        self.committed != 0
            && (((w, h) == self.geometry && self.since == self.requests)
                || self
                    .open
                    .iter()
                    .any(|o| o.geometry == (w, h) && o.since == self.requests))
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
        let mut s = SurfaceScale::new(1);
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
        s.fenced(1, f);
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
        let mut s = SurfaceScale::new(1);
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
        s.fenced(1, f1);
        assert_eq!(s.input_scale(2), 2);
        assert!(s.repeats(156, 126), "the second commit is not answered yet");
        s.fenced(1, f2);
        assert!(!s.repeats(156, 126));
    }

    #[test]
    fn an_s_change_is_fenced_and_the_old_geometry_is_a_repeat_until_then() {
        // a 400x300 X window at S = 1, then S = 2: geometry 200x150
        let mut s = SurfaceScale::new(1);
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
        s.fenced(1, f);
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
        let mut s = SurfaceScale::new(1);
        s.commit(1, (400, 300));
        let f1 = s.commit(2, (200, 150)).unwrap();
        let f2 = s.commit(1, (400, 300)).unwrap();
        // the compositor has 400x300@1 or 200x150@2 (or the new 400x300@1)
        assert!(s.repeats(200, 150));
        assert!(s.repeats(400, 300), "the current geometry again");
        assert_eq!(s.input_scale(1), 1, "the oldest it may have");
        s.fenced(1, f1);
        assert!(s.changing(), "the second change is not answered yet");
        assert!(s.repeats(200, 150));
        assert_eq!(s.input_scale(1), 2);
        s.fenced(1, f2);
        assert!(!s.changing());
        assert_eq!(s.input_scale(1), 1);
    }

    #[test]
    fn a_late_or_unknown_fence_retires_only_what_it_follows() {
        let mut s = SurfaceScale::new(1);
        s.commit(2, (300, 200));
        let f = s.commit(1, (600, 400)).unwrap();
        s.fenced(1, f.wrapping_sub(1));
        assert!(s.changing(), "an older fence");
        s.fenced(1, f);
        assert!(!s.changing());
        // bounded
        for i in 0..20 {
            s.commit(1 + i % 2, (100 + i as i32, 100));
        }
        assert!(s.open.len() <= MAX_OPEN);
    }

    #[test]
    fn a_fence_of_the_window_shown_before_retires_nothing() {
        // shown, fenced, unmapped and shown again within a round trip: the
        // new showing's fences restart at 1, as the old one's did
        let mut old = SurfaceScale::new(4);
        old.commit(1, (400, 300));
        let stale = old.commit(2, (200, 150)).unwrap();
        let mut s = SurfaceScale::new(5);
        s.commit(1, (400, 300));
        let f = s.commit(2, (200, 150)).unwrap();
        assert_eq!(stale, f, "the same fence number");
        s.fenced(old.generation(), stale);
        assert!(s.changing(), "the old showing's answer");
        assert!(s.repeats(400, 300));
        assert_eq!(s.input_scale(2), 1);
        s.fenced(s.generation(), f);
        assert!(!s.changing());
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

    #[test]
    fn a_restore_right_after_a_maximise_is_the_compositors_request() {
        // a 400x300 window at S = 1 asks to be maximised and, within a frame,
        // to be restored: the compositor asks for 1280x688, then for 400x300
        let mut s = SurfaceScale::new(1);
        s.commit(1, (400, 300));
        assert!(!s.repeats(1280, 688), "the maximise: another size");
        s.requested(1280, 688);
        assert!(
            !s.repeats(400, 300),
            "the restore, before X has the maximised size: a request"
        );
        // frames of the old size while X is resized change nothing
        assert_eq!(s.commit(1, (400, 300)), None);
        assert!(!s.repeats(400, 300), "a frame of it is not a new state");
        // X got the maximised size and the bridge committed it: the
        // compositor may still have 400x300, but it asked past it
        let f = s.commit(1, (1280, 688)).expect("a new geometry: fenced");
        assert!(s.changing());
        assert!(
            !s.repeats(400, 300),
            "inside the fence: the state before the request"
        );
        assert!(
            s.repeats(1280, 688),
            "the requested geometry, committed: repeated from now on"
        );
        s.fenced(1, f);
        assert!(!s.repeats(400, 300));
        assert!(s.repeats(1280, 688));
    }

    #[test]
    fn a_request_for_the_committed_geometry_makes_it_current_again() {
        // a maximise and its restore in one dispatch: X never leaves 400x300
        let mut s = SurfaceScale::new(1);
        s.commit(1, (400, 300));
        s.requested(1280, 688);
        assert!(!s.repeats(400, 300), "the restore: a request");
        s.requested(400, 300);
        assert!(
            s.repeats(400, 300),
            "what the compositor asked for last and the bridge shows: repeated"
        );
        // the client resizes itself next: GNOME's repeat does not undo it
        s.commit(1, (420, 300)).unwrap();
        assert!(s.repeats(400, 300));
        // the restore in a later dispatch, X on its way back: the maximised
        // size is committed in between, then the restored one
        let mut s = SurfaceScale::new(1);
        s.commit(1, (400, 300));
        s.requested(1280, 688);
        s.requested(400, 300);
        s.commit(1, (1280, 688)).unwrap();
        assert!(s.repeats(400, 300), "the compositor's last request");
        assert!(
            s.repeats(1280, 688),
            "committed after it, as GNOME may repeat it"
        );
        s.commit(1, (400, 300)).unwrap();
        assert!(s.repeats(400, 300));
    }

    #[test]
    fn a_request_inside_an_s_fence_ends_the_old_states_repeats() {
        let mut s = SurfaceScale::new(1);
        s.commit(1, (400, 300));
        let f = s.commit(2, (200, 150)).unwrap();
        assert!(s.repeats(400, 300) && s.repeats(200, 150));
        // the compositor asks for a size of its own before the fence answers
        assert!(!s.repeats(320, 240));
        s.requested(320, 240);
        assert!(
            !s.repeats(400, 300),
            "the S = 1 state predates the request: 400x300 is asked for"
        );
        assert!(
            !s.repeats(200, 150),
            "so does the committed one (an interactive resize back to it)"
        );
        assert_eq!(s.input_scale(2), 1, "positions are still fenced");
        // X has the requested size: its commit is repeated again
        s.commit(2, (320, 240)).unwrap();
        assert!(s.repeats(320, 240));
        assert!(!s.repeats(200, 150), "open, but from before the request");
        s.fenced(1, f);
        assert_eq!(s.input_scale(2), 2);
    }

    #[test]
    fn a_client_resize_after_a_request_still_keeps_the_requested_geometry() {
        // the requested size committed, then the client's own resize: a
        // configure of the requested size only repeats it (no request since)
        let mut s = SurfaceScale::new(1);
        s.commit(1, (400, 300));
        s.requested(500, 300);
        s.commit(1, (500, 300)).unwrap();
        s.commit(1, (520, 300)).unwrap();
        assert!(
            s.repeats(500, 300),
            "would undo the client's own resize to 520"
        );
        assert!(s.repeats(520, 300));
        assert!(!s.repeats(400, 300), "from before the request");
    }

    #[test]
    fn positions_map_at_the_s_the_compositor_measured_them_at() {
        // a 400x300 X window at X (100, 50), S 1 -> 2: until the fence, a
        // position is on the old 400x300 logical surface (local = X pixels)
        let mut s = SurfaceScale::new(1);
        assert_eq!(
            s.local_to_logical((100, 50), (10.0, 20.0), 2),
            (60.0, 45.0),
            "nothing committed: the current S"
        );
        s.commit(1, (400, 300));
        assert_eq!(
            s.local_to_logical((100, 50), (10.0, 20.0), 1),
            (110.0, 70.0)
        );
        let f = s.commit(2, (200, 150)).unwrap();
        // X = 2 x logical: (110, 70) = origin + local x 1
        assert_eq!(s.local_to_logical((100, 50), (10.0, 20.0), 2), (55.0, 35.0));
        s.fenced(1, f);
        // (120, 90) = origin + local x 2
        assert_eq!(s.local_to_logical((100, 50), (10.0, 20.0), 2), (60.0, 45.0));
    }
}
