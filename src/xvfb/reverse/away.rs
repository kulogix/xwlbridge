//! The desktop's pointer on none of the shown windows: the X pointer leaves
//! them too, without moving.
//!
//! On GNOME's own Xwayland a `wl_pointer.leave` puts the X pointer's sprite
//! on the root window where it stands (`pointer_handle_leave`, then
//! `sprite_check_lost_focus` in `CheckMotion`, hw/xwayland/xwayland-input.c):
//! the X window under it gets its LeaveNotify, core and XI2, with the place
//! the pointer last had in it, and the next `wl_pointer.enter` its
//! EnterNotify. Without that an app keeps its hover highlight and its tooltip
//! while the pointer is on another app. Here it is done per engine:
//!
//! - `-engine xwayland`: the bridge's Xwayland gets the same `leave` on its
//!   Wayland seat. A rootful one does not look at once (`xwl_screen->rootless`),
//!   but at the next change of the window tree: the bridge maps and unmaps
//!   its own window off the screen. While the seat is away nothing that
//!   happens under the pointer's old place reaches a client, as on GNOME, and
//!   on 24.1.10 no XTest input on that pointer does either: the tray's clicks
//!   on X status icons borrow the seat (`wlhost::Seat::lend`). So that the
//!   leave holds on every Xwayland, its relative pointer has the last event
//!   before it (`wlhost`), and on one before 24.1.10 the X pointer is at the
//!   new place before the next enter (`wlhost::enter_looks_back`).
//! - The stock engines (Xvfb, Xvnc) have no such state: the bridge maps the
//!   *cover*, an InputOnly window of its own one pixel wide, under the
//!   pointer and on top. The crossing is the X server's own, in mode Normal
//!   and at the same place; its detail is Nonlinear (the cover is a sibling)
//!   where GNOME's is Ancestor (the root is the parent), which no toolkit
//!   tells apart. The bridge's own raises go below the cover meanwhile. When
//!   the pointer gets into a shown window all the same (one that raises
//!   itself, a client's warp), the cover goes back on top at the pointer
//!   (`cover_event`). A click of the tray's on an X status icon moves it too:
//!   the icon goes below every window after the click, so a shown window at
//!   that place gets the pointer, and hears an EnterNotify and a LeaveNotify.
//!
//! The pointer is back with the next motion the bridge sends (`fake_motion`),
//! so an app gets one EnterNotify, at the place the pointer comes in.
//! `-showscreen` has one window for the whole X screen and keeps the pointer
//! where it is, as a rootful Xwayland does.

use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use super::State;
use crate::xvfb::AnyError;

/// How often the cover goes back on top in one absence: a client that keeps
/// itself on top wins then.
const COVER_RAISES: u32 = 16;

/// Where the X pointer is while the desktop's is on none of our windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Away {
    /// The Wayland seat left the X screen's surface.
    Seat,
    /// Under the cover, there since request `since`, which went back on top
    /// `raises` times.
    Cover { since: u64, raises: u32 },
}

/// The cover: InputOnly, override-redirect, off the screen and unmapped.
pub(super) fn cover(x: &RustConnection, root: Window) -> Result<Window, AnyError> {
    let w = x.generate_id()?;
    x.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        w,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().override_redirect(1),
    )?;
    Ok(w)
}

impl State {
    /// The desktop's pointer left our windows: the X pointer leaves them
    /// where it stands. Nothing while a button is held (a drag's X source
    /// has the pointer's grab until the drag ends) or while a touch point or
    /// a pen drives the pointer.
    pub(super) fn pointer_away(&mut self) {
        if self.away.is_some()
            || self.screen_mode()
            || self.pointer_on.is_some()
            || !self.buttons_down.is_empty()
            || self.touch_emulating.is_some()
            || self.tool_on.is_some()
        {
            return;
        }
        let Some(at) = self.last_pos else {
            return; // never on our windows so far
        };
        if self.on_seat() {
            self.seat_leave();
            // (Xwayland looks where the pointer is at a map and an unmap)
            self.map_cover();
            let _ = self.x.unmap_window(self.cover);
            self.x_requests_sent();
            self.away = Some(Away::Seat);
        } else {
            // where the X pointer is: a hidden cursor's client may have
            // warped it since the last motion
            let at = if self.lock.is_some() || self.cursor.as_ref().is_some_and(|c| c.blank) {
                self.query_pointer().unwrap_or(at)
            } else {
                at
            };
            self.place_cover(at);
            let since = self.map_cover();
            self.away = Some(Away::Cover { since, raises: 0 });
        }
        let _ = self.x.flush();
    }

    /// Maps the cover, which moves the reverse pointer to another window: the
    /// crossings' fixer hears of it as of a motion (`fake_motion`). The
    /// request's number.
    fn map_cover(&mut self) -> u64 {
        self.crossing.refresh(&self.x);
        self.crossing.moving();
        let Ok(c) = self.x.map_window(self.cover) else {
            return 0;
        };
        let seq = c.sequence_number();
        self.crossing.moved_by(seq);
        if let Ok(n) = self.x.no_operation() {
            n.ignore_error();
        }
        seq
    }

    fn place_cover(&self, (x, y): (i16, i16)) {
        let _ = self.x.configure_window(
            self.cover,
            &ConfigureWindowAux::new()
                .x(i32::from(x))
                .y(i32::from(y))
                .stack_mode(StackMode::ABOVE),
        );
    }

    /// The bridge's motion went out: the pointer is in a window again (on the
    /// seat, the motion came after the enter: `seat_motion`).
    pub(super) fn pointer_moved(&mut self) {
        if let Some(Away::Cover { .. }) = self.away {
            let _ = self.x.unmap_window(self.cover);
            self.came_back();
        }
    }

    /// The desktop's pointer entered a shown window, and no motion went to X
    /// for it (mouse-look keeps the X pointer where it is): back where it
    /// was.
    pub(super) fn pointer_back(&mut self) {
        match self.away {
            None => {}
            Some(Away::Cover { .. }) => {
                self.pointer_moved();
                let _ = self.x.flush();
            }
            Some(Away::Seat) => {
                let at = self.query_pointer().or(self.last_pos).unwrap_or((0, 0));
                self.seat_motion(at.0, at.1);
            }
        }
    }

    /// The X cursor is a window's again: it is read once the dispatch is
    /// over (while the pointer was away it was the root's, which is not
    /// taken: the last window's is shown until then).
    pub(super) fn came_back(&mut self) {
        self.away = None;
        self.cursor_due = true;
    }

    /// Puts `w` on top of X's stacking: right below the cover while that is
    /// up (first on top itself: a client's window may be over it), so that
    /// `w` does not get the pointer. The request's number.
    pub(super) fn raise_x(&self, w: Window) -> Option<u64> {
        let mut aux = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
        if let Some(Away::Cover { .. }) = self.away {
            self.x.configure_window(self.cover, &aux).ok()?;
            aux = aux.sibling(self.cover).stack_mode(StackMode::BELOW);
        }
        Some(self.x.configure_window(w, &aux).ok()?.sequence_number())
    }

    /// An X event of the cover's (true: nobody else's), or one that may put
    /// a window over it.
    pub(super) fn cover_event(&mut self, ev: &Event, seq: u64) -> bool {
        match ev {
            Event::CreateNotify(e) if e.parent == self.root && e.window != self.cover => {
                // on top of the stacking, and not mapped yet: when it is, the
                // cover is above it
                if let Some(Away::Cover { .. }) = self.away {
                    let _ = self.x.configure_window(
                        self.cover,
                        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                    );
                    let _ = self.x.flush();
                }
                false
            }
            // (selected on every top-level: `crossing::Fixer`)
            Event::XinputEnter(e)
                if e.deviceid == self.devs.pointer && self.windows.contains_key(&e.event) =>
            {
                self.cover_again(seq, ((e.root_x >> 16) as i16, (e.root_y >> 16) as i16));
                false
            }
            Event::MapNotify(e) => e.window == self.cover,
            Event::UnmapNotify(e) => e.window == self.cover,
            Event::ConfigureNotify(e) => e.window == self.cover,
            _ => false,
        }
    }

    /// The X pointer got into a shown window at `at`, not by the bridge: on
    /// GNOME's Xwayland it stays on the root then, so the cover goes back on
    /// top where the pointer is.
    fn cover_again(&mut self, seq: u64, at: (i16, i16)) {
        let Some(Away::Cover { since, raises }) = self.away else {
            return;
        };
        if seq < since || raises >= COVER_RAISES {
            return;
        }
        self.away = Some(Away::Cover {
            since,
            raises: raises + 1,
        });
        self.place_cover(at);
        let _ = self.x.flush();
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use wayland_client::protocol::wl_pointer;
    use wayland_client::{Dispatch, WEnum};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xfixes::ConnectionExt as _;
    use x11rb::protocol::xinput::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{
        ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
        CreateWindowAux, EventMask, GrabMode, GrabStatus, Rectangle, StackMode, Window,
        WindowClass,
    };
    use x11rb::protocol::xtest;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::super::testbed::Bed;
    use super::super::{Canvas, CursorImage, blank_cursor};
    use super::Away;

    /// The engines' beds: Xvfb (the cover) and -engine xwayland (the seat).
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(in crate::xvfb::reverse) enum On {
        Stock,
        Seat,
    }

    pub(in crate::xvfb::reverse) fn bed(on: On) -> Option<Bed> {
        let bed = match on {
            On::Stock => Bed::new(true, []),
            On::Seat => Bed::on_xwayland_as(true),
        };
        if bed.is_none() {
            eprintln!("skipped: no X server for {on:?} here");
        }
        bed
    }

    pub(in crate::xvfb::reverse) fn pointer(bed: &mut Bed, ev: wl_pointer::Event) {
        let p = bed.state.pointer.clone().expect("the bridge has a pointer");
        Dispatch::<wl_pointer::WlPointer, ()>::event(&mut bed.state, &p, ev, &(), &bed.wl, &bed.qh);
    }

    /// mutter's enter: with the motion to the same place in its frame.
    pub(in crate::xvfb::reverse) fn enter(
        bed: &mut Bed,
        w: Window,
        (surface_x, surface_y): (f64, f64),
    ) {
        let surface = bed.state.windows[&w].surface.clone();
        pointer(
            bed,
            wl_pointer::Event::Enter {
                serial: 10,
                surface,
                surface_x,
                surface_y,
            },
        );
        motion(bed, (surface_x, surface_y));
    }

    pub(in crate::xvfb::reverse) fn motion(bed: &mut Bed, (surface_x, surface_y): (f64, f64)) {
        pointer(
            bed,
            wl_pointer::Event::Motion {
                time: 1,
                surface_x,
                surface_y,
            },
        );
        pointer(bed, wl_pointer::Event::Frame);
    }

    pub(in crate::xvfb::reverse) fn leave(bed: &mut Bed, w: Window) {
        let surface = bed.state.windows[&w].surface.clone();
        pointer(
            bed,
            wl_pointer::Event::Leave {
                serial: 11,
                surface,
            },
        );
        pointer(bed, wl_pointer::Event::Frame);
    }

    pub(in crate::xvfb::reverse) fn press(bed: &mut Bed, pressed: bool) {
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        pointer(
            bed,
            wl_pointer::Event::Button {
                serial: 12,
                time: 2,
                button: 0x110,
                state: WEnum::Value(state),
            },
        );
        pointer(bed, wl_pointer::Event::Frame);
    }

    /// The bridge's cursor image, as `run` makes it, hidden or not.
    pub(in crate::xvfb::reverse) fn cursor(bed: &mut Bed, blank: bool) {
        let compositor = bed.state.compositor.as_ref().expect("a compositor");
        let surface = bed.state.surfaces.create(compositor, &bed.qh, 0);
        bed.state.cursor = Some(CursorImage {
            surface,
            buffer: None,
            hot: (0, 0),
            scale: 1,
            image: None,
            serial: 0,
            blank,
        });
    }

    /// An X cursor of the client's: `glyph` of the cursor font, or an empty
    /// one (as a game hides it).
    pub(in crate::xvfb::reverse) fn x_cursor(bed: &Bed, glyph: Option<u16>) -> u32 {
        let (c, x) = (bed.client.generate_id().unwrap(), &bed.client);
        if let Some(glyph) = glyph {
            let font = x.generate_id().unwrap();
            x.open_font(font, b"cursor").unwrap();
            x.create_glyph_cursor(c, font, font, glyph, glyph + 1, 0, 0, 0, 65535, 0, 0)
                .unwrap();
        } else {
            let (pix, gc) = (x.generate_id().unwrap(), x.generate_id().unwrap());
            x.create_pixmap(1, pix, bed.root, 1, 1).unwrap();
            x.create_gc(gc, pix, &CreateGCAux::new().foreground(0))
                .unwrap();
            let dot = Rectangle {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            };
            x.poly_fill_rectangle(pix, gc, &[dot]).unwrap();
            x.create_cursor(c, pix, pix, 0, 0, 0, 0, 0, 0, 0, 0)
                .unwrap();
        }
        c
    }

    /// `w`'s X cursor.
    pub(in crate::xvfb::reverse) fn set_cursor(bed: &Bed, w: Window, cursor: u32) {
        bed.client
            .change_window_attributes(w, &ChangeWindowAttributesAux::new().cursor(cursor))
            .unwrap();
        bed.client.sync().unwrap();
    }

    /// The X cursor the bridge has last read: its serial, and whether it is
    /// an empty one.
    fn read(bed: &Bed) -> (u32, bool) {
        let c = bed.state.cursor.as_ref().expect("a cursor");
        (c.serial, c.blank)
    }

    /// The reverse pointer's X cursor now, the same way.
    fn now(bed: &Bed) -> (u32, bool) {
        let c = bed.state.x.xfixes_get_cursor_image().unwrap();
        let c = c.reply().unwrap();
        (c.cursor_serial, blank_cursor(&c.cursor_image))
    }

    /// The compositor's thread writes what goes to the seat from here on
    /// 100 ms later: an X request sent after it is Xwayland's first
    /// (`wlhost::Seat::stall`).
    fn stall(bed: &Bed) {
        let route = bed.state.seat_route.as_ref().expect("the seat");
        route.seat().stall(Duration::from_millis(100));
    }

    /// Everything sent so far is done, on the seat and in X, and the loop
    /// has worked what came of it.
    pub(in crate::xvfb::reverse) fn done(bed: &mut Bed) {
        for _ in 0..3 {
            bed.state.seat_barrier();
            bed.state.x.sync().unwrap();
            bed.settle();
        }
    }

    fn crossings(c: &RustConnection, w: Window) {
        c.change_window_attributes(
            w,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW | EventMask::BUTTON_PRESS,
            ),
        )
        .unwrap();
        c.sync().unwrap();
    }

    /// (window, "enter", "leave", "press" or "release", detail, x, y) of the core
    /// events the client got, none of them a SendEvent, all in mode Normal.
    fn got(bed: &Bed) -> Vec<(Window, &'static str, u8, i16, i16)> {
        bed.client.sync().unwrap();
        let mut out = Vec::new();
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            assert!(!ev.sent_event(), "the X server's own: {ev:?}");
            match ev {
                Event::EnterNotify(e) => {
                    assert_eq!(u8::from(e.mode), 0, "{e:?}");
                    out.push((e.event, "enter", u8::from(e.detail), e.event_x, e.event_y));
                }
                Event::LeaveNotify(e) => {
                    assert_eq!(u8::from(e.mode), 0, "{e:?}");
                    out.push((e.event, "leave", u8::from(e.detail), e.event_x, e.event_y));
                }
                Event::ButtonPress(e) => {
                    out.push((e.event, "press", e.detail, e.event_x, e.event_y));
                }
                Event::ButtonRelease(e) => {
                    out.push((e.event, "release", e.detail, e.event_x, e.event_y));
                }
                _ => {}
            }
        }
        out
    }

    /// `device`'s place on the root, and the root's child it is in.
    pub(in crate::xvfb::reverse) fn place(bed: &Bed, device: u16) -> (i32, i32, Window) {
        let r = bed
            .client
            .xinput_xi_query_pointer(bed.root, device)
            .unwrap()
            .reply()
            .unwrap();
        (r.root_x >> 16, r.root_y >> 16, r.child)
    }

    /// A shown window at `rect` whose crossings and presses the client
    /// selects.
    fn shown(bed: &mut Bed, rect: (i16, i16, u16, u16)) -> Window {
        let w = bed.window(rect, false, &[]);
        bed.settle();
        assert!(bed.state.windows.contains_key(&w), "shown");
        crossings(&bed.client, w);
        hears(bed, w);
        w
    }

    /// A child of `parent`, mapped, with its crossings selected.
    fn child(bed: &Bed, parent: Window, (x, y, width, height): (i16, i16, u16, u16)) -> Window {
        let c = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                c,
                parent,
                x,
                y,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        crossings(&bed.client, c);
        bed.client.map_window(c).unwrap();
        c
    }

    /// The bridge hears of the reverse pointer's entering `w`, as the core
    /// crossings' fixer has it for every top-level (a bed has no fixer).
    fn hears(bed: &Bed, w: Window) {
        bed.state
            .x
            .xinput_xi_select_events(
                w,
                &[xinput::EventMask {
                    deviceid: bed.state.devs.pointer,
                    mask: vec![xinput::XIEventMask::ENTER | xinput::XIEventMask::LEAVE],
                }],
            )
            .unwrap();
    }

    /// The details of a crossing between a window and the root (R's), or
    /// the cover: the window's own and its ancestors'.
    fn details(on: On) -> (u8, u8) {
        match on {
            On::Seat => (0, 1),
            On::Stock => (3, 4),
        }
    }

    /// frame-press-turn: a leave and an enter on the same surface in one turn
    /// of the bridge, with the client's button down. Mutter sends that for a
    /// grab of its own that came and went meanwhile and took the release (a
    /// held button's own focus change is from one surface to another), so the
    /// button comes up at the enter, as GNOME's own Xwayland lets it go
    /// (`pointer_handle_enter`), and the window hears of the leave.
    #[test]
    fn a_held_button_is_let_go_when_the_same_surface_is_left_and_entered() {
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else {
                continue;
            };
            let w = shown(&mut bed, (40, 40, 200, 150));
            let more = ChangeWindowAttributesAux::new().event_mask(
                EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE,
            );
            bed.client.change_window_attributes(w, &more).unwrap();
            bed.client.sync().unwrap();
            enter(&mut bed, w, (50.0, 60.0));
            press(&mut bed, true);
            done(&mut bed);
            let kinds = |bed: &Bed| got(bed).iter().map(|e| e.1).collect::<Vec<_>>();
            assert_eq!(kinds(&bed), ["enter", "press"], "{on:?}");
            leave(&mut bed, w);
            enter(&mut bed, w, (70.0, 80.0));
            assert!(bed.state.buttons_down.is_empty(), "{on:?}");
            done(&mut bed);
            assert_eq!(kinds(&bed), ["release", "leave", "enter"], "{on:?}");
            press(&mut bed, true);
            press(&mut bed, false);
            done(&mut bed);
            assert_eq!(kinds(&bed), ["press", "release"], "{on:?}: the next click");
        }
    }

    #[test]
    fn a_leave_takes_the_x_pointer_off_its_windows_where_it_stands() {
        // R measured (run_grabs.sh): the child the pointer was in, then its
        // parent, each at the place the pointer last had, and one EnterNotify
        // each at the place it comes back to. Neither the X pointer nor the
        // core pointer (the display clients') moves
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let w = shown(&mut bed, (40, 40, 200, 150));
            let c = child(&bed, w, (20, 20, 100, 80));
            enter(&mut bed, w, (50.0, 60.0));
            done(&mut bed);
            got(&bed);
            let core = place(&bed, 2);
            let rev = bed.state.devs.pointer;
            assert_eq!(place(&bed, rev), (90, 100, w), "{on:?}");
            leave(&mut bed, w);
            done(&mut bed);
            let (own, up) = details(on);
            assert_eq!(
                got(&bed),
                [(c, "leave", own, 30, 40), (w, "leave", up, 50, 60)],
                "{on:?}"
            );
            let (x, y, under) = place(&bed, rev);
            assert_eq!((x, y), (90, 100), "{on:?}: it did not move");
            assert_ne!(under, w, "{on:?}");
            assert_eq!(place(&bed, 2), core, "{on:?}: the core pointer");
            // back at another place, and at the same one
            for (at, inner) in [((60.0, 70.0), (40, 50)), ((60.0, 70.0), (40, 50))] {
                enter(&mut bed, w, at);
                done(&mut bed);
                assert_eq!(
                    got(&bed),
                    [
                        (w, "enter", up, at.0 as i16, at.1 as i16),
                        (c, "enter", own, inner.0, inner.1)
                    ],
                    "{on:?}"
                );
                assert_eq!(place(&bed, rev), (100, 110, w), "{on:?}");
                assert_eq!(bed.state.away, None);
                leave(&mut bed, w);
                done(&mut bed);
                got(&bed);
            }
        }
    }

    #[test]
    fn a_return_gives_a_client_with_a_grab_the_seats_motions_only() {
        // R measured (run_grabs.sh): two, of the enter and of the motion in
        // its frame. A warp before the enter would be a third, so it is only
        // for the Xwaylands whose enter needs it
        let Some(mut bed) = bed(On::Seat) else {
            return;
        };
        let w = shown(&mut bed, (40, 40, 200, 150));
        enter(&mut bed, w, (50.0, 60.0));
        done(&mut bed);
        let c = &bed.client;
        c.xinput_xi_set_client_pointer(x11rb::NONE, bed.state.devs.pointer)
            .unwrap();
        let (mask, how) = (EventMask::POINTER_MOTION, GrabMode::ASYNC);
        let grab = c.grab_pointer(false, w, mask, how, how, x11rb::NONE, x11rb::NONE, 0u32);
        assert_eq!(grab.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
        leave(&mut bed, w);
        done(&mut bed);
        got(&bed);
        enter(&mut bed, w, (60.0, 70.0));
        done(&mut bed);
        let mut motions = Vec::new();
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            if let Event::MotionNotify(e) = ev {
                motions.push((e.event, e.event_x, e.event_y));
            }
        }
        let release = bed.client.setup().release_number;
        let warps = usize::from(release < 12_401_010);
        assert_eq!(motions, vec![(w, 60, 70); 2 + warps], "Xwayland {release}");
    }

    #[test]
    fn xi2_clients_hear_of_the_leave_too() {
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let w = shown(&mut bed, (40, 40, 200, 150));
            enter(&mut bed, w, (50.0, 60.0));
            done(&mut bed);
            let c = bed.connect();
            c.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
            c.xinput_xi_select_events(
                w,
                &[xinput::EventMask {
                    deviceid: 1, // XIAllMasterDevices
                    mask: vec![xinput::XIEventMask::ENTER | xinput::XIEventMask::LEAVE],
                }],
            )
            .unwrap();
            c.sync().unwrap();
            leave(&mut bed, w);
            done(&mut bed);
            c.sync().unwrap();
            let mut seen = Vec::new();
            while let Some(ev) = c.poll_for_event().unwrap() {
                match ev {
                    Event::XinputEnter(e) => seen.push(("enter", u8::from(e.detail), e.deviceid)),
                    Event::XinputLeave(e) => seen.push(("leave", u8::from(e.detail), e.deviceid)),
                    _ => {}
                }
            }
            let (own, _) = details(on);
            let rev = bed.state.devs.pointer;
            assert_eq!(seen.last(), Some(&("leave", own, rev)), "{on:?}: {seen:?}");
        }
    }

    #[test]
    fn from_window_to_window_each_hears_its_own_place() {
        // mutter's leave and enter in one dispatch: the LeaveNotify has the
        // last place in the window left, not the new one
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let a = shown(&mut bed, (40, 40, 200, 150));
            let b = shown(&mut bed, (300, 40, 200, 150));
            enter(&mut bed, a, (50.0, 60.0));
            done(&mut bed);
            got(&bed);
            leave(&mut bed, a);
            enter(&mut bed, b, (70.0, 80.0));
            press(&mut bed, true);
            press(&mut bed, false);
            done(&mut bed);
            let (own, _) = details(on);
            assert_eq!(
                got(&bed),
                [
                    (a, "leave", own, 50, 60),
                    (b, "enter", own, 70, 80),
                    (b, "press", 1, 70, 80)
                ],
                "{on:?}"
            );
        }
    }

    #[test]
    fn a_window_that_comes_over_the_old_place_gets_no_pointer() {
        // on R nothing under the pointer's old place hears of it. The stock
        // engines' cover: a window created and mapped meanwhile and one the
        // bridge raises get nothing; one that raises itself over the cover
        // gets the pointer for a moment, and the cover is on top again
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let old = shown(&mut bed, (40, 40, 200, 150));
            let w = shown(&mut bed, (40, 40, 200, 150));
            enter(&mut bed, w, (50.0, 60.0));
            leave(&mut bed, w);
            done(&mut bed);
            got(&bed);
            let n = shown(&mut bed, (60, 60, 120, 100));
            done(&mut bed);
            assert_eq!(got(&bed), [], "{on:?}: a new window");
            bed.state.dnd_raise(old);
            done(&mut bed);
            assert_eq!(got(&bed), [], "{on:?}: the bridge's raise");
            bed.client
                .configure_window(w, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
                .unwrap();
            bed.client.sync().unwrap();
            done(&mut bed);
            let raised = got(&bed);
            match on {
                On::Seat => assert_eq!(raised, [], "a client's raise"),
                On::Stock => {
                    let kinds: Vec<_> = raised.iter().map(|e| (e.0, e.1)).collect();
                    assert_eq!(kinds, [(w, "enter"), (w, "leave")], "a client's raise");
                    assert_eq!(place(&bed, bed.state.devs.pointer).2, bed.state.cover);
                }
            }
            assert!(bed.state.windows.contains_key(&n), "{on:?}: shown");
        }
    }

    #[test]
    fn leaves_and_returns_in_one_dispatch_are_one_event_each() {
        // the crossing of a return that the next leave already followed is
        // read after it: it is no window over the cover
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let w = shown(&mut bed, (40, 40, 200, 150));
            enter(&mut bed, w, (50.0, 60.0));
            done(&mut bed);
            got(&bed);
            leave(&mut bed, w);
            enter(&mut bed, w, (70.0, 80.0));
            leave(&mut bed, w);
            done(&mut bed);
            let (own, _) = details(on);
            assert_eq!(
                got(&bed),
                [
                    (w, "leave", own, 50, 60),
                    (w, "enter", own, 70, 80),
                    (w, "leave", own, 70, 80)
                ],
                "{on:?}"
            );
            match bed.state.away {
                Some(Away::Cover { raises, .. }) => assert_eq!((on, raises), (On::Stock, 0)),
                away => assert_eq!((on, away), (On::Seat, Some(Away::Seat))),
            }
        }
    }

    #[test]
    fn a_warp_while_away_is_no_mouse_look_and_reaches_no_window() {
        // a client that hides its cursor and warps the pointer after it
        // left: GNOME's Xwayland takes no warp from a window without the
        // pointer. The next enter is an ordinary one, at its own place
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let w = shown(&mut bed, (40, 40, 200, 150));
            let u = shown(&mut bed, (300, 40, 200, 150));
            enter(&mut bed, w, (50.0, 60.0));
            leave(&mut bed, w);
            done(&mut bed);
            cursor(&mut bed, true);
            got(&bed);
            let rev = bed.state.devs.pointer;
            bed.client
                .xinput_xi_warp_pointer(0u32, bed.root, 0, 0, 0, 0, 400 << 16, 100 << 16, rev)
                .unwrap()
                .check()
                .unwrap();
            done(&mut bed);
            assert_eq!(place(&bed, rev).0, 400, "{on:?}: the warp was done");
            assert_ne!(place(&bed, rev).2, u, "{on:?}: not in the window there");
            got(&bed);
            enter(&mut bed, w, (55.0, 60.0));
            assert!(bed.state.lock.is_none(), "{on:?}: no mouse-look");
            done(&mut bed);
            let (own, _) = details(on);
            assert_eq!(got(&bed), [(w, "enter", own, 55, 60)], "{on:?}");
            assert_eq!(place(&bed, rev), (95, 100, w), "{on:?}");
        }
    }

    #[test]
    fn an_enter_in_mouse_look_puts_the_x_pointer_back_where_it_was() {
        // the lock suppresses absolute motion, so no motion brings the X
        // pointer back: it is in its window again at its own place
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let w = shown(&mut bed, (40, 40, 200, 150));
            enter(&mut bed, w, (50.0, 60.0));
            leave(&mut bed, w);
            done(&mut bed);
            got(&bed);
            cursor(&mut bed, true);
            bed.state.lock_pointer(w, false);
            bed.state.lock.as_mut().expect("locked").active = true;
            enter(&mut bed, w, (80.0, 90.0));
            bed.state.seat_barrier();
            bed.state.x.sync().unwrap();
            assert_eq!(place(&bed, bed.state.devs.pointer), (90, 100, w), "{on:?}");
            let (own, _) = details(on);
            assert_eq!(got(&bed), [(w, "enter", own, 50, 60)], "{on:?}");
            assert_eq!(bed.state.away, None, "{on:?}");
        }
    }

    #[test]
    fn a_drags_pointer_stays_until_its_button_is_up() {
        // a button the X client has (an X source's drag, which the desktop
        // carries on with the pointer off our windows): the X pointer stays
        // on its windows, and leaves them with the end of the drag
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let w = shown(&mut bed, (40, 40, 200, 150));
            enter(&mut bed, w, (50.0, 60.0));
            press(&mut bed, true);
            done(&mut bed);
            bed.state.pointer_on = None;
            bed.state.pointer_away();
            assert_eq!(bed.state.away, None, "{on:?}: a button is down");
            bed.state.release_buttons();
            bed.state.dnd_apply(vec![crate::xvfb::dnd::Cmd::UnmapProxy]);
            assert!(bed.state.away.is_some(), "{on:?}: the drag's end");
            done(&mut bed);
            assert_ne!(place(&bed, bed.state.devs.pointer).2, w, "{on:?}");
        }
    }

    #[test]
    fn a_leave_with_a_button_down_releases_it_first() {
        // the desktop took the pointer in the middle of a press (a move, the
        // overview): the client gets its release, then the LeaveNotify
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let w = shown(&mut bed, (40, 40, 200, 150));
            enter(&mut bed, w, (50.0, 60.0));
            press(&mut bed, true);
            done(&mut bed);
            got(&bed);
            leave(&mut bed, w);
            done(&mut bed);
            let r = bed.client.query_pointer(bed.root).unwrap().reply().unwrap();
            assert_eq!(u16::from(r.mask) & 0x1f00, 0, "{on:?}: nothing held");
            let (own, _) = details(on);
            assert_eq!(got(&bed), [(w, "leave", own, 50, 60)], "{on:?}");
        }
    }

    #[test]
    fn the_cursor_of_the_window_left_is_kept_and_read_again_on_the_way_back() {
        // away, the X cursor is the root's: it is not taken (a hidden cursor
        // would show, and end a game's mouse-look). Back, the window's cursor
        // is read once, in the same turn, also when it is the root's own, for
        // which the X server reports no change
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let w = shown(&mut bed, (40, 40, 200, 150));
            let other = x_cursor(&bed, Some(58));
            set_cursor(&bed, bed.root, other);
            set_cursor(&bed, w, x_cursor(&bed, Some(152)));
            cursor(&mut bed, false);
            enter(&mut bed, w, (50.0, 60.0));
            done(&mut bed);
            let mine = read(&bed);
            leave(&mut bed, w);
            done(&mut bed);
            assert_eq!(read(&bed), mine, "{on:?}: away, the window's is kept");
            set_cursor(&bed, w, other);
            done(&mut bed);
            enter(&mut bed, w, (50.0, 60.0));
            bed.turn();
            assert_ne!(read(&bed), mine, "{on:?}: back, the window's new one");
        }
    }

    #[test]
    fn on_the_seat_the_cursor_read_on_the_way_back_is_the_windows() {
        // the enter goes to Xwayland another way than the bridge's X
        // requests: until it is read the X cursor is the root's, which would
        // show for a moment (none at all where the root's is hidden)
        let Some(mut bed) = bed(On::Seat) else {
            return;
        };
        let a = shown(&mut bed, (40, 40, 200, 150));
        let b = shown(&mut bed, (300, 40, 200, 150));
        for (w, c) in [(bed.root, None), (a, Some(152)), (b, Some(58))] {
            set_cursor(&bed, w, x_cursor(&bed, c));
        }
        cursor(&mut bed, false);
        let mut own = Vec::new();
        for w in [a, b] {
            enter(&mut bed, w, (50.0, 60.0));
            done(&mut bed);
            own.push(read(&bed));
            assert_eq!(read(&bed), now(&bed));
            leave(&mut bed, w);
            done(&mut bed);
            assert_ne!(now(&bed), read(&bed), "away, X has the root's");
            assert!(now(&bed).1, "which is hidden");
        }
        assert_ne!(own[0], own[1]);
        // from the desktop, and from one window straight to another
        stall(&bed);
        enter(&mut bed, a, (50.0, 60.0));
        bed.turn();
        assert_eq!(read(&bed), own[0], "from the desktop");
        done(&mut bed);
        leave(&mut bed, a);
        stall(&bed);
        enter(&mut bed, b, (50.0, 60.0));
        bed.turn();
        assert_eq!(read(&bed), own[1], "from the other window");
        done(&mut bed);
        assert_eq!(read(&bed), own[1]);
    }

    #[test]
    fn on_the_seat_a_mouse_look_left_is_still_there_on_the_way_back() {
        // a game left with Alt+Tab: mutter makes its lock inactive and the
        // bridge keeps it. On the way back the game's cursor is hidden
        // still; the root's, which X has until Xwayland has read the enter,
        // would end the mouse-look
        let Some(mut bed) = bed(On::Seat) else {
            return;
        };
        let w = shown(&mut bed, (40, 40, 200, 150));
        set_cursor(&bed, bed.root, x_cursor(&bed, Some(58)));
        set_cursor(&bed, w, x_cursor(&bed, None));
        cursor(&mut bed, false);
        enter(&mut bed, w, (50.0, 60.0));
        done(&mut bed);
        assert!(read(&bed).1, "the game's cursor is hidden");
        bed.state.lock_pointer(w, false);
        bed.settle();
        let lock = *bed.mutter.books().locked_pointer_ids.last().unwrap();
        bed.mutter.lock_event(lock, true);
        bed.settle();
        assert!(bed.state.lock.as_ref().is_some_and(|l| l.active));
        leave(&mut bed, w);
        bed.mutter.lock_event(lock, false);
        done(&mut bed);
        assert!(bed.state.lock.as_ref().is_some_and(|l| !l.active));
        assert!(!now(&bed).1, "away, X has the root's, which shows");
        stall(&bed);
        enter(&mut bed, w, (50.0, 60.0));
        bed.turn();
        assert!(read(&bed).1, "hidden still");
        assert!(bed.state.lock.is_some(), "the mouse-look is still there");
    }

    #[test]
    fn a_click_injected_in_x_while_away_reaches_its_window() {
        // the tray's click on an X status icon: XTest on the reverse
        // pointer, which is under the cover or off the seat then
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let w = shown(&mut bed, (40, 40, 200, 150));
            // the bridge's own window, as the tray's is: not a shown one
            let icon = bed.state.x.generate_id().unwrap();
            bed.state
                .x
                .create_window(
                    0,
                    icon,
                    bed.root,
                    300,
                    40,
                    60,
                    60,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new().override_redirect(1),
                )
                .unwrap();
            bed.state.x.map_window(icon).unwrap();
            done(&mut bed);
            assert!(!bed.state.windows.contains_key(&icon));
            crossings(&bed.client, icon);
            hears(&bed, icon);
            enter(&mut bed, w, (50.0, 60.0));
            leave(&mut bed, w);
            done(&mut bed);
            got(&bed);
            let tray = bed.connect();
            let rev = bed.state.devs.pointer;
            tray.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
            tray.xinput_xi_set_client_pointer(x11rb::NONE, rev)
                .unwrap()
                .check()
                .unwrap();
            for round in 0..3 {
                tray.configure_window(
                    icon,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                )
                .unwrap();
                tray.sync().unwrap();
                done(&mut bed);
                // (as the tray does: `tray::manager`)
                let seat = bed.state.seat_route.as_ref().map(|r| r.seat().clone());
                let lent = seat.as_ref().map(|s| s.lend(320.0, 60.0));
                for (ty, detail) in [(6, 0), (4, 1), (5, 1)] {
                    let root = if ty == 6 { bed.root } else { x11rb::NONE };
                    xtest::fake_input(&tray, ty, detail, 0, root, 320, 60, 0).unwrap();
                }
                tray.sync().unwrap();
                drop(lent);
                done(&mut bed);
                let presses = got(&bed).into_iter().filter(|e| e.1 == "press");
                assert_eq!(
                    presses.collect::<Vec<_>>(),
                    [(icon, "press", 1, 20, 20)],
                    "{on:?}, click {round}"
                );
            }
            enter(&mut bed, w, (50.0, 60.0));
            done(&mut bed);
            assert_eq!(place(&bed, rev), (90, 100, w), "{on:?}");
        }
    }

    #[test]
    fn a_window_over_the_cover_does_not_keep_the_next_one_from_the_top() {
        // a client's window that went over the cover while away: the window
        // the pointer comes into is on top of both
        let Some(mut bed) = bed(On::Stock) else {
            return;
        };
        let w = shown(&mut bed, (40, 40, 200, 150));
        enter(&mut bed, w, (50.0, 60.0));
        leave(&mut bed, w);
        done(&mut bed);
        let over = shown(&mut bed, (100, 40, 200, 150));
        bed.client
            .configure_window(
                over,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .unwrap();
        bed.client.sync().unwrap();
        done(&mut bed);
        // (in both windows' rectangles)
        enter(&mut bed, w, (100.0, 60.0));
        done(&mut bed);
        assert_eq!(place(&bed, bed.state.devs.pointer).2, w);
    }

    #[test]
    fn the_screen_window_keeps_the_pointer() {
        // -showscreen: one window for the X screen; the X pointer stays where
        // it is when the desktop's leaves it, as in a rootful Xwayland
        let Some(mut bed) = bed(On::Stock) else {
            return;
        };
        let w = shown(&mut bed, (40, 40, 200, 150));
        enter(&mut bed, w, (50.0, 60.0));
        done(&mut bed);
        got(&bed);
        bed.state.canvas = Some(Canvas {
            pixmap: 0,
            picture: 0,
            members: HashMap::new(),
            order: Vec::new(),
            restacked: false,
            formats: HashMap::new(),
            focus: None,
            scale: 1.0,
        });
        leave(&mut bed, w);
        bed.state.canvas = None;
        done(&mut bed);
        assert_eq!(bed.state.away, None);
        assert_eq!(got(&bed), []);
    }

    #[test]
    fn the_cover_gives_up_on_a_window_that_always_goes_on_top() {
        let Some(mut bed) = bed(On::Stock) else {
            return;
        };
        let w = shown(&mut bed, (40, 40, 200, 150));
        enter(&mut bed, w, (50.0, 60.0));
        leave(&mut bed, w);
        done(&mut bed);
        for _ in 0..super::COVER_RAISES + 4 {
            bed.client
                .configure_window(w, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
                .unwrap();
            bed.client.sync().unwrap();
            done(&mut bed);
        }
        assert!(
            matches!(bed.state.away, Some(Away::Cover { raises, .. }) if raises == super::COVER_RAISES),
            "{:?}",
            bed.state.away
        );
        // and the pointer comes back as always
        enter(&mut bed, w, (60.0, 60.0));
        done(&mut bed);
        assert_eq!(bed.state.away, None);
        assert_eq!(place(&bed, bed.state.devs.pointer), (100, 100, w));
        // the cover is no window of anyone's: not shown, not shaped, unmapped
        let cover = bed.state.cover;
        assert!(!bed.state.windows.contains_key(&cover));
        let a = bed
            .client
            .get_window_attributes(cover)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(u8::from(a.map_state), 0);
    }

    #[test]
    fn on_the_seat_a_press_right_after_the_enter_is_where_the_pointer_is() {
        // a mouse's enter: mutter sends the enter, the motion to the same
        // place and the relative motion that brought it there in one frame.
        // The relative motion alone would move Xwayland's device by it and
        // the press with it (measured: off by the whole motion)
        use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1;
        let Some(mut bed) = bed(On::Seat) else { return };
        let w = shown(&mut bed, (40, 40, 200, 150));
        let relative = bed.state.relative_pointer.clone().unwrap();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(
                    EventMask::ENTER_WINDOW
                        | EventMask::LEAVE_WINDOW
                        | EventMask::BUTTON_PRESS
                        | EventMask::POINTER_MOTION,
                ),
            )
            .unwrap();
        bed.client.sync().unwrap();
        for round in ["the first", "after a leave"] {
            let surface = bed.state.windows[&w].surface.clone();
            pointer(
                &mut bed,
                wl_pointer::Event::Enter {
                    serial: 10,
                    surface,
                    surface_x: 50.0,
                    surface_y: 60.0,
                },
            );
            pointer(
                &mut bed,
                wl_pointer::Event::Motion {
                    time: 1,
                    surface_x: 50.0,
                    surface_y: 60.0,
                },
            );
            Dispatch::<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()>::event(
                &mut bed.state,
                &relative,
                zwp_relative_pointer_v1::Event::RelativeMotion {
                    utime_hi: 0,
                    utime_lo: 1000,
                    dx: -30.0,
                    dy: -20.0,
                    dx_unaccel: -30.0,
                    dy_unaccel: -20.0,
                },
                &(),
                &bed.wl,
                &bed.qh,
            );
            pointer(&mut bed, wl_pointer::Event::Frame);
            done(&mut bed);
            bed.client.sync().unwrap();
            let mut motions = Vec::new();
            while let Some(ev) = bed.client.poll_for_event().unwrap() {
                if let Event::MotionNotify(e) = ev {
                    motions.push((e.event_x, e.event_y));
                }
            }
            assert_eq!(motions, [(50, 60); 2], "{round}: as many as on R");
            press(&mut bed, true);
            press(&mut bed, false);
            done(&mut bed);
            assert_eq!(got(&bed), [(w, "press", 1, 50, 60)], "{round}");
            leave(&mut bed, w);
            done(&mut bed);
        }
    }

    #[test]
    #[ignore = "a measurement: run explicitly (`--include-ignored leaving_measured --nocapture`)"]
    fn leaving_measured() {
        // the reverse thread's time in the handlers, 300 each: the leave of
        // the shown windows, the enter after it, from one window to another
        // (mutter's leave and enter in one dispatch), and the same without
        // the leave, which is what the enter cost before; from the leave
        // until the client has its LeaveNotify; and the two ways into a
        // window with the rest of the loop's turn, in which the X cursor is
        // read again (and how often it was not the window's). Printed, not
        // asserted
        use std::time::Instant;
        for on in [On::Stock, On::Seat] {
            let Some(mut bed) = bed(on) else { continue };
            let a = shown(&mut bed, (40, 40, 200, 150));
            let b = shown(&mut bed, (300, 40, 200, 150));
            for (w, glyph) in [(bed.root, 132), (a, 152), (b, 58)] {
                set_cursor(&bed, w, x_cursor(&bed, Some(glyph)));
            }
            cursor(&mut bed, false);
            let own = [a, b].map(|w| {
                enter(&mut bed, w, (50.0, 60.0));
                done(&mut bed);
                let own = read(&bed);
                leave(&mut bed, w);
                done(&mut bed);
                own
            });
            let mut wrong = 0;
            let mut ms: [Vec<f64>; 7] = Default::default();
            let mut time = |k: usize, t: Instant| ms[k].push(t.elapsed().as_secs_f64() * 1e3);
            for i in 0..300 {
                let at = (50.0 + f64::from(i % 7), 60.0);
                enter(&mut bed, a, at);
                done(&mut bed);
                got(&bed);
                let t = Instant::now();
                leave(&mut bed, a);
                time(0, t);
                bed.client.flush().unwrap();
                while !matches!(bed.client.wait_for_event().unwrap(), Event::LeaveNotify(_)) {}
                time(4, t);
                done(&mut bed);
                let t = Instant::now();
                enter(&mut bed, a, at);
                time(1, t);
                bed.turn();
                time(5, t);
                wrong += u32::from(read(&bed) != own[0]);
                done(&mut bed);
                let t = Instant::now();
                leave(&mut bed, a);
                enter(&mut bed, b, at);
                time(2, t);
                bed.turn();
                time(6, t);
                wrong += u32::from(read(&bed) != own[1]);
                done(&mut bed);
                let t = Instant::now();
                enter(&mut bed, a, at);
                time(3, t);
                done(&mut bed);
                leave(&mut bed, a);
                done(&mut bed);
                got(&bed);
            }
            println!("{on:?}: not the window's cursor {wrong} times of 600");
            let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
            for (what, mut v) in [
                "leave",
                "enter after a leave",
                "leave and enter another",
                "enter another, no leave",
                "leave to the client's LeaveNotify",
                "enter after a leave, its turn",
                "leave and enter another, its turn",
            ]
            .into_iter()
            .zip(ms)
            {
                v.sort_by(f64::total_cmp);
                println!(
                    "{on:?} {what}: p50 {:.3} p95 {:.3} max {:.3} ms (load {})",
                    v[v.len() / 2],
                    v[v.len() * 95 / 100],
                    v[v.len() - 1],
                    load.split(' ').next().unwrap_or_default()
                );
            }
        }
    }
}
