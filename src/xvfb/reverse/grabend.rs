//! The X server's own end of a client's active grab, which no request says.
//!
//! X ends an active grab when its window, or the window it confines the pointer to, can no longer be seen: at the
//! unmap, the destroy or the reparent of that window or of any window it is in (dix/window.c `UnrealizeTree`,
//! dix/events.c `DeleteWindowFromAnyEvents`), and when no part of the confine window is left inside its parents
//! (`CheckCursorConfinement`). RECORD's facts have the grab and the ungrab a client asks for, and nothing of this. So a
//! grab the bridge follows (`grabs`, `confine`) keeps the windows it hangs on, from its own up to the root's child, and
//! when one of them changes the X server is asked whether the grab is still there. The change alone does not say: it
//! may be older than the grab, as events and facts come on two connections (a window unmapped, mapped again and
//! grabbed). For the same reason the X server is asked once when the grab's fact is worked: a window that went before
//! it was watched was not heard.
//!
//! The question makes no grab (`State::master_grabbed`), and it is asked only at these moments, never on the way of a
//! key or a motion.

use x11rb::protocol::xinput::{ConnectionExt as _, GrabOwner};
use x11rb::protocol::xproto::{
    ConnectionExt as _, EventMask, GrabMode, GrabStatus, MapState, Window,
};

use super::State;

/// How deep a grab's windows are followed (as `root_child`).
const DEEPEST: usize = 64;

impl State {
    /// Whether another client holds master `device` grabbed, as the X server says; None: it did not answer. The grab
    /// asked for is on a window of the bridge's that is seen only while the pointer is away (`cover`), at a time later
    /// than the X server's now: `GrabDevice` (dix/events.c) answers AlreadyGrabbed before it looks at either, and makes
    /// no grab whatever else it answers.
    pub(super) fn master_grabbed(&self, device: u16) -> Option<bool> {
        let later = (super::monotonic_millis() as u32).wrapping_add(1 << 30);
        self.x
            .xinput_xi_grab_device(
                self.cover,
                later,
                x11rb::NONE,
                device,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                GrabOwner::NO_OWNER,
                &[],
            )
            .ok()?
            .reply()
            .ok()
            .map(|r| r.status == GrabStatus::ALREADY_GRABBED)
    }

    /// Whether the active grab of master `device` that named `windows` is over. A window of them that can't be seen
    /// now had it ended, whoever holds the device since.
    pub(super) fn grab_over(&self, device: u16, windows: &[Window]) -> bool {
        let asked: Vec<_> = windows
            .iter()
            .map(|w| self.x.get_window_attributes(*w))
            .collect();
        let held = self.master_grabbed(device);
        let seen = asked.into_iter().all(|c| {
            c.ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|a| a.map_state == MapState::VIEWABLE)
        });
        !seen || held == Some(false)
    }

    /// The windows a grab on `w` hangs on: `w` and those it is in, below the root. Each is watched for its unmap, its
    /// destroy, its reparent and its configure, but for a shown window, whose events come by the root's selection.
    pub(super) fn grab_windows(&self, w: Window) -> Vec<Window> {
        let mut on = Vec::new();
        let mut cur = w;
        while cur != self.root && cur != x11rb::NONE && on.len() < DEEPEST {
            on.push(cur);
            if self.windows.contains_key(&cur) {
                break;
            }
            if let Err(e) = self.heard.keep(&self.x, cur, EventMask::STRUCTURE_NOTIFY) {
                crate::vlog!("-showwindows: can't watch grab window {cur:#x}: {e}");
                break;
            }
            // (read after the selection: from here on a reparent is heard)
            let Some(tree) = self.x.query_tree(cur).ok().and_then(|c| c.reply().ok()) else {
                crate::vlog!("-showwindows: can't watch grab window {cur:#x}: it is gone");
                break;
            };
            cur = tree.parent;
        }
        on
    }

    /// `w` was unmapped, destroyed or reparented: the grabs that hang on it are over if the X server says so.
    pub(super) fn grab_window_changed(&mut self, w: Window) {
        self.keyboard_grabs_asked(Some(w));
        if self.confines_asked(Some(w)) {
            self.update_confine();
        }
    }

    /// Facts were lost, an ungrab maybe among them: every grab the bridge follows is asked for.
    pub(super) fn grab_facts_lost(&mut self) {
        self.keyboard_grabs_asked(None);
        if self.confines_asked(None) {
            self.update_confine();
        }
    }
}
