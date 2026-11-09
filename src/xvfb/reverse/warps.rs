//! Warps of the reverse master, as clients ask for them (RECORD's facts).
//!
//! The X server has carried out a warp before RECORD reports it, so after the
//! fact `XIQueryPointer` gives the reverse master's post-warp position. A
//! hidden cursor's warp is a game asking for relative motion: the desktop's
//! pointer is locked now, before its next motion, rather than at that motion
//! (which stays the fallback when RECORD is not there).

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
        let Some(last) = self.last_pos else {
            return;
        };
        let Some(now) = self.query_pointer() else {
            return;
        };
        if now == last {
            return;
        }
        self.last_pos = Some(now);
        // -engine xwayland: the client moved the X pointer, so the seat's
        // next motion goes out even to where its last one went (XTest's
        // always did; on GNOME mutter's next motion moves it back)
        self.seat_forget_motion();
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
}

#[cfg(test)]
mod tests {
    use super::super::CursorImage;
    use super::super::testbed::Bed;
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
        let surface = {
            let compositor = bed.state.compositor.as_ref().expect("a compositor");
            bed.state.surfaces.create(compositor, &bed.qh, 0)
        };
        bed.state.cursor = Some(CursorImage {
            surface,
            buffer: None,
            hot: (0, 0),
            scale: 1,
            image: None,
            serial: 0,
            blank,
        });
        let pointer = bed.state.devs.pointer;
        Some((bed, w, pointer))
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
}
