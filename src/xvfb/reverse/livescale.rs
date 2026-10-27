//! A shown surface across a live change of S (the desktop's scale), and what
//! the compositor's configures of it ask for.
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
//! every commit that changes the window geometry or S, and every commit that
//! answers a configure, is fenced with a `wl_display.sync` right after it:
//! the compositor handles one client's requests in order, so an event that
//! comes before the fence's answer may be about an older state, and none
//! after it is.
//!
//! What a configure's size is, as mutter makes it (meta-window-wayland.c,
//! meta-wayland-window-configuration.c; `configure`):
//! - **a copy of the configure before it** while that one is not answered:
//!   a state-change configure (focus, suspension, the end of a resize grab)
//!   copies the last configure mutter sent until the client has acked it and
//!   committed (`surface_state_changed`); mutter itself compares a new size
//!   with that last configure's while one is unacked, not with the window's
//!   (`meta_window_wayland_is_resize`). Such a configure asks for nothing the
//!   one before it did not ([`Configure::Copy`]): a restore and the focus
//!   change after it carry the same size, and the second must not undo the
//!   first;
//! - **an echo of the window's own size** (its frame rectangle, which is the
//!   window geometry of the last commit mutter has): a state-change configure
//!   once the last configure is answered, and the configure of a move or a
//!   layout change of a window mutter does not resize. That is a window
//!   geometry this surface committed, the last one or one the compositor may
//!   still have ([`Configure::Repeat`], `repeats`); taken as a request it
//!   undid the client's own resize, or resized the window by an S change.
//!   Only a geometry committed after the last request was answered can be
//!   that frame rectangle: while a request is not answered mutter copies it,
//!   and once it is answered the frame rectangle is the answer's geometry or
//!   a later one;
//! - otherwise **a size mutter asks for** ([`Configure::Request`]: a
//!   maximise, a restore to the size from before it, a desktop resize).
//!
//! The bridge answers a configure with the commit that has the X window's
//! answer to it (reverse.rs, `configack.rs`), so "answered" here is mutter's
//! own: the configure is acked in the same commit as the window geometry X
//! has after the request.
//!
//! Surface-local positions are taken at the S of the oldest state the
//! compositor may still have (`input_scale`, `local_to_logical`).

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

/// What a toplevel configure asks of the X window (`SurfaceScale::configure`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Configure {
    /// No size (0 x 0): the client chooses.
    NoSize,
    /// The size of the configure before it, which mutter may not have had
    /// answered when it sent this one: a copy of it, nothing new.
    Copy,
    /// A window geometry the compositor may have as the window's size: an
    /// echo of it. The X window keeps the size it has.
    Repeat,
    /// A size the compositor asks for.
    Request,
}

/// Where the answer to the last configure is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// Not committed yet: mutter has the configure unacked.
    Waiting,
    /// Committed, followed by this fence: mutter may not have it yet.
    Sent(u32),
    /// The fence came back: mutter has the answer.
    Seen,
}

/// The last configure of a surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Last {
    /// Its size (logical; 0 x 0: none).
    size: (i32, i32),
    answer: Answer,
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
    /// How many configures were requests (`Configure::Request`; wrapping).
    requests: u32,
    /// `requests` when the last commit's state (its S and geometry) was
    /// first committed, or when a commit of it answered a configure. Frames
    /// of the same state do not move it.
    since: u32,
    /// The fence sent after the latest commit of a new S or geometry, or of
    /// an answer to a configure.
    fence: u32,
    /// States the compositor may still have, oldest first.
    open: Vec<Open>,
    /// The last configure (None: none yet).
    last: Option<Last>,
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

    /// A commit at S `scale` with window geometry size `geometry` (logical);
    /// `answers`: it acks the last configure (the commit that has X's answer
    /// to it). `Some(fence)` when its S or geometry differs from the last
    /// commit's, or it answers a configure: the caller sends
    /// `wl_display.sync` with that fence right after it (one per resize, S
    /// change or configure, none per frame).
    pub fn commit(&mut self, scale: u32, geometry: (i32, i32), answers: bool) -> Option<u32> {
        let scale = scale.max(1);
        let changed = self.committed != 0 && (self.committed != scale || self.geometry != geometry);
        if changed || answers {
            self.fence = self.fence.wrapping_add(1);
        }
        if changed {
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
        }
        // once mutter has this answer, its frame rectangle is this
        // geometry: a configure of it echoes it, also after a request
        if changed || answers || self.committed == 0 {
            self.since = self.requests;
        }
        if answers && let Some(l) = self.last.as_mut() {
            l.answer = Answer::Sent(self.fence);
        }
        self.committed = scale;
        self.geometry = geometry;
        (changed || answers).then_some(self.fence)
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
        if let Some(l) = self.last.as_mut()
            && let Answer::Sent(f) = l.answer
            && (fence.wrapping_sub(f) as i32) >= 0
        {
            l.answer = Answer::Seen;
        }
    }

    /// A toplevel configure of size `w` x `h` (logical): what it asks of the
    /// X window (see the module's description). In order:
    /// - 0 x 0: `NoSize`;
    /// - the size of the configure before it, while mutter may not have had
    ///   that one answered: `Copy` (mutter's own rule: until a configure is
    ///   acked, the size it compares a new one with is that configure's,
    ///   `meta_window_wayland_is_resize`, and a state change copies it);
    /// - a window geometry the compositor may have as the window's size
    ///   (`repeats`): `Repeat`;
    /// - anything else: `Request`, after which no state committed before it
    ///   is echoed until a commit answers a configure.
    pub fn configure(&mut self, w: i32, h: i32) -> Configure {
        let copy = self
            .last
            .is_some_and(|l| l.size == (w, h) && l.answer != Answer::Seen);
        let out = if w <= 0 || h <= 0 {
            Configure::NoSize
        } else if copy {
            Configure::Copy
        } else if self.repeats(w, h) {
            Configure::Repeat
        } else {
            self.requests = self.requests.wrapping_add(1);
            Configure::Request
        };
        self.last = Some(Last {
            size: (w, h),
            answer: Answer::Waiting,
        });
        out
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

    /// Whether a configure of size `w` x `h` (logical) can be the
    /// compositor's echo of the window's own size: a window geometry this
    /// surface committed (the last one, or one from before an S change or
    /// resize that the compositor may still have) and committed or answered
    /// with no request since. Such a configure is no size the compositor
    /// asks for, so the X window keeps the size it has: taken as a request,
    /// an echo undid a client's own resize the compositor had not seen yet
    /// (GTK resizes itself when XSETTINGS' scale changes), and an echo of the
    /// old S's geometry resized the X window by the scale change. A geometry
    /// from before a request is asked for (a restore right after a maximise
    /// asks for the size from before it).
    fn repeats(&self, w: i32, h: i32) -> bool {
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
        assert_eq!(s.commit(1, (400, 300), false), None, "the first commit");
        assert_eq!(
            s.commit(1, (400, 300), false),
            None,
            "a frame: same S, same geometry"
        );
        assert!(!s.changing());
        assert!(s.repeats(400, 300), "the current geometry: a repeat");
        // the client resized itself: until the compositor has the commit, a
        // configure of the old size repeats it (taking it undid the resize)
        let f = s
            .commit(1, (500, 300), false)
            .expect("a new geometry: fenced");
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
        s.commit(1, (312, 252), false);
        let f1 = s.commit(2, (156, 126), false).unwrap();
        let f2 = s.commit(2, (312, 252), false).unwrap();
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
        s.commit(1, (400, 300), false);
        let f = s.commit(2, (200, 150), false).expect("a new S: fenced");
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
        s.commit(1, (400, 300), false);
        let f1 = s.commit(2, (200, 150), false).unwrap();
        let f2 = s.commit(1, (400, 300), false).unwrap();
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
        s.commit(2, (300, 200), false);
        let f = s.commit(1, (600, 400), false).unwrap();
        s.fenced(1, f.wrapping_sub(1));
        assert!(s.changing(), "an older fence");
        s.fenced(1, f);
        assert!(!s.changing());
        // bounded
        for i in 0..20 {
            s.commit(1 + i % 2, (100 + i as i32, 100), false);
        }
        assert!(s.open.len() <= MAX_OPEN);
    }

    #[test]
    fn a_fence_of_the_window_shown_before_retires_nothing() {
        // shown, fenced, unmapped and shown again within a round trip: the
        // new showing's fences restart at 1, as the old one's did
        let mut old = SurfaceScale::new(4);
        old.commit(1, (400, 300), false);
        let stale = old.commit(2, (200, 150), false).unwrap();
        let mut s = SurfaceScale::new(5);
        s.commit(1, (400, 300), false);
        let f = s.commit(2, (200, 150), false).unwrap();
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

    /// A 400x300 window at S = 1, shown, with GNOME's first configure of
    /// it answered and seen (fence 1).
    fn shown_400x300() -> SurfaceScale {
        let mut s = SurfaceScale::new(1);
        assert_eq!(s.commit(1, (400, 300), false), None, "the first frame");
        assert_eq!(s.configure(0, 0), Configure::NoSize, "the first configure");
        assert_eq!(s.commit(1, (400, 300), true), Some(1), "its answer");
        s.fenced(1, 1);
        assert_eq!(
            s.configure(400, 300),
            Configure::Repeat,
            "a focus change: the frame rectangle"
        );
        assert_eq!(s.commit(1, (400, 300), true), Some(2));
        s.fenced(1, 2);
        s
    }

    #[test]
    fn a_restore_right_after_a_maximise_is_the_compositors_request() {
        // the window asks to be maximised and, within a frame, to be
        // restored: GNOME asks for 1280x688, then for 400x300
        let mut s = shown_400x300();
        assert_eq!(s.configure(1280, 688), Configure::Request, "the maximise");
        // frames of the old size while X is resized do not answer it
        assert_eq!(s.commit(1, (400, 300), false), None);
        assert_eq!(
            s.configure(400, 300),
            Configure::Request,
            "the restore, before X has the maximised size"
        );
        // the other order: X got the maximised size, and its commit answers
        // the maximise; the restore comes before GNOME has that commit
        let mut s = shown_400x300();
        assert_eq!(s.configure(1280, 688), Configure::Request);
        let f = s.commit(1, (1280, 688), true).expect("an answer: fenced");
        assert!(s.changing());
        assert_eq!(
            s.configure(400, 300),
            Configure::Request,
            "inside the fence: the state from before the request"
        );
        s.fenced(1, f);
        assert_eq!(
            s.configure(1280, 688),
            Configure::Request,
            "the restore not answered yet: maximised again is asked for"
        );
    }

    #[test]
    fn a_state_change_right_after_a_restore_copies_it_and_asks_nothing_new() {
        // review 2's case: the maximise is answered (X 1280x688), then GNOME
        // restores the window and takes the focus off it in one turn: two
        // configures of 400x300, the second a copy of the unacked first
        let mut s = shown_400x300();
        assert_eq!(s.configure(1280, 688), Configure::Request);
        let f = s.commit(1, (1280, 688), true).unwrap();
        assert_eq!(s.configure(400, 300), Configure::Request, "the restore");
        assert_eq!(
            s.configure(400, 300),
            Configure::Copy,
            "the focus change: a copy of the restore, not an echo of the 400x300 committed before the maximise"
        );
        s.fenced(1, f);
        assert_eq!(
            s.configure(400, 300),
            Configure::Copy,
            "a third, before the restore is answered"
        );
        // X is back at 400x300, and that commit answers the restore (and
        // its copies: an ack covers the configures before it)
        let g = s.commit(1, (400, 300), true).unwrap();
        assert_eq!(s.configure(400, 300), Configure::Copy, "answered, not seen");
        let h = s.commit(1, (400, 300), true).unwrap();
        s.fenced(1, g);
        assert_eq!(
            s.configure(400, 300),
            Configure::Copy,
            "the last answer not seen"
        );
        let h2 = s.commit(1, (400, 300), true).unwrap();
        s.fenced(1, h);
        s.fenced(1, h2);
        assert_eq!(
            s.configure(400, 300),
            Configure::Repeat,
            "seen: the frame rectangle"
        );
        let a = s.commit(1, (400, 300), true).unwrap();
        s.fenced(1, a);
        // the client resizes itself: GNOME's echo of the answered size does
        // not undo it before GNOME has the new commit
        let c = s.commit(1, (420, 300), false).expect("a new geometry");
        assert_eq!(s.configure(400, 300), Configure::Repeat);
        let d = s.commit(1, (420, 300), true).unwrap();
        s.fenced(1, c);
        s.fenced(1, d);
        assert_eq!(
            s.configure(400, 300),
            Configure::Request,
            "after GNOME has 420x300, 400x300 is asked for"
        );
    }

    #[test]
    fn a_maximise_and_restore_in_one_dispatch_end_as_the_restore() {
        // every configure of one turn: the maximise, the restore and the
        // focus change's copy; X never leaves 400x300
        let mut s = shown_400x300();
        assert_eq!(s.configure(1280, 688), Configure::Request);
        assert_eq!(
            s.configure(400, 300),
            Configure::Request,
            "committed before the maximise: asked for"
        );
        assert_eq!(s.configure(400, 300), Configure::Copy);
        // the answer is a commit of 400x300 (X kept it)
        let f = s.commit(1, (400, 300), true).expect("an answer: fenced");
        assert_eq!(s.configure(400, 300), Configure::Copy, "not seen yet");
        let g = s.commit(1, (400, 300), true).unwrap();
        s.fenced(1, f);
        s.fenced(1, g);
        assert_eq!(s.configure(400, 300), Configure::Repeat, "the answer, seen");
        // the client's own resizes next are not undone by GNOME's echoes
        s.commit(1, (420, 300), true).unwrap();
        s.commit(1, (440, 300), false).unwrap();
        assert_eq!(s.configure(420, 300), Configure::Repeat);
        assert_eq!(
            s.configure(420, 300),
            Configure::Copy,
            "and its copy before it is answered"
        );
        assert!(s.repeats(400, 300) && s.repeats(440, 300));
    }

    #[test]
    fn a_copy_of_a_maximise_asks_nothing_new_and_a_later_one_against_the_client_does() {
        let mut s = shown_400x300();
        assert_eq!(s.configure(1280, 688), Configure::Request);
        assert_eq!(
            s.configure(1280, 688),
            Configure::Copy,
            "a focus change while the maximise is unacked"
        );
        let f = s.commit(1, (1280, 688), true).unwrap();
        s.fenced(1, f);
        assert_eq!(
            s.configure(1280, 688),
            Configure::Repeat,
            "answered and seen"
        );
        let f = s.commit(1, (1280, 688), true).unwrap();
        s.fenced(1, f);
        // the X client resizes itself while maximised; once GNOME has that,
        // a configure of the maximised size is GNOME's again (mutter's
        // is_resize compares it with the frame rectangle)
        let c = s.commit(1, (1000, 600), false).unwrap();
        assert_eq!(
            s.configure(1280, 688),
            Configure::Repeat,
            "GNOME may not have it"
        );
        s.commit(1, (1000, 600), true);
        s.fenced(1, c + 1);
        assert_eq!(s.configure(1280, 688), Configure::Request);
    }

    #[test]
    fn a_request_inside_an_s_fence_ends_the_old_states_repeats() {
        let mut s = SurfaceScale::new(1);
        s.commit(1, (400, 300), false);
        let f = s.commit(2, (200, 150), false).unwrap();
        assert!(s.repeats(400, 300) && s.repeats(200, 150));
        // the compositor asks for a size of its own before the fence answers
        assert_eq!(s.configure(320, 240), Configure::Request);
        assert!(
            !s.repeats(400, 300),
            "the S = 1 state predates the request: 400x300 is asked for"
        );
        assert!(
            !s.repeats(200, 150),
            "so does the committed one (an interactive resize back to it)"
        );
        assert_eq!(s.input_scale(2), 1, "positions are still fenced");
        // X has the requested size: its commit answers it, and is echoed
        s.commit(2, (320, 240), true).unwrap();
        assert!(s.repeats(320, 240));
        assert!(!s.repeats(200, 150), "open, but from before the request");
        s.fenced(1, f);
        assert_eq!(s.input_scale(2), 2);
    }

    #[test]
    fn a_client_resize_after_a_request_still_keeps_the_requested_geometry() {
        // the requested size answered, then the client's own resize: a
        // configure of the requested size asks nothing new
        let mut s = shown_400x300();
        assert_eq!(s.configure(500, 300), Configure::Request);
        let f = s.commit(1, (500, 300), true).unwrap();
        let g = s.commit(1, (520, 300), false).unwrap();
        assert_eq!(
            s.configure(500, 300),
            Configure::Copy,
            "would undo the client's own resize to 520"
        );
        s.commit(1, (520, 300), true);
        s.fenced(1, f);
        assert!(s.repeats(500, 300), "GNOME may not have 520x300 yet");
        assert!(s.repeats(520, 300));
        assert!(!s.repeats(400, 300), "from before the request");
        s.fenced(1, g);
        assert!(!s.repeats(500, 300), "GNOME has 520x300");
    }

    #[test]
    fn an_answer_is_fenced_even_at_the_same_geometry() {
        let mut s = SurfaceScale::new(1);
        assert_eq!(s.configure(0, 0), Configure::NoSize);
        assert_eq!(
            s.commit(1, (400, 300), true),
            Some(1),
            "the first frame answers"
        );
        assert_eq!(s.commit(1, (400, 300), false), None, "a frame");
        assert_eq!(s.configure(0, 0), Configure::NoSize);
        assert_eq!(s.commit(1, (400, 300), true), Some(2));
        // a fence of another showing does not mark the answer seen
        assert_eq!(s.configure(400, 300), Configure::Repeat);
        assert_eq!(s.commit(1, (400, 300), true), Some(3));
        s.fenced(2, 3);
        assert_eq!(s.configure(400, 300), Configure::Copy, "not seen");
        assert_eq!(s.commit(1, (400, 300), true), Some(4));
        s.fenced(1, 4);
        assert_eq!(s.configure(400, 300), Configure::Repeat, "seen");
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
        s.commit(1, (400, 300), false);
        assert_eq!(
            s.local_to_logical((100, 50), (10.0, 20.0), 1),
            (110.0, 70.0)
        );
        let f = s.commit(2, (200, 150), false).unwrap();
        // X = 2 x logical: (110, 70) = origin + local x 1
        assert_eq!(s.local_to_logical((100, 50), (10.0, 20.0), 2), (55.0, 35.0));
        s.fenced(1, f);
        // (120, 90) = origin + local x 2
        assert_eq!(s.local_to_logical((100, 50), (10.0, 20.0), 2), (60.0, 45.0));
    }
}
