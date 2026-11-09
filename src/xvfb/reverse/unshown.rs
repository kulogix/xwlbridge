//! `_NET_WM_SYNC_REQUEST_COUNTER` of the X windows the bridge does not show.
//!
//! mutter manages every mapped InputOutput child of the root but its own,
//! override-redirect ones included (`meta_window_x11_new`, window-x11.c),
//! and answers each one's extended counter with frame messages
//! (`meta-window-actor-x11.c`): by painting it, or by its frame-message
//! timer when it cannot be painted (off screen, on no stage view, or
//! obscured). The bridge shows only some of them: an override-redirect
//! window off the screen or 1x1 (GTK 3's drag IPC window, 1x1 at -99,-99,
//! which takes the pointer grab of a drag), a drag icon, a popup with no
//! shown window of its client to go on, a window too big to show, or one
//! the compositor dismissed stay X windows only. A GTK 3 window with an
//! extended counter waits for `_NET_WM_FRAME_DRAWN` after each frame before
//! its frame clock goes on, and the drag's motion is reported on the drag
//! IPC window: without its frame messages a GTK 3 app's drag toward a
//! Wayland window handled no motion until the button's release and dropped
//! on nothing (measured with run_dnd_actions.sh: answering that window alone
//! is enough, answering the drag icon alone is not).
//!
//! So each such window has the counter model ([`FrameSync`]) too, without a
//! surface: no requests (the bridge resizes none of them interactively),
//! no commits and no callbacks; its queued frames go by the frame-message
//! timer, `FRAME_DRAWN` and then zeroed `FRAME_TIMINGS` (mutter's
//! `finish_incomplete`), at mutter's pace for it: six refresh intervals
//! after the last `FRAME_DRAWN` (at once when none went) for a window off
//! the screen, which mutter does not paint, and the paint pace (at once, at
//! most once a refresh interval) for one on it, which mutter paints.

use std::time::Instant;

use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask, Window};

use super::State;
use super::framesync::{self, FrameSync};

/// A mapped X window mutter would manage that the bridge does not show.
#[derive(Debug, Default)]
pub(super) struct Unshown {
    pub(super) frame_sync: FrameSync,
    /// Its outer rectangle (border included) on the root, as the X server
    /// last reported it: whether mutter would paint it.
    pub(super) rect: (i16, i16, u16, u16),
}

/// mutter's own off-screen windows (`meta_create_offscreen_window`), which
/// it never manages: override-redirect, 1x1 (border excluded) at -100,-100
/// (`is_our_xwindow`, window-x11.c). A client's window with exactly these
/// attributes is not managed either, so it gets no frame messages.
pub(super) fn mutters_own(override_redirect: bool, x: i16, y: i16, w: u16, h: u16) -> bool {
    override_redirect && (x, y, w, h) == (-100, -100, 1, 1)
}

/// Whether any of `rect` is on the X screen: mutter's actor of it is on a
/// stage view and painted there (a window wholly off it is on none, and its
/// frames go by mutter's timer).
pub(super) fn on_screen((x, y, w, h): (i16, i16, u16, u16), (sw, sh): (u16, u16)) -> bool {
    let (x, y, w, h) = (i32::from(x), i32::from(y), i32::from(w), i32::from(h));
    x < i32::from(sw) && y < i32::from(sh) && x + w > 0 && y + h > 0
}

impl State {
    /// `w` is mapped, viewable and InputOutput, a child of the root and not
    /// the bridge's, and the bridge does not show it (`consider` did not):
    /// mutter manages it, so its counter is read and answered as mutter
    /// does (`unshown`). `mask` is what the bridge selects on it now
    /// (PropertyChange is added for the counter property). Nothing when it
    /// is followed already or shown.
    pub(super) fn unshown_track(&mut self, w: Window, override_redirect: bool, mask: EventMask) {
        if self.sync_ext.is_none() || self.windows.contains_key(&w) || self.unshown.contains_key(&w)
        {
            return;
        }
        let Some(g) = self.x.get_geometry(w).ok().and_then(|c| c.reply().ok()) else {
            return;
        };
        if mutters_own(override_redirect, g.x, g.y, g.width, g.height) {
            return;
        }
        if !mask.contains(EventMask::PROPERTY_CHANGE) {
            let _ = self.x.change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(mask | EventMask::PROPERTY_CHANGE),
            );
        }
        let rect = (
            g.x,
            g.y,
            g.width.saturating_add(g.border_width.saturating_mul(2)),
            g.height.saturating_add(g.border_width.saturating_mul(2)),
        );
        self.unshown.insert(
            w,
            Unshown {
                frame_sync: FrameSync::default(),
                rect,
            },
        );
        self.unshown_read(w, true);
    }

    /// [`State::unshown_track`] for a window the bridge stopped showing while
    /// its X window may still be up (the compositor dismissed it, it grew too
    /// big): followed if it is still a mapped InputOutput child of the root.
    pub(super) fn unshown_follow(&mut self, w: Window) {
        if self.windows.contains_key(&w) || self.bridge_window(w) || self.screen_mode() {
            return;
        }
        let Some(a) = self
            .x
            .get_window_attributes(w)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let child_of_root = self
            .x
            .query_tree(w)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|t| t.parent == self.root);
        if a.map_state == x11rb::protocol::xproto::MapState::VIEWABLE
            && a.class == x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT
            && child_of_root
        {
            self.unshown_track(w, a.override_redirect, a.your_event_mask);
        }
    }

    /// `w` is unmapped, destroyed, reparented or shown now: the bridge's
    /// alarm on its counter goes (a shown window reads its counter again,
    /// `framesync_read`).
    pub(super) fn unshown_drop(&mut self, w: Window) {
        if let Some(u) = self.unshown.remove(&w)
            && let Some(alarm) = u.frame_sync.alarm()
        {
            self.sync_destroy_alarm(alarm);
        }
    }

    /// The counter property of the unshown `w` as it is now, at its map
    /// (`map`, mutter's `LOAD_INIT`) and on change, as `framesync_read` reads
    /// a shown window's: the old alarm goes; an extended counter gets an
    /// alarm and then its value. At map, a value that does not freeze the
    /// window queues a frame, which the timer sends at once (mutter's
    /// `constructed`: the new actor is on no stage view yet). A basic counter
    /// needs no alarm: mutter makes one only for an interactive resize.
    pub(super) fn unshown_read(&mut self, w: Window, map: bool) {
        let counters = match self.sync_counters(w) {
            Some(c) => c,
            None if map => Vec::new(),
            None => return,
        };
        let now = (self.commit_clock)();
        let Some(u) = self.unshown.get_mut(&w) else {
            return;
        };
        let old = u.frame_sync.alarm();
        u.frame_sync.set_alarm(None);
        u.frame_sync.set_counters(&counters);
        let (mode, counter) = (u.frame_sync.mode(), u.frame_sync.counter());
        if let Some(a) = old {
            self.sync_destroy_alarm(a);
        }
        let (Some(framesync::Mode::Extended), Some(counter)) = (mode, counter) else {
            return;
        };
        let alarm = self.sync_create_alarm(counter);
        let value = alarm.and_then(|_| self.sync_query_counter(counter));
        let refresh_us = self.refresh_us;
        let Some(u) = self.unshown.get_mut(&w) else {
            return;
        };
        match (alarm, value) {
            (Some(a), Some(v)) => {
                u.frame_sync.set_alarm(Some(a));
                u.frame_sync.queried(v, now);
            }
            (a, _) => {
                u.frame_sync.drop_counter();
                if let Some(a) = a {
                    self.sync_destroy_alarm(a);
                }
                crate::vlog!(
                    "-showwindows: {w:#x} (not shown): its sync counter {counter:#x} cannot be followed: no frame sync"
                );
                return;
            }
        }
        crate::vlog!(
            "-showwindows: {w:#x} is not shown and has the sync counter {counter:#x} (extended), value {}: its frame messages go by the timer",
            u.frame_sync.serial()
        );
        if map && u.frame_sync.queue_at_show() {
            u.frame_sync.set_refresh_us(refresh_us);
            u.frame_sync.arm_timer(now);
        }
    }

    /// An `AlarmNotify` that is no shown window's: when it is an unshown
    /// window's alarm, an even value queues a frame for the timer, at
    /// mutter's pace for the window (`unshown_arm`); anything else is a
    /// destroyed alarm's last (Destroyed) notification.
    pub(super) fn unshown_alarm(&mut self, alarm: u32, value: u64) {
        let Some(w) = self
            .unshown
            .iter()
            .find_map(|(w, u)| (u.frame_sync.alarm() == Some(alarm)).then_some(*w))
        else {
            return;
        };
        let now = (self.commit_clock)();
        let queued = self
            .unshown
            .get_mut(&w)
            .is_some_and(|u| u.frame_sync.alarm_notify(value, now).frame.is_some());
        if queued {
            self.unshown_arm(w, now);
        }
    }

    /// The frame-message timer of the unshown `w`: on the screen at the
    /// paint pace (mutter paints it and sends `FRAME_DRAWN` after the stage's
    /// next paint), off it at mutter's six refresh intervals after the last
    /// `FRAME_DRAWN` (`queue_send_frame_messages_timeout`).
    fn unshown_arm(&mut self, w: Window, now: Instant) {
        let (screen, refresh_us) = (self.screen, self.refresh_us);
        let Some(u) = self.unshown.get_mut(&w) else {
            return;
        };
        u.frame_sync.set_refresh_us(refresh_us);
        if on_screen(u.rect, screen) {
            u.frame_sync.arm_timer_paint(now);
        } else {
            u.frame_sync.arm_timer(now);
        }
    }

    /// The unshown window `w` moved or was resized (its ConfigureNotify).
    /// One that comes onto the screen has its frame-message timer armed at
    /// mutter's six refresh intervals for a window no stage view shows, but
    /// mutter paints it now, and its `paint()` cancels that timer and gives
    /// the queued frames to the paint, whose after_paint sends them
    /// (meta-window-actor-x11.c:1137-1145, 1219-1229): its timer goes to the
    /// paint pace (`rearm_timer_paint`), as `unshown_arm` arms one for a
    /// window on the screen.
    pub(super) fn unshown_configured(&mut self, w: Window, rect: (i16, i16, u16, u16)) {
        let (screen, refresh_us, now) = (self.screen, self.refresh_us, (self.commit_clock)());
        let Some(u) = self.unshown.get_mut(&w) else {
            return;
        };
        let was_on = on_screen(u.rect, screen);
        u.rect = rect;
        if was_on || !on_screen(rect, screen) || !u.frame_sync.timer_armed() {
            return;
        }
        u.frame_sync.set_refresh_us(refresh_us);
        u.frame_sync.rearm_timer_paint(now);
        crate::vlog!(
            "-showwindows: {w:#x} (not shown) came onto the screen: its frame messages go at the paint pace"
        );
    }

    /// The unshown windows' due frame messages: `FRAME_DRAWN`, then zeroed
    /// `FRAME_TIMINGS` (no presentation, no refresh interval), as mutter's
    /// `finish_incomplete` sends them.
    pub(super) fn unshown_tick(&mut self, now: Instant) {
        let due: Vec<Window> = self
            .unshown
            .iter()
            .filter(|(_, u)| u.frame_sync.frame_deadline().is_some_and(|d| now >= d))
            .map(|(w, _)| *w)
            .collect();
        for w in due {
            let Some((serials, _)) = self
                .unshown
                .get_mut(&w)
                .and_then(|u| u.frame_sync.frames_due(now))
            else {
                continue;
            };
            if serials.is_empty() {
                continue;
            }
            let t = framesync::frame_time(super::monotonic_ns().map_or(0, |ns| ns / 1000));
            for serial in serials {
                self.framesync_frame_drawn(w, serial, t);
                self.framesync_timings(w, serial, t, None);
            }
        }
    }

    /// When the next frame message of an unshown window is due (for the
    /// poll timeout). An odd value's freeze is not among them: nothing of an
    /// unshown window is shown, so there is no freeze to log.
    pub(super) fn unshown_deadline(&self) -> Option<Instant> {
        self.unshown
            .values()
            .filter_map(|u| u.frame_sync.frame_deadline())
            .min()
    }
}
