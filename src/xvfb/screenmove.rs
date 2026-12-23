//! The X server's own moves of its pointers, told from a client's warp.
//!
//! When the X screen or a monitor of it (a CRTC) changes, the X server puts
//! every pointer that no monitor holds any more on the nearest one, and inside
//! the screen (`RRPointerScreenConfigured`, `ScreenRestructured`). To a client
//! that looks like a warp: the same position, the same XI_Motion without a raw
//! event. It is none: GNOME's own Xwayland takes only the WarpPointer and
//! XIWarpPointer requests for one (`CursorWarpedTo`).
//!
//! Who asked for the change does not matter, and could not be told: the bridge
//! asks through RandR, through Xvnc's RFB socket or as Xwayland's compositor,
//! on other connections than the one that reads the pointer, and X clients
//! change the screen too. What tells them apart is what the server does. It
//! says that a monitor changed before it answers where the pointer is, and it
//! moves the pointer along an axis only to an edge of a monitor (or of the
//! screen) there is or was a moment ago. Measured on Xvfb and Xvnc 21.1 and
//! Xwayland 24.1 (the tests below): Xvnc works a new layout one monitor after
//! the other, so the pointer can end on the edge of a monitor's old place, and
//! can move although the monitor it was on is there before and after. So a
//! move is the server's when a monitor has just changed, the pointer went
//! nowhere since by anyone else, and each coordinate is either one it had or
//! such an edge. A warp in the same moment goes elsewhere (a game's, to the
//! middle of its window) and is still seen as one.
//!
//! The server also keeps a motion or a warp out of the parts of the screen
//! that no monitor shows (`RRConstrainCursorHarder`): a motion sent there while
//! the desktop's monitors have changed and X's not yet ends on an edge too.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use x11rb::protocol::Event;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::Window;
use x11rb::rust_connection::RustConnection;

use super::AnyError;

/// How long after the last change was read it explains a move. The server
/// moves the pointer while it works the change, so both are read together.
const FRESH: Duration = Duration::from_secs(2);

/// A place on the X screen.
type Point = (i16, i16);

/// A monitor's rectangle on the X screen, or the screen's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    at: (i32, i32),
    size: (i32, i32),
}

impl Area {
    fn new(at: (i16, i16), size: (u16, u16)) -> Area {
        Area {
            at: (i32::from(at.0), i32::from(at.1)),
            size: (i32::from(size.0), i32::from(size.1)),
        }
    }

    /// The first and the last pixel on `axis`.
    fn ends(&self, axis: usize) -> (i32, i32) {
        let (at, size) = if axis == 0 {
            (self.at.0, self.size.0)
        } else {
            (self.at.1, self.size.1)
        };
        (at, at + size - 1)
    }

    fn holds(&self, p: Point) -> bool {
        [p.0, p.1].into_iter().enumerate().all(|(axis, v)| {
            let (first, last) = self.ends(axis);
            (first..=last).contains(&i32::from(v))
        })
    }
}

/// The X screen's monitors, and what became of them since a pointer last moved
/// for another reason.
#[derive(Clone, Debug, Default)]
pub struct ScreenMoves {
    screen: Option<Area>,
    /// The CRTCs that are on.
    monitors: HashMap<randr::Crtc, Area>,
    /// -engine xwayland: its one CRTC is as large as the screen, and changes
    /// with the screen's event here. The CRTC's own event is one change
    /// behind: Xwayland sends both before it gives the CRTC its new mode
    /// (`update_screen_size`, then `xwl_output_set_transform`).
    one: bool,
    /// Since the first change after the pointer's last move by anyone but the
    /// X server: every monitor and screen there has been (none: no change),
    /// and where the pointer was then.
    seen: Vec<Area>,
    from: Option<Point>,
    /// When the last change was read.
    changed: Option<Instant>,
}

impl ScreenMoves {
    /// The screen `root` as it is, its changes selected on `conn`. Without
    /// RandR 1.3 there are none to hear of.
    pub fn follow(conn: &RustConnection, root: Window) -> ScreenMoves {
        let selected = || -> Result<ScreenMoves, AnyError> {
            conn.randr_query_version(1, 5)?.reply()?;
            let mask = randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE;
            conn.randr_select_input(root, mask)?;
            ScreenMoves::read(conn, root)
        };
        selected().unwrap_or_else(|e| {
            crate::vlog!("xvfb: the X screen's changes can't be followed: {e}");
            ScreenMoves::default()
        })
    }

    /// The screen `root` as it is. `conn` must have its RandR screen and CRTC
    /// changes selected (before this, so that none is missed), and hands
    /// every event to [`event`](Self::event).
    pub fn read(conn: &RustConnection, root: Window) -> Result<ScreenMoves, AnyError> {
        use x11rb::protocol::xproto::ConnectionExt as _;
        let g = conn.get_geometry(root)?.reply()?;
        let res = conn.randr_get_screen_resources_current(root)?.reply()?;
        let one = match res.outputs[..] {
            // (`xwl_screen_init_randr_fixed`'s)
            [o] => {
                let o = conn.randr_get_output_info(o, res.config_timestamp)?;
                o.reply()?.name.starts_with(b"XWAYLAND")
            }
            _ => false,
        };
        let mut monitors = HashMap::new();
        for crtc in res.crtcs {
            let i = conn
                .randr_get_crtc_info(crtc, res.config_timestamp)?
                .reply()?;
            if i.mode != 0 {
                monitors.insert(crtc, Area::new((i.x, i.y), (i.width, i.height)));
            }
        }
        Ok(ScreenMoves {
            screen: Some(Area::new((0, 0), (g.width, g.height))),
            monitors,
            one,
            ..ScreenMoves::default()
        })
    }

    /// An X event, with the pointer at `at` as far as the caller knows. True
    /// when a monitor or the screen changed: the X server may have moved the
    /// pointer.
    pub fn event(&mut self, ev: &Event, at: Option<Point>) -> bool {
        let (crtc, area) = match ev {
            Event::RandrScreenChangeNotify(e) => {
                (None, Some(Area::new((0, 0), (e.width, e.height))))
            }
            Event::RandrNotify(e) if e.sub_code == randr::Notify::CRTC_CHANGE && !self.one => {
                let c = e.u.as_cc();
                let on = c.mode != 0;
                let area = on.then(|| Area::new((c.x, c.y), (c.width, c.height)));
                (Some(c.crtc), area)
            }
            _ => return false,
        };
        let before = match crtc {
            Some(c) => self.monitors.get(&c).copied(),
            None => self.screen,
        };
        if before == area {
            return false;
        }
        if !self.fresh() {
            self.moved();
        }
        self.changed = Some(Instant::now());
        if self.seen.is_empty() {
            self.seen.extend(self.screen);
            self.seen.extend(self.monitors.values());
            self.from = at;
        }
        self.seen.extend(area);
        if let Some(a) = area.filter(|_| self.one) {
            self.monitors.values_mut().for_each(|m| *m = a);
        }
        match (crtc, area) {
            (None, _) => self.screen = area,
            (Some(c), Some(a)) => drop(self.monitors.insert(c, a)),
            (Some(c), None) => drop(self.monitors.remove(&c)),
        }
        true
    }

    /// The pointer went somewhere by a motion or a warp: the changes before it
    /// explain no later move.
    pub fn moved(&mut self) {
        self.seen.clear();
        self.from = None;
    }

    /// Where the pointer was before the X server's own move to `now`, and
    /// `now`: a client may have warped it in between.
    pub fn moved_from(&self, now: Point) -> Option<(Point, Point)> {
        let from = self.from.filter(|from| self.fresh() && *from != now)?;
        Some((from, now))
    }

    fn fresh(&self) -> bool {
        self.changed.is_some_and(|t| t.elapsed() < FRESH)
    }

    /// Tests: the changes so far were read long ago.
    #[cfg(test)]
    pub(super) fn age(&mut self) {
        self.changed = self.changed.and_then(|t| t.checked_sub(FRESH));
    }

    /// Whether the pointer, last at `last`, is at `now` by the X server's own
    /// doing (see the module's description).
    pub fn explain(&self, last: Point, now: Point) -> bool {
        // (no monitor holds it: the server did not leave it there)
        let nowhere = !self.monitors.is_empty() && !self.monitors.values().any(|m| m.holds(last));
        let seen = if self.fresh() { &self.seen[..] } else { &[] };
        if seen.is_empty() && !nowhere {
            return false;
        }
        let had = [Some(last), self.from];
        let areas = || {
            let now = self.monitors.values().filter(|_| nowhere);
            seen.iter().chain(now)
        };
        let ok = |axis: usize, v: i16, had: [Option<i16>; 2]| {
            had.contains(&Some(v))
                || areas().any(|a| {
                    let (first, last) = a.ends(axis);
                    // (nothing is left of 0 or above it, to be moved there)
                    i32::from(v) == last || (first > 0 && i32::from(v) == first)
                })
        };
        ok(0, now.0, had.map(|p| p.map(|p| p.0))) && ok(1, now.1, had.map(|p| p.map(|p| p.1)))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::randr::{self, ConnectionExt as _};
    use x11rb::protocol::xinput::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::super::rfb;
    use super::super::tests::TestXvfb;
    use super::{Point, ScreenMoves};
    use crate::bridge::input::MOTION_NOTIFY;
    use crate::config::EngineType;

    /// A monitor: x, y, width, height.
    type Monitor = (i16, i16, u16, u16);

    /// The core pointer.
    const CORE: u16 = 2;

    /// (the screen's size, the CRTCs that are on), sorted.
    fn layout(c: &RustConnection) -> ((u16, u16), Vec<Monitor>) {
        let root = c.setup().roots[0].root;
        let g = c.get_geometry(root).unwrap().reply().unwrap();
        let res = c.randr_get_screen_resources_current(root).unwrap();
        let res = res.reply().unwrap();
        let mut on: Vec<Monitor> = res
            .crtcs
            .iter()
            .map(|&crtc| c.randr_get_crtc_info(crtc, res.config_timestamp).unwrap())
            .map(|i| i.reply().unwrap())
            .filter(|i| i.mode != 0)
            .map(|i| (i.x, i.y, i.width, i.height))
            .collect();
        on.sort_unstable();
        ((g.width, g.height), on)
    }

    /// The size of the screen that has `monitors`.
    fn bounds(monitors: &[Monitor]) -> (u16, u16) {
        let end = |(x, y, w, h): Monitor| (x as u16 + w, y as u16 + h);
        monitors
            .iter()
            .map(|&m| end(m))
            .fold((0, 0), |a, b| (a.0.max(b.0), a.1.max(b.1)))
    }

    /// The X screen's monitors become `monitors`, the way the bridge asks for
    /// it on `x`'s engine: Xvnc through its RFB socket, Xwayland as its
    /// compositor, Xvfb through RandR (the last two have one monitor).
    pub(in crate::xvfb) fn change(x: &TestXvfb, monitors: &[Monitor]) {
        let size = bounds(monitors);
        let c = x.connect();
        if let Some(socket) = x.rfb_socket() {
            let l = rfb::Layout::from_rects(size.0, size.1, monitors);
            rfb::set_desktop_size(&socket, &l).unwrap();
        } else if let Some(r) = x.resizer() {
            r.resize(size.0, size.1);
        } else {
            by_randr(&c, size);
        }
        let mut want = monitors.to_vec();
        want.sort_unstable();
        let start = Instant::now();
        while layout(&c) != (size, want.clone()) {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{monitors:?} never came: {:?}",
                layout(&c)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The screen and its one monitor become `w`x`h` by requests of `c`'s, as
    /// the bridge (`resize_randr`) and xrandr make them.
    fn by_randr(c: &RustConnection, (w, h): (u16, u16)) {
        let root = c.setup().roots[0].root;
        c.randr_query_version(1, 5).unwrap().reply().unwrap();
        let res = c.randr_get_screen_resources_current(root).unwrap();
        let res = res.reply().unwrap();
        let name = format!("{w}x{h}test");
        let mode = randr::ModeInfo {
            width: w,
            height: h,
            dot_clock: 25_000_000,
            hsync_start: w,
            hsync_end: w,
            htotal: w,
            vsync_start: h,
            vsync_end: h,
            vtotal: h,
            name_len: name.len() as u16,
            ..randr::ModeInfo::default()
        };
        let had = res.modes.iter().find(|m| (m.width, m.height) == (w, h));
        let mode = had.map(|m| m.id).unwrap_or_else(|| {
            let made = c.randr_create_mode(root, mode, name.as_bytes()).unwrap();
            let mode = made.reply().unwrap().mode;
            c.randr_add_output_mode(res.outputs[0], mode)
                .unwrap()
                .check()
                .unwrap();
            mode
        });
        let size = |w: u16, h: u16| {
            c.randr_set_screen_size(root, w, h, 300, 200)
                .unwrap()
                .check()
                .unwrap();
        };
        let (now, _) = layout(c);
        size(now.0.max(w), now.1.max(h));
        c.randr_set_crtc_config(
            res.crtcs[0],
            res.timestamp,
            res.config_timestamp,
            0,
            0,
            mode,
            randr::Rotation::ROTATE0,
            &res.outputs[..1],
        )
        .unwrap()
        .reply()
        .unwrap();
        size(w, h);
    }

    /// A client that follows the screen as the bridge does, its core pointer
    /// moved by another one.
    struct Follower {
        c: RustConnection,
        other: RustConnection,
        root: u32,
        moves: ScreenMoves,
        at: Point,
    }

    impl Follower {
        fn new(x: &TestXvfb) -> Follower {
            let (c, other) = (x.connect(), x.connect());
            let root = c.setup().roots[0].root;
            for c in [&c, &other] {
                c.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
            }
            let mask = xinput::EventMask {
                deviceid: CORE,
                mask: vec![xinput::XIEventMask::MOTION],
            };
            c.xinput_xi_select_events(root, &[mask]).unwrap();
            let moves = ScreenMoves::follow(&c, root);
            assert!(!moves.monitors.is_empty(), "the monitors are read");
            let mut f = Follower {
                c,
                other,
                root,
                moves,
                at: (0, 0),
            };
            f.at = f.place();
            f
        }

        fn place(&self) -> Point {
            let r = self.c.query_pointer(self.root).unwrap().reply().unwrap();
            (r.root_x, r.root_y)
        }

        /// Another client's XTest motion or its warp to `p`; where the
        /// pointer is then. Its events are dropped.
        fn put(&mut self, p: Point, warp: bool) -> Point {
            if warp {
                let c = self
                    .other
                    .warp_pointer(0u32, self.root, 0, 0, 0, 0, p.0, p.1);
                c.unwrap().check().unwrap();
            } else {
                let c = &self.other;
                c.xtest_fake_input(MOTION_NOTIFY, 0, 0, self.root, p.0, p.1, 0)
                    .unwrap()
                    .check()
                    .unwrap();
            }
            self.c.sync().unwrap();
            while self.c.poll_for_event().unwrap().is_some() {}
            self.place()
        }

        /// What the bridge has read of the last changes: the pointer's
        /// motions in them, each with whether it is the server's own.
        fn read(&mut self) -> Vec<(Point, bool)> {
            self.c.sync().unwrap();
            let mut out = Vec::new();
            while let Some(ev) = self.c.poll_for_event().unwrap() {
                self.moves.event(&ev, Some(self.at));
                if let Event::XinputMotion(e) = ev {
                    let to = ((e.root_x >> 16) as i16, (e.root_y >> 16) as i16);
                    out.push((to, self.moves.explain(self.at, to)));
                    self.at = to;
                }
            }
            out
        }
    }

    fn started(engine: EngineType) -> Option<TestXvfb> {
        let x = TestXvfb::start_engine(engine);
        if x.is_none() {
            eprintln!("skipped: no {engine:?} here");
        }
        x
    }

    /// The pointer at `p` on `before`, then `after`: every place the server
    /// puts it is its own doing, by the events in their order (the agent's
    /// way) and by asking where it is (the reverse half's), and a client's
    /// warp to `free`, which no edge has, is not. Where the server put it.
    fn a_change(x: &TestXvfb, before: &[Monitor], after: &[Monitor], p: Point) -> Point {
        let free = |m: &[Monitor]| {
            let (x, y, w, h) = m[0];
            (x + (w / 2) as i16 + 7, y + (h / 2) as i16 + 9)
        };
        change(x, before);
        let mut f = Follower::new(x);
        let name = format!("{before:?} -> {after:?} from {p:?}");
        f.at = f.put(p, false);
        assert_eq!(f.at, p, "{name}");
        f.moves.moved();
        change(x, after);
        let mut seen = f.read();
        let to = f.place();
        assert!(f.moves.explain(p, to), "{name}: {to:?}");
        seen.retain(|s| !s.1);
        assert_eq!(seen, [], "{name}: motions without a reason");
        // a warp in the same moment
        for want in [(0, 0), free(after)] {
            let warped = f.put(want, true);
            assert_eq!(warped, want, "{name}");
            assert!(!f.moves.explain(p, warped), "{name}: {warped:?}, a warp");
            assert!(!f.moves.explain(to, warped), "{name}: {warped:?}, a warp");
        }
        // and any later one, to an edge too: once the change is long worked,
        // or the pointer went somewhere since
        let corner = (bounds(after).0 as i16 - 1, bounds(after).1 as i16 - 1);
        assert!(f.moves.explain(to, corner), "{name}: an edge both ways");
        let mut old = f.moves.clone();
        old.age();
        assert!(!old.explain(to, corner), "{name}: long ago");
        f.moves.moved();
        let edge = f.put((bounds(after).0 as i16 - 1, 0), true);
        assert!(
            !f.moves.explain(free(after), edge),
            "{name}: {edge:?}, later"
        );
        to
    }

    #[test]
    fn a_smaller_screen_moves_the_pointer_by_the_servers_own_doing() {
        for engine in [EngineType::Xvfb, EngineType::Xvnc, EngineType::Xwayland] {
            let Some(x) = started(engine) else {
                continue;
            };
            let (big, small) = ([(0, 0, 640, 480)], [(0, 0, 400, 300)]);
            for (p, want) in [
                ((600, 450), (399, 299)),
                ((600, 100), (399, 100)),
                ((100, 450), (100, 299)),
                ((100, 100), (100, 100)),
            ] {
                let to = a_change(&x, &big, &small, p);
                assert_eq!(to, want, "{engine:?}");
            }
        }
    }

    /// A pointer on what a larger screen has more, and a client's warp to the
    /// old edge along one axis: no monitor's edge any more, not even as the
    /// change is new.
    #[test]
    fn a_warp_to_the_old_edge_of_a_larger_screen_is_a_clients() {
        for engine in [EngineType::Xvfb, EngineType::Xvnc, EngineType::Xwayland] {
            let Some(x) = started(engine) else {
                continue;
            };
            change(&x, &[(0, 0, 400, 300)]);
            let mut f = Follower::new(&x);
            change(&x, &[(0, 0, 640, 480)]);
            f.read();
            for (at, edge) in [((600, 100), (399, 100)), ((100, 450), (100, 299))] {
                assert_eq!(f.put(at, false), at, "{engine:?}");
                f.moves.moved();
                assert_eq!(f.put(edge, true), edge, "{engine:?}");
                assert!(!f.moves.explain(at, edge), "{engine:?}: {edge:?}");
                let mut old = f.moves.clone();
                old.age();
                assert!(!old.explain(at, edge), "{engine:?}: {edge:?}, later");
            }
        }
    }

    /// A client's own resize (xrandr) on Xvnc, there and back before the
    /// bridge reads anything.
    #[test]
    fn a_clients_resize_there_and_back_is_the_servers_move_too() {
        let Some(x) = started(EngineType::Xvnc) else {
            return;
        };
        let mut f = Follower::new(&x);
        f.at = f.put((600, 450), false);
        f.moves.moved();
        by_randr(&f.other, (400, 300));
        by_randr(&f.other, (640, 480));
        assert_eq!(f.place(), (399, 299));
        assert!(!f.moves.explain((600, 450), (399, 299)), "not read yet");
        assert!(f.read().iter().all(|m| m.1));
        assert!(f.moves.explain((600, 450), (399, 299)));
    }

    /// Xvnc's monitors, plugged, unplugged and moved: it works them one after
    /// the other, so the pointer does not only go to the nearest edge there is
    /// in the end.
    #[test]
    fn a_monitor_that_goes_or_moves_moves_the_pointer_by_the_servers_own_doing() {
        let Some(x) = started(EngineType::Xvnc) else {
            return;
        };
        let a: Monitor = (0, 0, 400, 300);
        let b: Monitor = (400, 0, 400, 600);
        let c: Monitor = (800, 0, 400, 300);
        let wide: Monitor = (400, 0, 600, 600);
        let mut inside = 0;
        for (before, after, points) in [
            // unplugged: the right one, the left one, the first of three
            (&[a, b][..], &[a][..], &[(700, 500), (700, 100)][..]),
            (&[a, b], &[(0, 0, 400, 600)], &[(700, 500), (420, 550)]),
            (
                &[a, b, c],
                &[(0, 0, 400, 600), (400, 0, 400, 300)],
                &[(700, 500), (1000, 100), (410, 550)],
            ),
            // swapped, of one width and of two
            (
                &[a, b],
                &[(400, 0, 400, 300), (0, 0, 400, 600)],
                &[(700, 500), (100, 100), (420, 550)],
            ),
            (
                &[a, wide],
                &[(600, 0, 400, 300), (0, 0, 600, 600)],
                &[(900, 500), (100, 100)],
            ),
            // a mode of less height, and one below the other
            (&[a, b], &[a, (400, 0, 400, 300)], &[(700, 500), (700, 250)]),
            (&[a, b], &[a, (0, 300, 400, 600)], &[(700, 500), (450, 20)]),
        ] {
            for &p in points {
                let to = a_change(&x, before, after, p);
                assert_ne!(to, p, "{before:?} -> {after:?}: the server moved it");
                let on = |m: &Monitor| {
                    let (dx, dy) = (p.0 - m.0, p.1 - m.1);
                    dx >= 0 && dy >= 0 && dx < m.2 as i16 && dy < m.3 as i16
                };
                inside += usize::from(after.iter().any(on));
            }
        }
        assert!(inside > 0, "also from places that still have a monitor");
    }

    /// The desktop's monitors have changed and X's not yet: a motion to a part
    /// of the screen that no monitor shows ends at an edge.
    #[test]
    fn a_motion_to_where_no_monitor_is_ends_elsewhere_by_the_servers_own_doing() {
        let Some(x) = started(EngineType::Xvnc) else {
            return;
        };
        change(&x, &[(0, 0, 400, 300), (400, 0, 400, 600)]);
        let mut f = Follower::new(&x);
        for from in [(100, 100), (700, 500)] {
            f.put(from, false);
            f.moves.moved();
            let to = f.put((100, 500), false);
            assert_ne!(to, (100, 500), "from {from:?}");
            assert!(f.moves.explain((100, 500), to), "from {from:?}: {to:?}");
            let warped = f.put((207, 159), true);
            assert!(!f.moves.explain((100, 500), warped), "a warp");
        }
    }
}
