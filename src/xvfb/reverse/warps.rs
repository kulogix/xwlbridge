//! Warps of the reverse master, as clients ask for them (RECORD's facts).
//!
//! The X server has carried out a warp before RECORD reports it, so after the
//! fact `XIQueryPointer` gives the reverse master's post-warp position. A
//! hidden cursor's warp is a game asking for relative motion: the desktop's
//! pointer is locked now, before its next motion, rather than at that motion
//! (which stays the fallback when RECORD is not there).
//!
//! The X server moves the pointer itself too, when its screen or a monitor
//! changes (a live scale change, a monitor unplugged, a client's mode): that
//! is no warp (`screenmove`).

use x11rb::connection::Connection as _;

use super::State;
use crate::xvfb::wmfacts::{Fact, What};

impl State {
    /// A `WarpPointer` or `XIWarpPointer` fact: if it moved the reverse
    /// pointer (the bridge's own), carry it out as the desktop's mouse-look
    /// start. Another XI device's warp is none of ours; a core warp is the
    /// warping client's ClientPointer's, so its position decides.
    pub(super) fn warp_fact(&mut self, f: &Fact) {
        if let What::XiWarpPointer { deviceid, .. } = f.what
            && deviceid != self.devs.pointer
        {
            return;
        }
        let Some(w) = self.pointer_on else {
            return;
        };
        if self.lock.is_some() {
            return;
        }
        // XIWarpPointer names the pointer, and the core pointer of a shown
        // window's client is this one: a client moved it, whatever the X
        // server did to it right after as its screen changed
        let ours = matches!(f.what, What::XiWarpPointer { .. })
            || self.windows.values().any(|s| s.client == f.client);
        let moved = if ours {
            self.pointer_elsewhere()
                .or_else(|| self.screens.moved_from(self.last_pos?))
        } else {
            self.client_moved_pointer()
        };
        let Some((last, now)) = moved else {
            return;
        };
        self.last_pos = Some(now);
        // -engine xwayland: the client moved the X pointer, so the seat's
        // next motion goes out even to where its last one went (XTest's
        // always did; on GNOME mutter's next motion moves it back)
        self.seat_forget_motion();
        if self.lock.is_some() {
            // a client's grab, among the X events just worked, locked it
            return;
        }
        if self.cursor.as_ref().is_some_and(|c| c.blank) {
            crate::log!(
                "-showwindows: the client warped the hidden pointer ({},{} -> {},{}): locking the desktop's pointer for relative motion",
                last.0,
                last.1,
                now.0,
                now.1
            );
            self.lock_pointer(w, false);
        } else {
            crate::vlog!(
                "-showwindows: visible-cursor warp ({},{} -> {},{}); not carried to the desktop yet",
                last.0,
                last.1,
                now.0,
                now.1
            );
        }
    }

    /// Where the bridge last put the reverse pointer, and where it is now,
    /// when that is another place.
    fn pointer_elsewhere(&mut self) -> Option<((i16, i16), (i16, i16))> {
        let last = self.last_pos?;
        let now = self.query_pointer()?;
        (now != last).then_some((last, now))
    }

    /// The X screen or a monitor of it changed: where the X server put the
    /// pointer meanwhile, if it moved it, is where the bridge has it from here
    /// on, and what moves it later is a client.
    pub(super) fn screen_changed(&mut self) {
        // -engine xwayland: the seat's next motion goes out even to where its
        // last one went
        self.seat_forget_motion();
        if let Some((last, now)) = self.pointer_elsewhere() {
            self.moved_by_the_screen(last, now);
        }
    }

    /// Whether the pointer, last put at `last`, is at `now` because the X
    /// screen changed (`screenmove`); `last_pos` is `now` then.
    fn moved_by_the_screen(&mut self, last: (i16, i16), now: (i16, i16)) -> bool {
        if !self.screens.explain(last, now) {
            return false;
        }
        crate::vlog!(
            "-showwindows: the X server moved the pointer as its screen changed ({},{} -> {},{}): no client's warp",
            last.0,
            last.1,
            now.0,
            now.1
        );
        self.last_pos = Some(now);
        true
    }

    /// [`pointer_elsewhere`](Self::pointer_elsewhere) when a client moved it,
    /// and not the X server as its screen changed.
    pub(super) fn client_moved_pointer(&mut self) -> Option<((i16, i16), (i16, i16))> {
        let (last, now) = self.pointer_elsewhere()?;
        // the X server's word on a change of its screen came before that
        // answer, and may not be worked yet
        let qh = self.qh.clone();
        while let Ok(Some((ev, seq))) = self.x.poll_for_event_with_sequence() {
            self.x_event(ev, seq, &qh);
        }
        // (`last_pos` has changed: it was that, `screen_changed`)
        if self.last_pos != Some(last) || self.moved_by_the_screen(last, now) {
            return None;
        }
        Some((last, now))
    }
}

#[cfg(test)]
mod tests {
    use super::super::CursorImage;
    use super::super::away::tests::{set_cursor, x_cursor};
    use super::super::confine::tests::grab_fact;
    use super::super::testbed::Bed;
    use crate::xvfb::record::with_confining_grab;
    use crate::xvfb::wmfacts::{Fact, What};
    use wayland_client::Proxy as _;
    use x11rb::protocol::xinput::ConnectionExt as _;
    use x11rb::protocol::xproto::Window;
    use x11rb::wrapper::ConnectionExt as _;

    fn setup(blank: bool) -> Option<(Bed, Window, u16)> {
        let mut bed = Bed::new(false, [])?;
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        assert!(bed.state.windows.contains_key(&w), "the window is shown");
        bed.state.pointer_on = Some(w);
        bed.state.pointer_s = Some((10.0, 10.0));
        bed.state.last_pos = Some((10, 10));
        cursor(&mut bed, blank);
        let pointer = bed.state.devs.pointer;
        Some((bed, w, pointer))
    }

    /// The bridge's cursor image, hidden or not.
    fn cursor(bed: &mut Bed, blank: bool) {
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

    fn warp(bed: &Bed, deviceid: u16, x: i16, y: i16) {
        bed.client
            .xinput_xi_warp_pointer(
                x11rb::NONE,
                bed.root,
                0,
                0,
                0,
                0,
                i32::from(x) << 16,
                i32::from(y) << 16,
                deviceid,
            )
            .unwrap();
        bed.client.sync().unwrap();
    }

    fn xi_warp(deviceid: u16, x: i16, y: i16) -> Fact {
        Fact {
            client: 0,
            time: 0,
            what: What::XiWarpPointer {
                deviceid,
                src: x11rb::NONE,
                dst: x11rb::NONE,
                src_x: 0,
                src_y: 0,
                src_width: 0,
                src_height: 0,
                dst_x: i32::from(x) << 16,
                dst_y: i32::from(y) << 16,
            },
        }
    }

    fn core_warp(x: i16, y: i16) -> Fact {
        Fact {
            client: 0,
            time: 0,
            what: What::WarpPointer {
                src: x11rb::NONE,
                dst: x11rb::NONE,
                src_x: 0,
                src_y: 0,
                src_width: 0,
                src_height: 0,
                dst_x: x,
                dst_y: y,
            },
        }
    }

    #[test]
    fn a_hidden_pointer_warp_locks_at_the_fact_without_a_desktop_motion() {
        let Some((mut bed, w, pointer)) = setup(true) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        warp(&bed, pointer, 40, 50);
        assert_eq!(bed.state.query_pointer(), Some((40, 50)));
        bed.state.warp_fact(&xi_warp(pointer, 40, 50));
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(
            books.lock_pointers.len(),
            1,
            "one lock, from the fact alone"
        );
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        assert_eq!(books.lock_pointers[0].0, surface);
        assert_eq!(books.lock_pointers[0].2, 2, "a persistent lock");
        assert_eq!(bed.state.last_pos, Some((40, 50)));
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    #[test]
    fn a_visible_pointer_warp_does_not_lock_but_follows_the_warp() {
        let Some((mut bed, _w, pointer)) = setup(false) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        warp(&bed, pointer, 40, 50);
        bed.state.warp_fact(&xi_warp(pointer, 40, 50));
        bed.settle();
        assert!(bed.mutter.books().lock_pointers.is_empty());
        assert_eq!(bed.state.last_pos, Some((40, 50)));
        assert!(bed.state.lock.is_none());
    }

    #[test]
    fn a_warp_of_another_xi_device_does_nothing() {
        let Some((mut bed, _w, pointer)) = setup(true) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        warp(&bed, pointer, 40, 50);
        bed.state
            .warp_fact(&xi_warp(pointer.wrapping_add(1), 40, 50));
        bed.settle();
        assert!(bed.mutter.books().lock_pointers.is_empty());
        assert_eq!(bed.state.last_pos, Some((10, 10)));
    }

    #[test]
    fn a_core_warp_that_did_not_move_the_reverse_pointer_does_nothing() {
        let Some((mut bed, _w, pointer)) = setup(true) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        warp(&bed, pointer, 40, 50);
        bed.state.last_pos = Some((40, 50));
        bed.state.warp_fact(&core_warp(40, 50));
        bed.settle();
        assert!(bed.mutter.books().lock_pointers.is_empty());
        assert_eq!(bed.state.last_pos, Some((40, 50)));
    }

    #[test]
    fn the_motion_after_a_fact_does_not_lock_again_or_log_the_inference() {
        let Some((mut bed, w, pointer)) = setup(true) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        warp(&bed, pointer, 40, 50);
        bed.state.warp_fact(&xi_warp(pointer, 40, 50));
        bed.settle();
        assert_eq!(bed.mutter.books().lock_pointers.len(), 1);
        // (drop the lock as a cursor change would, so the inference is not
        // hidden behind it)
        bed.state.unlock();
        bed.settle();
        let (_, lines) = crate::logcap::capture(|| bed.state.motion(w, 10.0, 10.0, None));
        bed.settle();
        assert_eq!(bed.mutter.books().lock_pointers.len(), 1);
        assert!(
            !lines
                .iter()
                .any(|(_, l)| l.contains("moved the hidden pointer")),
            "{lines:?}"
        );
    }

    #[test]
    fn without_a_fact_the_motion_after_a_warp_still_locks() {
        let Some((mut bed, w, pointer)) = setup(true) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        warp(&bed, pointer, 40, 50);
        let (_, lines) = crate::logcap::capture(|| bed.state.motion(w, 10.0, 10.0, None));
        bed.settle();
        assert_eq!(bed.mutter.books().lock_pointers.len(), 1);
        assert!(
            lines
                .iter()
                .any(|(_, l)| l.contains("moved the hidden pointer")),
            "{lines:?}"
        );
    }

    /// The engines: Xvfb and Xvnc with XTest, -engine xwayland with the seat.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum On {
        Xvfb,
        Xvnc,
        Seat,
    }

    const ALL: [On; 3] = [On::Xvfb, On::Xvnc, On::Seat];

    /// A window over the whole 640x480 screen with the desktop's pointer in
    /// it, over a cursor that is hidden (`blank`) or not, at `at`.
    fn pointer_at(on: On, blank: bool, at: (f64, f64)) -> Option<(Bed, Window)> {
        let bed = match on {
            On::Xvfb => Bed::new(false, []),
            On::Xvnc => Bed::on_xvnc(),
            On::Seat => Bed::on_xwayland(),
        };
        let Some(mut bed) = bed else {
            eprintln!("skipped: no X server for {on:?} here");
            return None;
        };
        let w = bed.window((0, 0, 640, 480), false, &[]);
        bed.settle();
        assert!(bed.state.windows.contains_key(&w), "{on:?}: shown");
        bed.state.pointer_on = Some(w);
        cursor(&mut bed, blank);
        bed.state.motion(w, at.0, at.1, None);
        let to = (at.0 as i16, at.1 as i16);
        assert_eq!(bed.state.query_pointer(), Some(to), "{on:?}");
        Some((bed, w))
    }

    /// The desktop's pointer moves to `to`: the lines the bridge logged.
    fn moves(bed: &mut Bed, w: Window, to: (f64, f64)) -> Vec<String> {
        let ((), lines) = crate::logcap::capture(|| bed.state.motion(w, to.0, to.1, None));
        lines.into_iter().map(|(_, l)| l).collect()
    }

    fn locks(bed: &mut Bed) -> usize {
        bed.settle();
        bed.mutter.books().lock_pointers.len()
    }

    fn blank(bed: &Bed) -> bool {
        bed.state.cursor.as_ref().is_some_and(|c| c.blank)
    }

    /// In one moment the client gives `w` another X cursor (`glyph`, None: an
    /// empty one) and warps the pointer to 200,150. The bridge has read
    /// neither: its cursor is the hidden one still.
    fn warp_with_cursor(bed: &Bed, w: Window, glyph: Option<u16>) {
        set_cursor(bed, w, x_cursor(bed, glyph));
        warp(bed, bed.state.devs.pointer, 200, 150);
        assert!(blank(bed), "not read yet");
    }

    /// A game that goes from its loading screen to its menu: it shows its
    /// cursor and warps it, and a motion comes before RECORD's word on the
    /// warp. The motion works the cursor's event as it looks for the reason of
    /// the pointer's move: the cursor shows, so there is nothing to lock for,
    /// and with a confining grab the pointer is confined by then.
    #[test]
    fn a_warp_with_the_cursor_shown_in_the_same_moment_does_not_lock() {
        for on in ALL {
            for grab in [false, true] {
                let name = format!("{on:?}, a confining grab {grab}");
                let Some((mut bed, w)) = pointer_at(on, true, (600.0, 450.0)) else {
                    continue;
                };
                if grab {
                    let client = bed.state.client_of(w);
                    bed.state.confine_grab_fact(&grab_fact(client, w, w, 0));
                }
                warp_with_cursor(&bed, w, Some(58));
                let lines = moves(&mut bed, w, (210.0, 140.0));
                assert!(!blank(&bed), "{name}: the motion has worked the event");
                bed.settle();
                assert_eq!(bed.mutter.books().errors, Vec::<String>::new(), "{name}");
                assert!(bed.state.lock.is_none(), "{name}: {lines:?}");
                assert_eq!(bed.state.query_pointer(), Some((210, 140)), "{name}");
                moves(&mut bed, w, (220.0, 130.0));
                assert_eq!(bed.state.query_pointer(), Some((220, 130)), "{name}");
                assert_eq!(locks(&mut bed), 0, "{name}: {lines:?}");
                let books = bed.mutter.books();
                assert_eq!(books.confines.len(), usize::from(grab), "{name}");
                assert_eq!(books.errors, Vec::<String>::new(), "{name}");
            }
        }
    }

    /// The same with another empty cursor and a confining grab: the cursor's
    /// event takes the grab's lock, and the warp, told by the motion or by
    /// RECORD (a client's without a shown window), asks for no second one,
    /// which mutter would answer with a protocol error.
    #[test]
    fn a_warp_with_a_grabs_lock_taken_in_the_same_moment_locks_once() {
        for on in ALL {
            for fact in [false, true] {
                let name = format!("{on:?}, RECORD's {fact}");
                let Some((mut bed, w)) = pointer_at(on, true, (600.0, 450.0)) else {
                    continue;
                };
                warp_with_cursor(&bed, w, None);
                with_confining_grab(|| {
                    if fact {
                        bed.state.warp_fact(&core_warp(200, 150));
                        assert_eq!(bed.state.last_pos, Some((200, 150)), "{name}");
                    } else {
                        moves(&mut bed, w, (210.0, 140.0));
                    }
                    bed.settle();
                    assert_eq!(bed.mutter.books().errors, Vec::<String>::new(), "{name}");
                    let grabs = bed.state.lock.as_ref().map(|l| l.grab);
                    assert_eq!(grabs, Some(true), "{name}: the grab's lock");
                    assert_eq!(bed.state.query_pointer(), Some((200, 150)), "{name}");
                    assert_eq!(locks(&mut bed), 1, "{name}");
                });
            }
        }
    }

    /// v_clampwarp: the X screen gets smaller under a hidden pointer (a live
    /// scale change) and the X server puts the pointer on the new edge. That
    /// is no client's warp: the desktop's next motion moves the X pointer.
    /// Whether the bridge has worked the change by then or not.
    #[test]
    fn the_screens_own_move_of_a_hidden_pointer_is_no_warp() {
        for on in ALL {
            for worked in [true, false] {
                let name = format!("{on:?}, worked {worked}");
                let Some((mut bed, w)) = pointer_at(on, true, (600.0, 450.0)) else {
                    continue;
                };
                bed.monitors(&[(0, 0, 400, 300)]);
                if worked {
                    bed.settle();
                    assert_eq!(bed.state.screen, (400, 300), "{name}");
                }
                let lines = moves(&mut bed, w, (200.0, 150.0));
                assert!(bed.state.lock.is_none(), "{name}: {lines:?}");
                assert_eq!(bed.state.query_pointer(), Some((200, 150)), "{name}");
                assert_eq!(locks(&mut bed), 0, "{name}: {lines:?}");
                // and what the client does next is a warp again, also to an
                // edge of the screen
                let p = bed.state.devs.pointer;
                warp(&bed, p, 399, 150);
                moves(&mut bed, w, (210.0, 150.0));
                assert_eq!(locks(&mut bed), 1, "{name}: the client's warp");
            }
        }
    }

    /// Xvnc's monitors one after the other: a monitor that gets a lower mode
    /// is off for a moment, and the pointer on it goes to the other one's edge
    /// although its own place is still there afterwards.
    #[test]
    fn a_monitors_change_under_a_hidden_pointer_is_no_warp() {
        for (after, at, want) in [
            // the left one's edge, 640x480's
            ([(0, 0, 400, 300), (400, 0, 240, 300)], (500.0, 200.0), None),
            ([(240, 0, 400, 300), (0, 0, 240, 480)], (100.0, 100.0), None),
            (
                [(0, 0, 400, 300), (400, 0, 240, 480)],
                (500.0, 400.0),
                Some(()),
            ),
        ] {
            let name = format!("{after:?}");
            let Some((mut bed, w)) = pointer_at(On::Xvnc, true, (20.0, 20.0)) else {
                return;
            };
            bed.monitors(&[(0, 0, 400, 300), (400, 0, 240, 480)]);
            bed.settle();
            moves(&mut bed, w, at);
            bed.settle();
            let last = bed.state.query_pointer();
            assert_eq!(last, Some((at.0 as i16, at.1 as i16)), "{name}");
            bed.monitors(&after);
            assert_eq!(
                bed.state.query_pointer() == last,
                want.is_some(),
                "{name}: the server moved it"
            );
            let lines = moves(&mut bed, w, (120.0, 130.0));
            assert_eq!(bed.state.query_pointer(), Some((120, 130)), "{name}");
            assert_eq!(locks(&mut bed), 0, "{name}: {lines:?}");
        }
    }

    /// A client's real warp in the same moment is honoured: after the change
    /// or before it, seen by the next motion or told by RECORD.
    #[test]
    fn a_warp_in_the_moment_of_the_screens_own_move_still_locks() {
        let small = &[(0, 0, 400, 300)];
        for on in ALL {
            for before in [true, false] {
                let name = format!("{on:?}, the warp first {before}");
                let Some((mut bed, w)) = pointer_at(on, true, (600.0, 450.0)) else {
                    continue;
                };
                let p = bed.state.devs.pointer;
                if before {
                    warp(&bed, p, 200, 150);
                }
                bed.monitors(small);
                if !before {
                    warp(&bed, p, 200, 150);
                }
                let lines = moves(&mut bed, w, (210.0, 140.0));
                assert_eq!(locks(&mut bed), 1, "{name}: {lines:?}");
                assert_eq!(bed.state.query_pointer(), Some((200, 150)), "{name}");
            }
            // to a place that the smaller screen does not have (the middle of
            // a screen twice as large): only RECORD tells that the client
            // warped it, by the pointer's name or the client's
            for (core, worked) in [(false, false), (false, true), (true, true)] {
                let name = format!("{on:?}, RECORD's, core {core}, worked {worked}");
                let Some((mut bed, w)) = pointer_at(on, true, (600.0, 450.0)) else {
                    continue;
                };
                let p = bed.state.devs.pointer;
                warp(&bed, p, 630, 470);
                bed.monitors(small);
                if worked {
                    // (as the loop: the X events before the facts)
                    bed.settle();
                }
                let fact = if core {
                    Fact {
                        client: bed.state.windows[&w].client,
                        ..core_warp(630, 470)
                    }
                } else {
                    xi_warp(p, 630, 470)
                };
                bed.state.warp_fact(&fact);
                assert_eq!(locks(&mut bed), 1, "{name}");
            }
        }
    }

    /// RECORD tells of a core warp, which may be another pointer's (a display
    /// client's: the core pointer). The screen moved the bridge's meanwhile:
    /// no lock.
    #[test]
    fn a_core_warp_of_another_pointer_does_not_make_the_screens_move_a_warp() {
        for on in ALL {
            let Some((mut bed, _)) = pointer_at(on, true, (600.0, 450.0)) else {
                continue;
            };
            bed.monitors(&[(0, 0, 400, 300)]);
            bed.state.warp_fact(&core_warp(50, 60));
            assert_eq!(locks(&mut bed), 0, "{on:?}");
            assert_eq!(bed.state.last_pos, Some((399, 299)), "{on:?}");
        }
    }

    /// The pointer rests for long after the change: where the X server put it
    /// was taken in as the change was worked, so its next motion is no warp's,
    /// and a client's warp is one, also to an edge.
    #[test]
    fn long_after_the_screens_own_move_a_motion_goes_on_and_a_warp_is_one() {
        for on in ALL {
            for warped in [false, true] {
                let name = format!("{on:?}, warped {warped}");
                let Some((mut bed, w)) = pointer_at(on, true, (100.0, 450.0)) else {
                    continue;
                };
                bed.monitors(&[(0, 0, 400, 300)]);
                bed.settle();
                assert_eq!(bed.state.last_pos, Some((100, 299)), "{name}");
                bed.state.screens.age();
                if warped {
                    let p = bed.state.devs.pointer;
                    warp(&bed, p, 399, 299);
                }
                moves(&mut bed, w, (110.0, 200.0));
                assert_eq!(locks(&mut bed), usize::from(warped), "{name}");
            }
        }
    }

    /// The screen got larger: a client's warp from its new part to the old
    /// edge is one, at once and later.
    #[test]
    fn a_warp_to_the_old_edge_of_a_larger_screen_locks() {
        for on in ALL {
            for later in [false, true] {
                let name = format!("{on:?}, later {later}");
                let Some((mut bed, w)) = pointer_at(on, true, (20.0, 20.0)) else {
                    continue;
                };
                for size in [(400, 300), (640, 480)] {
                    bed.monitors(&[(0, 0, size.0, size.1)]);
                    bed.settle();
                }
                let lines = moves(&mut bed, w, (600.0, 100.0));
                bed.settle();
                assert_eq!(bed.state.query_pointer(), Some((600, 100)), "{name}");
                assert_eq!(locks(&mut bed), 0, "{name}: {lines:?}");
                if later {
                    bed.state.screens.age();
                }
                warp(&bed, bed.state.devs.pointer, 399, 100);
                moves(&mut bed, w, (610.0, 100.0));
                assert_eq!(locks(&mut bed), 1, "{name}: the client's warp");
            }
        }
    }

    /// The screen gets smaller and as large as it was again while the
    /// desktop's pointer rests: its next motion within the same X pixel moves
    /// the X pointer back there. The seat drops a motion to where its last
    /// one went, unless something else moved the pointer since.
    #[test]
    fn a_motion_in_place_after_the_screens_own_move_brings_the_pointer_back() {
        for on in ALL {
            let Some((mut bed, w)) = pointer_at(on, false, (600.0, 450.0)) else {
                continue;
            };
            bed.monitors(&[(0, 0, 400, 300)]);
            bed.monitors(&[(0, 0, 640, 480)]);
            bed.settle();
            assert_eq!(bed.state.query_pointer(), Some((399, 299)), "{on:?}");
            moves(&mut bed, w, (600.4, 450.4));
            assert_eq!(bed.state.query_pointer(), Some((600, 450)), "{on:?}");
        }
    }
}
