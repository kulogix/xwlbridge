//! A shown toplevel's size limits and the commit they go to the desktop with
//! (v_rescalelimits).
//!
//! `WM_NORMAL_HINTS`' minimum and maximum are X pixels of the client's window.
//! The toplevel's (`set_min_size`, `set_max_size`) are logical pixels of its
//! window geometry, and take effect with the surface's next commit. mutter
//! resizes a window that is outside its limits whenever it places it again
//! (`constrain_size_limits`, core/constraints.c:1567), as it does with every
//! window when the work area changes, which it does at a change of the
//! desktop's scale.
//!
//! A client that takes another size writes its new limits and resizes itself in
//! two requests (GTK 3 at a new scale: the limits, its shadow, the size). On
//! GNOME's own Xwayland mutter may work between the two, and the resize is
//! still the client's: its ConfigureRequest comes after whatever mutter did.
//! Here X has the client's size at once, and a configure that mutter made for
//! the size committed before would undo it. So limits and size are committed
//! together, in whatever order their events come ([`Limits::at_commit`]):
//!
//! - the toplevel's limits are made for each commit from the client's hints
//!   and the frame and S of that commit. Nothing reads the hints because S
//!   changed: what a quick client has written by then comes with its
//!   PropertyNotify, and a client that writes nothing has its limits at the
//!   new S with its surface there;
//! - new limits that leave out the size to commit wait for the size the client
//!   gives itself, and the desktop keeps those before;
//! - a size the client gave itself outside its limits goes with limits widened
//!   to it: new ones may be on their way;
//! - both for at most [`RESIZE_HOLD`]. After that the desktop gets what the
//!   client wrote, whatever its size.
//!
//! Limits that the committed size is within wait for nothing: they ask mutter
//! for no resize.
//!
//! A window's limits are those of the frame it has outside fullscreen
//! ([`super::frame::shows`]), in a fullscreen commit too: mutter constrains no
//! fullscreen Wayland window, but it applies the limits it has to the size it
//! gives the window back, before a commit of ours could bring others
//! (`meta_window_unmake_fullscreen`, core/window.c:3720).
//!
//! A client may limit one direction only (Qt's `setFixedHeight`). The largest
//! size of the other one is [`FREE`] then, as 0 is not "none" to mutter there.
//!
//! An override-redirect toplevel has its own size as both limits, by the same
//! rule: the size each commit shows, sent with that commit. On GNOME's own
//! Xwayland mutter never resizes such a window; ours is any toplevel to it.

use std::time::{Duration, Instant};

use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;

use super::commithold::RESIZE_HOLD;
use super::{MAX_SIDE, frame_x, logical_x};
use crate::xvfb::decor;

/// The smallest and largest size, (width, height). The smallest is at least 1.
/// A largest size of 0x0 is no limit; next to a direction that is limited, one
/// without a limit is [`FREE`].
pub(super) type Pair = ((i32, i32), (i32, i32));

/// A toplevel's largest width or height where its client limits only the other
/// one: larger than any window.
///
/// xdg-shell has 0 for "no maximum" in each direction, but mutter takes only 0x0
/// as that (`meta_window_wayland_set_max_size`, wayland/meta-window-wayland.c:1863).
/// Otherwise it adds the margins outside the window geometry to both numbers, and
/// takes them off again to resize the window (`get_size_limits`,
/// core/constraints.c:762). So a 0 is a largest size of 0 for a window with our
/// resize zones or its client's shadow: every drag, tile and restore asked it for
/// 0 x h, which resizes nothing, and could put it off the screen.
///
/// mutter multiplies it by its geometry scale (1 to 4) in an `f32`, which has a
/// power of two exactly, and adds the margins in an `int`. That is far below
/// `G_MAXINT`, which is "none" to it and overflows with the margins.
pub(super) const FREE: i32 = 1 << 24;

/// A client's `WM_NORMAL_HINTS` limits: X pixels of its window, inside its
/// border.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Hints {
    min: (i32, i32),
    max: (i32, i32),
}

impl Hints {
    /// The limits in the property's 32-bit values. A maximum below the minimum
    /// is the minimum, as mutter takes it (core/window.c:8337-8362): the
    /// toplevel's limits the other way round are a protocol error, which ends
    /// the connection with every window on it.
    pub fn of(v: &[u32]) -> Hints {
        let (min, max) = super::size_limits(v);
        let over = |min: i32, max: i32| if max > 0 { max.max(min) } else { 0 };
        Hints {
            min,
            max: (over(min.0, max.0), over(min.1, max.1)),
        }
    }

    /// Whether a window of `size` is within them.
    fn allow(self, size: (i32, i32)) -> bool {
        let within = |v: i32, min: i32, max: i32| v >= min && (max == 0 || v <= max);
        within(size.0, self.min.0, self.max.0) && within(size.1, self.min.1, self.max.1)
    }

    /// These with `size` within them.
    fn widened(self, size: (i32, i32)) -> Hints {
        let max = |max: i32, v: i32| if max > 0 { max.max(v) } else { 0 };
        Hints {
            min: (self.min.0.min(size.0), self.min.1.min(size.1)),
            max: (max(self.max.0, size.0), max(self.max.1, size.1)),
        }
    }

    /// The toplevel's limits at S `scale` for a window with the frame `frame`
    /// (logical) and `border` X pixels of border. They are sizes of its window
    /// geometry (xdg-shell), so they are made as that is ([`super::frame::attach_size`]):
    /// the header and the border are in it, the shadow the client draws in its
    /// window is not, and it is rounded up to logical pixels. A size within
    /// the hints is so within these at every S. A limit that the shadow leaves
    /// nothing of is 1, not 0, which is no limit. Where only one direction has
    /// a maximum, the other one's is [`FREE`] at every S. A direction without a
    /// minimum gets one of one X pixel of the window, as mutter gives its own X
    /// windows (core/window.c:8220).
    fn logical(self, border: u16, frame: decor::FrameGeom, scale: u32) -> Pair {
        let fx = frame_x(frame, scale);
        let ([l, r, t, b], border) = (fx.csd, 2 * i32::from(border));
        let (dw, dh) = (border - l - r, border + fx.header.max(0) - t - b);
        let one = |(w, h): (i32, i32)| {
            let max = i32::from(MAX_SIDE);
            let (lw, lh) = logical_x((w + dw).clamp(1, max), (h + dh).clamp(1, max), scale);
            (if w > 0 { lw } else { 0 }, if h > 0 { lh } else { 0 })
        };
        let max = match one(self.max) {
            (0, 0) => (0, 0),
            (0, h) => (FREE, h),
            (w, 0) => (w, FREE),
            both => both,
        };
        // (with a smallest size of 0 a drag past the other edge asked for 0,
        // which resizes nothing, and moved the window)
        (one((self.min.0.max(1), self.min.1.max(1))), max)
    }
}

/// What a commit of a toplevel shows ([`Limits::at_commit`]).
#[derive(Clone, Copy, Debug)]
pub(super) struct Shows {
    /// The X window's size (border included) and its border.
    pub size: (u16, u16),
    pub border: u16,
    /// The frame its limits are for: the one it has outside fullscreen.
    pub frame: decor::FrameGeom,
    /// Its client has another shadow already, which the frame gets at the end
    /// of the client's frame (`csd`): the limits it wrote with that shadow are
    /// not for this frame.
    pub shadow_waits: bool,
    pub scale: u32,
}

impl Shows {
    fn inner(&self) -> (i32, i32) {
        inner(self.size, self.border)
    }
}

/// The size inside the border of an X window of `size`.
fn inner(size: (u16, u16), border: u16) -> (i32, i32) {
    let one = |v: u16| (i32::from(v) - 2 * i32::from(border)).max(1);
    (one(size.0), one(size.1))
}

/// Where a shown window's size limits come from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Source {
    /// It has none: a popup, or the `-showscreen` window.
    #[default]
    Nothing,
    /// Its client's `WM_NORMAL_HINTS`: a toplevel the client leaves to the
    /// window manager.
    Hints,
    /// Its size: an override-redirect toplevel, whatever hints it has.
    Size,
}

/// A shown window's size limits. The default is that of a window without.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Limits {
    from: Source,
    /// The client's, as last read.
    client: Hints,
    /// Those of the last commit, in the client's terms.
    desk: Hints,
    /// The client changed its limits or its size then, and no commit has had
    /// a size within its limits since.
    since: Option<Instant>,
    /// The toplevel's limits as last sent.
    told: Option<Pair>,
}

impl Limits {
    /// A window shown with the limits `hints`.
    pub fn new(hints: Hints) -> Limits {
        Limits {
            from: Source::Hints,
            client: hints,
            desk: hints,
            ..Limits::default()
        }
    }

    /// A window that has the size of its X window and no other.
    pub fn of_its_size() -> Limits {
        Limits {
            from: Source::Size,
            ..Limits::default()
        }
    }

    /// The client wrote the limits `hints`. Whether a commit at its window's
    /// `size` has something to tell the desktop: other limits, which do not
    /// wait for another size.
    pub fn written(&mut self, hints: Hints, size: (u16, u16), border: u16, now: Instant) -> bool {
        if self.from != Source::Hints || hints == self.client {
            return false;
        }
        self.client = hints;
        self.since.get_or_insert(now);
        hints.allow(inner(size, border))
    }

    /// The client gave its window `size`.
    pub fn resized(&mut self, size: (u16, u16), border: u16, now: Instant) {
        if self.from == Source::Hints && !self.client.allow(inner(size, border)) {
            self.since.get_or_insert(now);
        }
    }

    /// The limits that go with a commit of `shows`: what to send before it,
    /// if they are not those sent last.
    pub fn at_commit(&mut self, shows: &Shows, now: Instant) -> Option<Pair> {
        if shows.shadow_waits {
            return None;
        }
        let size = shows.inner();
        match self.from {
            Source::Nothing => return None,
            Source::Size => {
                self.desk = Hints {
                    min: size,
                    max: size,
                }
            }
            Source::Hints => {
                if self.client.allow(size) || self.left(now).is_none_or(|d| d.is_zero()) {
                    self.since = None;
                    self.desk = self.client;
                } else if !self.desk.allow(size) {
                    self.desk = self.desk.widened(size);
                }
            }
        }
        let v = self.desk.logical(shows.border, shows.frame, shows.scale);
        (self.told.replace(v) != Some(v)).then_some(v)
    }

    /// Sends toplevel `t` its limits for a commit of `shows`, right before it
    /// ([`Limits::at_commit`]). Whether there were other ones to send.
    pub fn send(&mut self, t: &XdgToplevel, shows: &Shows, now: Instant) -> bool {
        let Some((min, max)) = self.at_commit(shows, now) else {
            return false;
        };
        t.set_min_size(min.0, min.1);
        t.set_max_size(max.0, max.1);
        true
    }

    /// Whether [`Limits::send`] would send some now.
    pub fn due(&self, shows: &Shows, now: Instant) -> bool {
        let mut then = *self;
        then.at_commit(shows, now).is_some()
    }

    /// How long the limits and the size may still wait for each other
    /// (`None`: they do not), for the main loop's poll timeout.
    pub fn left(&self, now: Instant) -> Option<Duration> {
        let waited = now.saturating_duration_since(self.since?);
        Some(RESIZE_HOLD.saturating_sub(waited))
    }

    /// The time is up: they wait no more, and the next commit has the client's
    /// limits. Whether the desktop has others, so that one is due.
    pub fn time_out(&mut self, now: Instant) -> bool {
        let over = self.left(now).is_some_and(|d| d.is_zero());
        if over {
            self.since = None;
        }
        over && self.desk != self.client
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Instant {
        static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *BASE.get_or_init(Instant::now) + Duration::from_millis(ms)
    }

    fn hints(min: (i32, i32), max: (i32, i32)) -> Hints {
        Hints { min, max }
    }

    fn shows(size: (u16, u16), scale: u32) -> Shows {
        Shows {
            size,
            border: 0,
            frame: decor::FrameGeom::NONE,
            shadow_waits: false,
            scale,
        }
    }

    #[test]
    fn a_maximum_below_the_minimum_is_the_minimum() {
        // PMinSize | PMaxSize, 300x200 .. 250x400
        let mut v = [0u32; 18];
        v[0] = (1 << 4) | (1 << 5);
        (v[5], v[6], v[7], v[8]) = (300, 200, 250, 400);
        assert_eq!(Hints::of(&v), hints((300, 200), (300, 400)));
        // a minimum alone: no maximum
        v[0] = 1 << 4;
        assert_eq!(Hints::of(&v), hints((300, 200), (0, 0)));
    }

    /// A size within the hints has a window geometry within the toplevel's limits: at every S (3 is that of a
    /// fractional 2.5), with a title bar, a border and a client's shadow. (Rounded to the nearest, a maximum of
    /// 301 X pixels at S = 3 was 100 logical, and a window of 301 is 101.)
    #[test]
    fn a_size_within_the_hints_is_within_the_limits_at_every_scale() {
        for scale in 1..=4u32 {
            for frame in [
                decor::FrameGeom::NONE,
                decor::FrameGeom::ADWAITA,
                decor::FrameGeom::client_side([26, 26, 23, 29]),
            ] {
                for border in [0u16, 1, 3] {
                    for v in 500..520i32 {
                        let (w, h) = (v, v + 7);
                        let (min, max) = hints((w, h), (w, h)).logical(border, frame, scale);
                        let b = 2 * i32::from(border);
                        let fx = frame_x(frame, scale);
                        let size = fx.window_size(((w + b) as u16, (h + b) as u16));
                        let geometry = logical_x(i32::from(size.0), i32::from(size.1), scale);
                        let what = format!("S = {scale}, {frame:?}, border {border}, {w}x{h}");
                        assert_eq!((min, max), (geometry, geometry), "{what}");
                    }
                    // (without a minimum it is the geometry of a window of 1x1, which no window is below, and never
                    // above the maximum)
                    let one = 1 + 2 * border;
                    let size = frame_x(frame, scale).window_size((one, one));
                    let geometry = logical_x(i32::from(size.0), i32::from(size.1), scale);
                    let of = |max| hints((0, 0), max).logical(border, frame, scale);
                    let what = format!("S = {scale}, {frame:?}, border {border}, no minimum");
                    assert_eq!(of((0, 0)), (geometry, (0, 0)), "{what}");
                    assert_eq!(of((1, 1)), (geometry, geometry), "{what}, a maximum of 1x1");
                }
            }
        }
        let none = hints((0, 0), (0, 0)).logical(1, decor::FrameGeom::ADWAITA, 2);
        // (1x1 X pixels, with the border and the title bar)
        assert_eq!(none, ((2, 39), (0, 0)), "no maximum stays none");
        let shadow = decor::FrameGeom::client_side([26, 26, 23, 29]);
        let tiny = hints((20, 20), (0, 0)).logical(0, shadow, 2);
        assert_eq!(tiny.0, (1, 1), "a limit within the shadow is still one");
    }

    /// maxone L1: a client that limits its largest size in one direction only. mutter's sums give the limited one
    /// back and leave the other one larger than any window, at every S, with any margins and at each of its geometry
    /// scales. (0 for the free one came back as 0 with margins, which no window can have.)
    #[test]
    fn a_direction_without_a_maximum_is_free_beside_one_that_has_one() {
        // `scale_size`, `meta_window_wayland_set_max_size` and `get_size_limits`, for one number
        let mutter = |v: i32, margins: i32, geometry_scale: i32| {
            let sum = i64::from((v as f32 * geometry_scale as f32) as i32) + i64::from(margins);
            match i32::try_from(sum) {
                Ok(v) if v > 0 && v < i32::MAX => v - margins,
                _ => i32::MAX,
            }
        };
        for scale in 1..=4u32 {
            for frame in [
                decor::FrameGeom::NONE,
                decor::FrameGeom::ADWAITA,
                decor::FrameGeom::client_side([26, 26, 23, 29]),
            ] {
                let what = format!("S = {scale}, {frame:?}");
                let of = |min, max| hints(min, max).logical(0, frame, scale);
                let (min, both) = of((0, 260), (300, 260));
                let (least, _) = of((1, 1), (0, 0));
                assert_eq!(min, (least.0, both.1), "{what}: a pixel wide");
                let (high, wide) = (of((0, 0), (0, 260)), of((0, 0), (300, 0)));
                assert_eq!(high, (least, (FREE, both.1)), "{what}: a maximum height");
                assert_eq!(wide, (least, (both.0, FREE)), "{what}: a maximum width");
                assert_eq!(of((0, 0), (0, 0)), (least, (0, 0)), "{what}: none");
                // (the smallest size is never above it)
                let side = i32::from(MAX_SIDE);
                let ((least, _), (most, _)) = of((side, 0), (0, 260));
                assert!(0 < least && least <= most, "{what}: {least} to {most}");
                for margins in [0, 24, 52, 400] {
                    for geometry_scale in 1..=4 {
                        let of_mutter = |v: i32| mutter(v, margins, geometry_scale);
                        let what = format!("{what}, margins {margins}, times {geometry_scale}");
                        assert_eq!(of_mutter(high.1.1), both.1 * geometry_scale, "{what}");
                        let free = of_mutter(high.1.0);
                        assert!(free > 4 * side && free < i32::MAX, "{what}: {free}");
                    }
                }
            }
        }
    }

    #[test]
    fn new_limits_wait_for_the_size_they_leave_out() {
        let mut l = Limits::new(hints((184, 117), (0, 0)));
        assert_eq!(
            l.at_commit(&shows((352, 300), 1), at(0)),
            Some(((184, 117), (0, 0)))
        );
        // a new S: the same hints there, with the surface
        assert_eq!(
            l.at_commit(&shows((352, 300), 2), at(1)),
            Some(((92, 59), (0, 0)))
        );
        assert_eq!(l.left(at(1)), None);
        // the client's at that S leave its old size out: the desktop keeps the ones it has
        assert!(!l.written(hints((368, 234), (0, 0)), (352, 300), 0, at(10)));
        assert_eq!(l.left(at(20)), Some(Duration::from_millis(90)));
        assert_eq!(l.at_commit(&shows((352, 300), 2), at(20)), None);
        // and go with its size
        l.resized((704, 598), 0, at(30));
        assert_eq!(
            l.at_commit(&shows((704, 598), 2), at(40)),
            Some(((184, 117), (0, 0)))
        );
        assert_eq!(l.left(at(40)), None);
        assert!(!l.time_out(at(500)), "nothing is due");
        assert!(!l.due(&shows((704, 598), 2), at(500)));
        assert!(l.due(&shows((704, 598), 1), at(500)), "another S");
        // written again, they are no change
        assert!(!l.written(hints((368, 234), (0, 0)), (704, 598), 0, at(50)));
        assert_eq!(l.left(at(50)), None);
    }

    #[test]
    fn a_size_outside_the_limits_waits_for_new_ones() {
        // a window of a fixed size grows, and writes its limits after its size
        let mut l = Limits::new(hints((300, 200), (300, 200)));
        l.at_commit(&shows((300, 200), 1), at(0));
        l.resized((600, 400), 0, at(10));
        assert_eq!(
            l.at_commit(&shows((600, 400), 1), at(20)),
            Some(((300, 200), (600, 400))),
            "limits it is within"
        );
        assert!(l.written(hints((600, 400), (600, 400)), (600, 400), 0, at(30)));
        assert_eq!(
            l.at_commit(&shows((600, 400), 1), at(40)),
            Some(((600, 400), (600, 400)))
        );
        // one that writes none: its limits as they are, once
        l.resized((700, 400), 0, at(50));
        l.at_commit(&shows((700, 400), 1), at(60));
        assert!(!l.time_out(at(149)));
        assert!(l.time_out(at(150)), "a commit is due");
        assert!(!l.time_out(at(151)), "one");
        assert_eq!(
            l.at_commit(&shows((700, 400), 1), at(160)),
            Some(((600, 400), (600, 400)))
        );
    }

    #[test]
    fn limits_the_client_never_resizes_for_go_within_the_bound() {
        let mut l = Limits::new(hints((100, 100), (0, 0)));
        l.at_commit(&shows((300, 200), 1), at(0));
        assert!(!l.written(hints((400, 300), (0, 0)), (300, 200), 0, at(0)));
        // (written again meanwhile: the bound is that of the first)
        assert!(!l.written(hints((500, 300), (0, 0)), (300, 200), 0, at(60)));
        assert_eq!(l.at_commit(&shows((300, 200), 1), at(99)), None);
        // a commit at the bound has them, whether or not the loop came first
        let mut late = l;
        assert_eq!(
            late.at_commit(&shows((300, 200), 1), at(100)),
            Some(((500, 300), (0, 0)))
        );
        assert!(l.time_out(at(100)));
        assert_eq!(l.left(at(100)), None, "and the loop sleeps");
        assert_eq!(
            l.at_commit(&shows((300, 200), 1), at(130)),
            Some(((500, 300), (0, 0)))
        );
    }

    #[test]
    fn a_window_of_its_own_size_has_the_size_of_each_commit() {
        let mut l = Limits::of_its_size();
        for (size, scale, logical) in [
            ((200, 100), 1, (200, 100)),
            ((200, 100), 2, (100, 50)),
            ((200, 100), 3, (67, 34)),
            ((301, 201), 3, (101, 67)),
        ] {
            assert!(l.due(&shows(size, scale), at(0)));
            let v = l.at_commit(&shows(size, scale), at(0));
            assert_eq!(v, Some((logical, logical)));
            assert_eq!(l.at_commit(&shows(size, scale), at(0)), None, "once");
            // (its border is in the size)
            let bordered = Shows {
                border: 1,
                ..shows(size, scale)
            };
            assert_eq!(l.at_commit(&bordered, at(0)), None);
        }
        // neither hints of its client's nor a size of its own to come change
        // them before the commit, and it waits for nothing
        assert!(!l.written(hints((500, 400), (0, 0)), (301, 201), 0, at(1)));
        l.resized((400, 300), 0, at(1));
        assert_eq!(l.left(at(1)), None);
        assert_eq!(l.at_commit(&shows((301, 201), 3), at(2)), None);
        // a window without
        assert_eq!(
            Limits::default().at_commit(&shows((301, 201), 1), at(0)),
            None
        );
    }

    #[test]
    fn a_size_the_desktop_gave_leaves_the_limits_alone() {
        // maximised past its maximum: no client's change, nothing to wait for
        let mut l = Limits::new(hints((100, 100), (400, 300)));
        let first = l.at_commit(&shows((300, 200), 1), at(0));
        assert_eq!(first, Some(((100, 100), (400, 300))));
        assert_eq!(l.at_commit(&shows((1280, 688), 1), at(10)), None);
        assert_eq!(l.left(at(10)), None);
    }
}
