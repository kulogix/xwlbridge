//! The desktop's pointer on a window before the desktop said where that window is.
//!
//! wl_pointer gives a position in the window, and the X pointer goes to the window's place on the desktop plus that
//! (`State::to_desk`). Until the window sync has heard that place (`winsync::Geometry::desk`), X's own place for the
//! window stands in for it, a guess: on a busy host the pointer's enter can be worked before the extension's first
//! report of the window. The report then moves the X window to its place, away from under the X pointer, and a press
//! with no motion before it reached nobody. On GNOME's own Xwayland both come from mutter, so it cannot happen.
//!
//! So the word that ends the guess takes the X pointer along, to the same point in the window. No other does: a
//! pointer put by a known place stays where it is when the window moves under it (tiled by a key, moved by the shell
//! or by its client, or by a new scale or layout), as on GNOME's own Xwayland. mutter tells the client nothing then
//! (`meta_wayland_pointer_set_focus` returns for the surface that has the focus), so the last position it gave in the
//! window is out of date.
//!
//! That the place is unknown now does not say how the pointer got where it is: a new scale, or the window sync going
//! off, makes every window's place unknown until the desktop's next word (`Geometry::set_scale`, `reset`). So
//! `State::guess` keeps it from the motion on. A motion in between is a guess again.
//!
//! While a button is down on the window the first word waits for the release: the click ends at the point of the
//! window where it began, and no motion that comes with a button down looks like a drag.

use x11rb::protocol::xinput::{ConnectionExt as _, GrabOwner};
use x11rb::protocol::xproto::{GrabMode, GrabStatus, Window};

use super::{Held, State, selfdrag};
use crate::xvfb::winsync::Rect;

impl State {
    /// Where the X pointer goes for the desktop's pointer at the last position it had on `w`.
    fn pointer_place(&self, w: Window) -> Option<(i16, i16)> {
        let (sx, sy) = self.pointer_s?;
        let pos = self.to_desk(w, sx, sy)?;
        let scale = f64::from(self.scale());
        Some(selfdrag::root_position(pos, self.screen, scale))
    }

    /// The desktop says where `w` is, which ends the guess: whether the X pointer is where the desktop's pointer on
    /// `w` put it by X's own place for `w`.
    pub(super) fn pointer_guessed(&mut self, w: Window) -> bool {
        if self.guess.take_if(|g| *g == w).is_none() {
            return false;
        }
        // (the input before it goes to the window where it was)
        self.seat_barrier();
        self.pointer_on == Some(w) && self.last_pos == self.pointer_place(w)
    }

    /// The desktop has said where `w` is, and the X window has just gone there (`apply_x`): the X pointer, which was at
    /// a guess ([`pointer_guessed`](Self::pointer_guessed)), goes to the same point in it. Not while the user moves or
    /// resizes the window on the desktop or presses its title bar, or a client holds the pointer grabbed (a button that
    /// is down, a menu, a confined pointer, a drag); in mouse-look `motion` sends none.
    pub(super) fn pointer_placed(&mut self, w: Window) {
        let Some((sx, sy)) = self.pointer_s else {
            return;
        };
        if self.pointer_place(w) == self.last_pos
            || !self.frame_buttons.is_empty()
            || (self.sync.as_ref()).is_some_and(|s| s.geo.grabbed(w))
            || self.pointer_grabbed()
        {
            return;
        }
        // (the X server has moved the window before it answered on the grab, so the seat's motion comes after that)
        self.motion(w, sx, sy, None);
        // the desktop's own motion of the enter may still come, to the same place (`pointer_enter_effects`)
        self.seat_forget_motion();
    }

    /// Whether an X client holds the reverse pointer grabbed. The X server says so to who asks for a grab on a window
    /// that is not viewable (`GrabDevice`, dix/events.c), and nothing is grabbed either way.
    fn pointer_grabbed(&self) -> bool {
        self.x
            .xinput_xi_grab_device(
                self.cover,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                self.devs.pointer,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                GrabOwner::NO_OWNER,
                &[],
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_none_or(|r| r.status != GrabStatus::NOT_VIEWABLE)
    }

    /// Whether the desktop's `Changed` for `xid` waits for the release of the button that is down on it, as the word
    /// that ends the guess ([`first_place`](Self::first_place)); the newest one counts. Not while the client moves the
    /// window itself (`begin_move`).
    pub(super) fn place_waits(&mut self, xid: Window, rect: Rect, flags: u32, wire: u32) -> bool {
        let Some(sync) = self.sync.as_ref() else {
            return false;
        };
        if self.held_on != Some(xid) || self.moving == Some(xid) || self.guess != Some(xid) {
            return false;
        }
        let Some(&show) = sync.shows.get(&xid) else {
            return false;
        };
        self.first_place = Some(Held::Geometry {
            xid,
            show,
            rect,
            flags,
            wire,
        });
        true
    }

    /// The last button came up, or the client moves the window itself: the report that waited is worked.
    pub(super) fn first_place(&mut self) {
        if let Some(h) = self.first_place.take() {
            self.take_held(vec![h]);
        }
    }
}

#[cfg(all(test, feature = "gnome"))]
mod tests {
    use std::time::Duration;

    use wayland_client::Dispatch;
    use wayland_client::protocol::wl_pointer;
    use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event as XEvent;
    use x11rb::protocol::composite::{self, ConnectionExt as _};
    use x11rb::protocol::xinput::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, EventMask,
        GrabMode, GrabStatus, PropMode, Window,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::super::State;
    use super::super::away::tests::{
        On, bed as engine, cursor, done, enter, leave, motion, place, pointer, press,
    };
    use super::super::testbed::Bed;
    use super::super::testbed::tests::{new_layout, set_sync_scale, show_of};
    use crate::xvfb::decor::Painter;
    use crate::xvfb::winsync::{Event, MonitorInfo, Rect, Request, WindowState, st};
    use crate::xvfb::wmfacts::{Fact, What};

    /// How the desktop says where a window is: the extension's report of it, or its answer about all windows (after it
    /// came back, or when the window sync begins).
    #[derive(Clone, Copy, Debug)]
    enum Word {
        Report,
        Snapshot,
    }

    /// A bed with the window sync on, for a monitor scaled by `scale`, whose windows have the bridge's title bar if
    /// `framed`.
    fn synced(on: On, scale: f64, framed: bool) -> Option<Bed> {
        let mut bed = engine(on)?;
        if framed {
            bed.state.decor = Some(Painter::load(true, false).ok()?);
            (bed.state.decorations, bed.state.yaru, bed.state.dark) = (true, true, false);
        }
        let whole = scale.ceil() as u32;
        set_sync_scale(&mut bed, whole);
        let s = bed.state.sync.as_mut().unwrap();
        (s.available, s.on) = (true, true);
        s.geo.set_scale(whole);
        let area = Rect::new(0, 0, 640, 480);
        s.monitors = Some(vec![MonitorInfo {
            index: 0,
            rect: area,
            work_area: area,
            scale,
            primary: true,
        }]);
        bed.state.announce_wm().unwrap();
        Some(bed)
    }

    /// Where the desktop has the window, in X pixels. The core pointer, in the middle of the screen, is not in it: the X
    /// server would keep the reverse pointer's core crossings from the client.
    const PLACE: (i16, i16) = (300, 20);

    /// A shown window of 200x150 X pixels, which X has at 100,100 (below its title bar), and of whose place the desktop
    /// has said nothing. The client hears of the pointer in it, and of its place.
    fn shown(bed: &mut Bed) -> Window {
        let w = bed.window((100, 100, 200, 150), false, &[]);
        bed.client.sync().unwrap();
        (bed.state.x)
            .composite_redirect_window(w, composite::Redirect::MANUAL)
            .unwrap()
            .check()
            .unwrap();
        bed.settle();
        bed.painted(w);
        bed.settle();
        assert_eq!(bed.state.frame_of(w).is_framed(), bed.state.decorations);
        let mask = EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::POINTER_MOTION
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::STRUCTURE_NOTIFY;
        let aux = ChangeWindowAttributesAux::new().event_mask(mask);
        bed.client.change_window_attributes(w, &aux).unwrap();
        heard(bed);
        w
    }

    /// What the client heard since the last time: the pointer's events with their place in the window, and "at" with
    /// each place the X server gave the window.
    fn heard(bed: &Bed) -> Vec<(&'static str, i16, i16)> {
        bed.client.sync().unwrap();
        let mut out = Vec::new();
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            let sent = ev.sent_event();
            out.push(match ev {
                XEvent::EnterNotify(e) => ("enter", e.event_x, e.event_y),
                XEvent::LeaveNotify(e) => ("leave", e.event_x, e.event_y),
                XEvent::MotionNotify(e) => ("motion", e.event_x, e.event_y),
                XEvent::ButtonPress(e) => ("press", e.event_x, e.event_y),
                XEvent::ButtonRelease(e) => ("release", e.event_x, e.event_y),
                XEvent::ConfigureNotify(e) if !sent => ("at", e.x, e.y),
                _ => continue,
            });
        }
        out
    }

    fn kinds(heard: &[(&'static str, i16, i16)]) -> Vec<&'static str> {
        heard.iter().map(|e| e.0).collect()
    }

    /// The desktop has the window's content at X pixel (`x`, `y`) of the X screen.
    fn say(bed: &mut Bed, w: Window, word: Word, at: (i16, i16), wire: u32, flags: u32) {
        let scale = bed.state.scale();
        say_at(bed, w, word, scale, at, wire, flags);
    }

    /// [`say`] in the layout whose S is `scale`.
    fn say_at(
        bed: &mut Bed,
        w: Window,
        word: Word,
        scale: u32,
        (x, y): (i16, i16),
        wire: u32,
        flags: u32,
    ) {
        let s = scale as i32;
        let (x, y) = (i32::from(x), i32::from(y));
        let (x, y, width, height) =
            (bed.state.frame_of(w)).window_rect(x / s, y / s, 200 / s, 150 / s);
        let (show, rect) = (show_of(bed, w), Rect::new(x, y, width, height));
        let (monitor, workspace, serial) = (0, 0, wire);
        bed.state.sync_event_from(match word {
            Word::Report => Event::Changed {
                xid: w,
                show,
                rect,
                monitor,
                workspace,
                flags,
                serial,
                wire,
            },
            Word::Snapshot => {
                let window = WindowState {
                    xid: w,
                    show,
                    rect,
                    monitor,
                    workspace,
                    flags,
                    serial,
                    shown: true,
                };
                Event::State(vec![window], wire)
            }
        });
    }

    /// Point (`x`, `y`) of `w`'s content as wl_pointer gives it, on the window's surface.
    fn on(bed: &Bed, w: Window, (x, y): (f64, f64)) -> (f64, f64) {
        let (ox, oy) = bed.state.frame_of(w).content_origin();
        (x + f64::from(ox), y + f64::from(oy))
    }

    fn x_at(bed: &Bed, w: Window) -> (i16, i16) {
        let g = bed.client.get_geometry(w).unwrap().reply().unwrap();
        (g.x, g.y)
    }

    /// The reverse pointer's place on the root.
    fn x_pointer(bed: &Bed) -> (i32, i32) {
        let (x, y, _) = place(bed, bed.state.devs.pointer);
        (x, y)
    }

    fn click(bed: &mut Bed) -> Vec<(&'static str, i16, i16)> {
        press(bed, true);
        press(bed, false);
        done(bed);
        heard(bed)
    }

    /// What a change of the desktop's layout is to the bridge.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Layout {
        /// Another S.
        Scale,
        /// The same S, with the window sync off for a moment (the layout and the X screen did not fit).
        Same,
    }

    /// The desktop has a new layout, stamped 10. Before the bridge has asked for it, `early` comes: a report of `w`,
    /// which waits for the answer. The S from then on.
    fn relaid(bed: &mut Bed, w: Window, layout: Layout, early: Option<(i16, i16)>) -> i16 {
        let s = if bed.state.scale() == 1 { 2 } else { 1 };
        match layout {
            Layout::Scale => {
                bed.state.sync_event_from(Event::MonitorsChanged(10));
                if let Some(at) = early {
                    say_at(bed, w, Word::Report, s, at, 11, 0);
                }
                new_layout(bed, s);
            }
            Layout::Same => {
                bed.state.sync_turn(false);
                bed.state.sync_turn(true);
            }
        }
        assert!(bed.state.synced());
        bed.state.scale() as i16
    }

    /// Hears every raw motion of the master pointers: a motion to where the pointer is comes as nothing else.
    fn raw_motions(bed: &Bed) -> RustConnection {
        let c = bed.connect();
        c.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        let raw = xinput::EventMask {
            deviceid: 1, // XIAllMasterDevices
            mask: vec![xinput::XIEventMask::RAW_MOTION],
        };
        c.xinput_xi_select_events(bed.root, &[raw]).unwrap();
        c.sync().unwrap();
        c
    }

    /// Each engine's way to X, at the scales 1, 2 and 1.25, with and without a title bar of the bridge's: `f` with a
    /// window the pointer has entered at 60,40 of its content (logical), and that place as X pixels.
    fn each(f: impl Fn(&str, &mut Bed, Window, (i16, i16))) {
        for (i, scale) in (0..12).map(|i| (i, [1.0, 2.0, 1.25][i / 4])) {
            let (engine, framed) = (if i & 1 == 0 { On::Stock } else { On::Seat }, i & 2 != 0);
            let Some(mut bed) = synced(engine, scale, framed) else {
                continue;
            };
            let what = format!("{engine:?}, scale {scale}, framed: {framed}");
            let w = shown(&mut bed);
            let at = on(&bed, w, (60.0, 40.0));
            enter(&mut bed, w, at);
            done(&mut bed);
            let s = bed.state.scale() as i16;
            let p = (60 * s, 40 * s);
            assert_eq!(heard(&bed).last(), Some(&("motion", p.0, p.1)), "{what}");
            f(&what, &mut bed, w, p);
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        }
    }

    /// The pointer came before the desktop's first word on where the window is: when that moves the X window, the X
    /// pointer goes along, and a click with no motion before it reaches the window where the pointer is on it. The core
    /// pointer, which a VNC server drives the desktop with, stays.
    #[test]
    fn the_first_word_on_a_windows_place_takes_the_pointer_along() {
        for word in [Word::Report, Word::Snapshot] {
            each(|what, bed, w, (px, py)| {
                let what = format!("{what}, {word:?}");
                let core = place(bed, 2);
                say(bed, w, word, PLACE, 1, 0);
                done(bed);
                assert_eq!(x_at(bed, w), PLACE, "{what}");
                let h = heard(bed);
                assert_eq!(
                    kinds(&h),
                    ["at", "leave", "enter", "motion"],
                    "{what}: {h:?}"
                );
                assert_eq!(h[2..], [("enter", px, py), ("motion", px, py)], "{what}");
                assert_eq!(
                    click(bed),
                    [("press", px, py), ("release", px, py)],
                    "{what}"
                );
                assert_eq!(place(bed, 2), core, "{what}: the core pointer");
            });
        }
    }

    /// The desktop moves the window under the resting pointer once it has said where it is: the X pointer stays where
    /// the desktop's is, and the program hears of no motion, as on GNOME's own Xwayland. The same when the first word
    /// is the place that X has.
    #[test]
    fn a_word_that_ends_no_guess_moves_no_pointer() {
        for word in [Word::Report, Word::Snapshot] {
            each(|what, bed, w, (px, py)| {
                let what = format!("{what}, {word:?}");
                let (before, (x, y)) = (x_pointer(bed), x_at(bed, w));
                say(bed, w, word, (x, y), 1, 0);
                done(bed);
                assert_eq!(heard(bed), [], "{what}: where X has it");
                let (x, y) = (x - 20, y - 10);
                say(bed, w, word, (x, y), 2, 0);
                done(bed);
                assert_eq!(heard(bed), [("at", x, y)], "{what}: moved under it");
                assert_eq!(x_pointer(bed), before, "{what}");
                let (px, py) = (px + 20, py + 10);
                assert_eq!(
                    click(bed),
                    [("press", px, py), ("release", px, py)],
                    "{what}"
                );
            });
        }
    }

    /// The scale or the layout changes under a resting pointer, and the desktop has the window at another place in it:
    /// the first word since then, but not on the place. The X pointer stays, the program hears of no motion, and the
    /// click is where the X pointer is on the window, as on GNOME's own Xwayland. The place was known since a word that
    /// took the pointer along, or since one that moved nothing.
    #[test]
    fn a_new_scale_or_layout_takes_no_resting_pointer_along() {
        for (layout, there) in [
            (Layout::Scale, false),
            (Layout::Scale, true),
            (Layout::Same, false),
            (Layout::Same, true),
        ] {
            each(|what, bed, w, (px, py)| {
                let what = format!("{what}, {layout:?}, known where X had it: {there}");
                let known = if there { x_at(bed, w) } else { PLACE };
                say(bed, w, Word::Report, known, 1, 0);
                done(bed);
                assert_eq!(x_at(bed, w), known, "{what}");
                heard(bed);
                let (raw, before) = (raw_motions(bed), x_pointer(bed));
                // (whole logical pixels at either S)
                let to = (known.0 - 20, (known.1 - 10) & !1);
                relaid(bed, w, layout, Some(to));
                if layout == Layout::Same {
                    say(bed, w, Word::Snapshot, to, 11, 0);
                }
                done(bed);
                assert_eq!(heard(bed), [("at", to.0, to.1)], "{what}");
                raw.sync().unwrap();
                let raw = raw.poll_for_event().unwrap();
                assert!(raw.is_none(), "{what}: {raw:?}");
                assert_eq!(x_pointer(bed), before, "{what}");
                let (px, py) = (px + 20, py + known.1 - to.1);
                assert_eq!(
                    click(bed),
                    [("press", px, py), ("release", px, py)],
                    "{what}"
                );
            });
        }
    }

    /// The pointer moves after such a change and before the desktop says where the window is now: that is a guess
    /// again, and the word takes the pointer along.
    #[test]
    fn a_motion_after_a_new_scale_or_layout_is_a_guess() {
        for layout in [Layout::Scale, Layout::Same] {
            each(|what, bed, w, _| {
                let what = format!("{what}, {layout:?}");
                say(bed, w, Word::Report, PLACE, 1, 0);
                done(bed);
                let s = relaid(bed, w, layout, None);
                done(bed);
                let to = on(bed, w, (65.0, 45.0));
                motion(bed, to);
                done(bed);
                let (px, py) = (65 * s, 45 * s);
                assert_eq!(heard(bed).last(), Some(&("motion", px, py)), "{what}");
                say(bed, w, Word::Snapshot, (80, 90), 11, 0);
                done(bed);
                assert_eq!(x_at(bed, w), (80, 90), "{what}");
                assert_eq!(heard(bed).last(), Some(&("motion", px, py)), "{what}");
                assert_eq!(
                    click(bed),
                    [("press", px, py), ("release", px, py)],
                    "{what}"
                );
            });
        }
    }

    /// With a button down over such a change, a word on a window of known place is worked at once, as any later one.
    #[test]
    fn a_word_after_a_new_scale_or_layout_does_not_wait_for_a_release() {
        for layout in [Layout::Scale, Layout::Same] {
            each(|what, bed, w, _| {
                say(bed, w, Word::Report, PLACE, 1, 0);
                press(bed, true);
                done(bed);
                relaid(bed, w, layout, None);
                say(bed, w, Word::Report, (80, 90), 11, 0);
                assert!(bed.state.first_place.is_none(), "{what}, {layout:?}");
                let desk = bed.state.sync.as_ref().unwrap().geo.desk(w);
                assert!(desk.is_some(), "{what}, {layout:?}");
            });
        }
    }

    /// A first word that waits for the release is in the layout from before such a change: at the release the window
    /// does not go there. The desktop's answer about the new layout has its place. It takes the pointer along, but not
    /// at another S, in which the position on the window that the pointer had is another point. (On the seat its thread
    /// writes the release later than the bridge asks X for the move.)
    #[test]
    fn a_first_word_that_waits_ends_with_its_layout() {
        for layout in [Layout::Scale, Layout::Same] {
            each(|what, bed, w, (px, py)| {
                let (what, at) = (format!("{what}, {layout:?}"), x_at(bed, w));
                press(bed, true);
                say(bed, w, Word::Report, PLACE, 1, 0);
                relaid(bed, w, layout, None);
                if let Some(r) = bed.state.seat_route.as_ref() {
                    r.seat().stall(Duration::from_millis(100));
                }
                press(bed, false);
                bed.state.x.sync().unwrap();
                assert_eq!(x_at(bed, w), at, "{what}");
                // (at once: the compositor has not taken the surface at the new S yet)
                say(bed, w, Word::Snapshot, (80, 90), 11, 0);
                done(bed);
                assert_eq!(x_at(bed, w), (80, 90), "{what}");
                let h = heard(bed);
                if layout == Layout::Scale {
                    assert!(!kinds(&h).contains(&"motion"), "{what}: {h:?}");
                    return;
                }
                let clicked = [("press", px, py), ("release", px, py)];
                assert_eq!(h[..2], clicked, "{what}: {h:?}");
                assert_eq!(h.last(), Some(&("motion", px, py)), "{what}: {h:?}");
                assert_eq!(click(bed), clicked, "{what}");
            });
        }
    }

    /// The first word on the window's place moves the X window and not the X pointer in these states.
    #[test]
    fn the_pointer_is_not_taken_along_when_it_is_not_the_bridges_to_move() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum When {
            /// The user moves or resizes the window on the desktop.
            Moved,
            /// A press on the title bar.
            TitleBar,
            /// A client's menu, and a drag of a client's.
            Grabbed,
            /// A client confines the pointer to the window.
            Confined,
            /// Mouse-look.
            Locked,
            /// A client has warped the hidden pointer, and the bridge has not heard of it.
            Warped,
            /// A client has warped the pointer, and the bridge knows.
            Known,
            /// The pointer left for a drag of the desktop's, or for another client.
            Left,
            /// It is on another window, which X has at the same place.
            Another,
            /// The window is shown on an emulated mode.
            Emulated,
        }
        use When::*;
        for engine in [On::Stock, On::Seat] {
            for when in [
                Moved, TitleBar, Grabbed, Confined, Locked, Warped, Known, Left, Another, Emulated,
            ] {
                let what = format!("{engine:?}, {when:?}");
                let Some(mut bed) = synced(engine, 1.0, false) else {
                    continue;
                };
                let bed = &mut bed;
                let mut w = shown(bed);
                let rev = bed.state.devs.pointer;
                let mut flags = 0;
                if when == Emulated {
                    let mode = bed.atom(b"_XWLBRIDGE_EMULATED_MODE");
                    let value = [0, 0, 640, 480, 200, 150];
                    (bed.client)
                        .change_property32(PropMode::REPLACE, w, mode, AtomEnum::CARDINAL, &value)
                        .unwrap();
                    bed.settle();
                    assert!(bed.state.windows[&w].present.is_some(), "{what}");
                }
                enter(bed, w, (60.0, 40.0));
                done(bed);
                match when {
                    Moved => flags = st::USER,
                    TitleBar => bed.state.frame_buttons.push(0x110),
                    Grabbed => {
                        let how = GrabMode::ASYNC;
                        let grab = (bed.client).xinput_xi_grab_device(
                            w,
                            x11rb::CURRENT_TIME,
                            x11rb::NONE,
                            rev,
                            how,
                            how,
                            xinput::GrabOwner::OWNER,
                            &[],
                        );
                        assert_eq!(grab.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
                    }
                    Confined => {
                        let c = &bed.client;
                        c.xinput_xi_set_client_pointer(x11rb::NONE, rev).unwrap();
                        let (mask, how) = (EventMask::NO_EVENT, GrabMode::ASYNC);
                        let grab = c.grab_pointer(true, w, mask, how, how, w, x11rb::NONE, 0u32);
                        assert_eq!(grab.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
                    }
                    Locked => {
                        cursor(bed, true);
                        bed.state.lock_pointer(w, false);
                        assert!(bed.state.lock.is_some(), "{what}");
                    }
                    Warped | Known => {
                        cursor(bed, when == Warped);
                        (bed.client)
                            .xinput_xi_warp_pointer(
                                x11rb::NONE,
                                bed.root,
                                0,
                                0,
                                0,
                                0,
                                200 << 16,
                                150 << 16,
                                rev,
                            )
                            .unwrap();
                        bed.client.sync().unwrap();
                        if when == Known {
                            let (client, time) = (0, 0);
                            let what = What::XiWarpPointer {
                                deviceid: rev,
                                src: x11rb::NONE,
                                dst: bed.root,
                                src_x: 0,
                                src_y: 0,
                                src_width: 0,
                                src_height: 0,
                                dst_x: 200 << 16,
                                dst_y: 150 << 16,
                            };
                            bed.state.warp_fact(&Fact { client, time, what });
                            assert_eq!(bed.state.last_pos, Some((200, 150)));
                        }
                    }
                    Left => leave(bed, w),
                    Another => w = shown(bed),
                    Emulated => {}
                }
                let c = raw_motions(bed);
                done(bed);
                heard(bed);
                c.sync().unwrap();
                while c.poll_for_event().unwrap().is_some() {}
                let (before, last) = (x_pointer(bed), bed.state.last_pos);
                say(bed, w, Word::Report, PLACE, 1, flags);
                done(bed);
                let to = if when == Emulated { (100, 100) } else { PLACE };
                assert_eq!(x_at(bed, w), to, "{what}");
                let h = heard(bed);
                if when == Confined {
                    // (the X server keeps the pointer in the window itself)
                    assert_eq!(bed.state.last_pos, last, "{what}");
                } else {
                    assert_eq!(x_pointer(bed), before, "{what}");
                    assert!(!kinds(&h).contains(&"motion"), "{what}: {h:?}");
                    c.sync().unwrap();
                    let raw = c.poll_for_event().unwrap();
                    assert!(raw.is_none(), "{what}: {raw:?}");
                }
            }
        }
    }

    /// The first word comes while a button is down on the window: the click ends where it began, a drag goes on in the
    /// window, and then the window goes to its place, with the pointer. The newest word counts. A click of a VNC
    /// server's viewer into a window of the server's own is one too: the desktop has the button down. (On the seat its
    /// thread writes the release later than the bridge asks X for the move.)
    #[test]
    fn a_first_word_during_a_click_waits_for_the_release() {
        each(|what, bed, w, (px, py)| {
            press(bed, true);
            done(bed);
            assert_eq!(heard(bed), [("press", px, py)], "{what}");
            say(bed, w, Word::Report, (280, 10), 1, 0);
            say(bed, w, Word::Report, PLACE, 2, 0);
            done(bed);
            assert_eq!(heard(bed), [], "{what}: nothing with the button down");
            let to = on(bed, w, (65.0, 45.0));
            motion(bed, to);
            done(bed);
            let s = px / 60;
            let (px, py) = (65 * s, 45 * s);
            assert_eq!(heard(bed), [("motion", px, py)], "{what}: a drag");
            if let Some(r) = bed.state.seat_route.as_ref() {
                r.seat().stall(Duration::from_millis(100));
            }
            press(bed, false);
            done(bed);
            let h = heard(bed);
            assert_eq!(
                h[..2],
                [("release", px, py), ("at", PLACE.0, PLACE.1)],
                "{what}: {h:?}"
            );
            assert_eq!(h.last(), Some(&("motion", px, py)), "{what}: {h:?}");
            assert_eq!(x_at(bed, w), PLACE, "{what}");
            assert_eq!(
                click(bed),
                [("press", px, py), ("release", px, py)],
                "{what}"
            );
        });
    }

    /// The pointer leaves the window with that button down (the desktop took it): the window goes to its place, and the
    /// pointer does not go back into it.
    #[test]
    fn a_first_word_during_a_press_that_ends_with_a_leave_moves_the_window_alone() {
        each(|what, bed, w, (px, py)| {
            press(bed, true);
            say(bed, w, Word::Report, PLACE, 1, 0);
            leave(bed, w);
            done(bed);
            assert_eq!(x_at(bed, w), PLACE, "{what}");
            let h = heard(bed);
            assert_eq!(
                kinds(&h),
                ["press", "release", "at", "leave"],
                "{what}: {h:?}"
            );
            assert_eq!(h[1], ("release", px, py), "{what}");
        });
    }

    /// A client that moves its window itself with the button down has the desktop follow at once, as before.
    #[test]
    fn a_first_word_does_not_wait_while_the_client_moves_its_window() {
        for later in [false, true] {
            each(|what, bed, w, _| {
                let what = format!("{what}, the word after the move: {later}");
                press(bed, true);
                done(bed);
                let word = |bed: &mut Bed| say(bed, w, Word::Report, PLACE, 1, 0);
                if !later {
                    word(bed);
                }
                let aux = ConfigureWindowAux::new().x(120).y(110);
                bed.client.configure_window(w, &aux).unwrap();
                done(bed);
                if later {
                    word(bed);
                    done(bed);
                }
                bed.state.sync_send(w);
                let asked = |r: &Request| matches!(r, Request::MoveResize { xid, .. } if *xid == w);
                let sync = bed.state.sync.as_ref().unwrap();
                assert!(
                    later || sync.sent.iter().any(asked),
                    "{what}: {:?}",
                    sync.sent
                );
                assert!(sync.geo.desk(w).is_some(), "{what}");
            });
        }
    }

    /// The enter is worked, then the first word, and then the motion that mutter sends with the enter, to the same
    /// place and with the mouse's relative motion: the X pointer is where the desktop's is, not that much further.
    #[test]
    fn the_enters_own_motion_after_the_first_word_moves_the_pointer_no_further() {
        let Some(mut bed) = synced(On::Seat, 1.0, false) else {
            return;
        };
        let w = shown(&mut bed);
        let (surface_x, surface_y) = (60.0, 40.0);
        let surface = bed.state.windows[&w].surface.clone();
        let serial = 10;
        pointer(
            &mut bed,
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            },
        );
        say(&mut bed, w, Word::Report, PLACE, 1, 0);
        let time = 1;
        pointer(
            &mut bed,
            wl_pointer::Event::Motion {
                time,
                surface_x,
                surface_y,
            },
        );
        let relative = bed
            .state
            .relative_pointer
            .clone()
            .expect("a relative pointer");
        Dispatch::<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()>::event(
            &mut bed.state as &mut State,
            &relative,
            zwp_relative_pointer_v1::Event::RelativeMotion {
                utime_hi: 0,
                utime_lo: 1000,
                dx: 30.0,
                dy: 20.0,
                dx_unaccel: 30.0,
                dy_unaccel: 20.0,
            },
            &(),
            &bed.wl,
            &bed.qh,
        );
        pointer(&mut bed, wl_pointer::Event::Frame);
        done(&mut bed);
        assert_eq!(x_pointer(&bed), (360, 60));
        heard(&bed);
        assert_eq!(click(&mut bed), [("press", 60, 40), ("release", 60, 40)]);
    }
}
