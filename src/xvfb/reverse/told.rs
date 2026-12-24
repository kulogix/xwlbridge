//! What `_NET_WM_STATE` says of a toplevel's maximised axes and of its
//! fullscreen state, and when: in mutter's order with the X window's size.
//!
//! A client that has a maximised window's size before it knows that it is
//! maximised takes that size for its own: GTK 4 asks for it again at the
//! restore, and Qt saves it. So the property's part of a change goes in the
//! turn, and in the write, that resizes the X window for it, on the side
//! mutter 50.1 has it on its own Xwayland:
//! - a maximise, a one-axis maximise and a side tile: the state, then the
//!   size (`meta_window_maximize_internal`, then `meta_window_move_resize`:
//!   core/window.c:2874 and 2944, 3316 and 3336);
//! - a restore, of one axis too: the size, then the state (3572 and 3577);
//! - fullscreen, entered and left: the state, then the size (3648 and 3683,
//!   3741 and 3747).
//!
//! That is the order `_GTK_EDGE_CONSTRAINTS` has too, so one rule decides
//! both ([`csd::Edges::restored_from`]).
//!
//! The configure carries both halves, so it says the state ([`max_axes`]).
//! The window extension's report of the same change (`desktop_max_axes`)
//! comes by D-Bus, some 10 ms later, and a client's request comes before the
//! desktop did anything: both change what the window manager knows
//! (`Shown::wm`: what a TOGGLE tests), not what the property says. mutter
//! sends a configure for every change of a window's state, but the extension
//! can come after one (it was off when the user tiled the window). So a
//! report that differs from the property is taken once every configure sent
//! before it is in ([`State::told_reported`]).
//!
//! A client's own request for fullscreen is the exception: the property has
//! it at once, as mutter's handler sets it. A game sets its RandR mode right
//! after asking, and the mode emulation looks for the atom then.

use wayland_client::{Connection as WlConnection, Proxy as _};
use x11rb::protocol::xproto::Window;

use super::{Configured, Role, State, csd};
use crate::xvfb::{decor, wmstate};

/// A `wl_display.sync` sent for shown window `.0` at a report of the desktop
/// that differs from the property ([`State::told_reported`]): the configures
/// sent before the report come before its `done`.
#[derive(Clone, Copy, Debug)]
pub(super) struct ToldMark(pub Window);

/// The states that come with a size, as `_NET_WM_STATE` says them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Told {
    /// Maximised (horizontally, vertically).
    pub max: (bool, bool),
    pub fullscreen: bool,
}

impl Told {
    /// Those of the window manager's state `s`.
    pub fn of(s: &wmstate::WinState) -> Told {
        Told {
            max: (s.max_horz, s.max_vert),
            fullscreen: s.fullscreen,
        }
    }

    /// `s` as the property says it.
    pub fn publish(self, s: wmstate::WinState) -> wmstate::WinState {
        wmstate::WinState {
            max_horz: self.max.0,
            max_vert: self.max.1,
            fullscreen: self.fullscreen,
            ..s
        }
    }
}

/// The restores of one batch of configures whose size is still to be asked of
/// X, by a later configure of the batch: what the property says after it.
/// mutter answers the first restore of a window that opened maximised with
/// two (one that leaves the size to the client, then the one for the
/// rectangle the window extension gives it).
#[derive(Default)]
pub(super) struct Restores(Vec<(Window, Told)>);

impl Restores {
    fn take(&mut self, w: Window) -> Option<Told> {
        let i = self.0.iter().position(|(x, _)| *x == w)?;
        Some(self.0.swap_remove(i).1)
    }
}

/// The maximised axes, (horizontal, vertical), of a window that mutter
/// configured `maximized` and with the tiled edges `tiles`
/// (`update_edge_constraints`, core/window.c:3183-3237, sent by `fill_states`,
/// wayland/meta-wayland-xdg-shell.c:721 and 736-759): both are MAXIMIZED; the
/// vertical one alone is the top and bottom edge, and a side tile, which has
/// its side's edge too and its partner's with one, is maximised vertically;
/// what has only the left and right edge is maximised horizontally.
pub(super) fn max_axes(maximized: bool, tiles: u8) -> (bool, bool) {
    let edges = |e: u8| tiles & e == e;
    let vert = edges(decor::TILE_TOP | decor::TILE_BOTTOM);
    if maximized {
        (true, true)
    } else {
        (!vert && edges(decor::TILE_LEFT | decor::TILE_RIGHT), vert)
    }
}

impl State {
    /// Before configure `c` is worked: writes what mutter writes before the
    /// size, and keeps what comes after it in `restores`.
    pub(super) fn tell_before_size(&mut self, c: &Configured, restores: &mut Restores) {
        let w = c.window;
        if let Some(told) = restores.take(w) {
            if !self.changes_state(c) {
                restores.0.push((w, told));
                return;
            }
            // (its size went with a state that is over already)
            self.tell(w, told);
            self.publish_state(w);
        }
        match self.told_by(c) {
            Some((told, csd::When::Before)) => {
                self.tell(w, told);
                self.publish_state(w);
            }
            Some((told, csd::When::After)) => restores.0.push((w, told)),
            None => {}
        }
    }

    /// After the size of a configure of `w` that decides X's (`newest`): what
    /// comes after the size is written with the configure's other states
    /// (`configure_states`).
    pub(super) fn tell_after_size(&mut self, w: Window, newest: bool, restores: &mut Restores) {
        if newest && let Some(told) = restores.take(w) {
            self.tell(w, told);
        }
    }

    /// Whether configure `c` is in another state than the one before it.
    fn changes_state(&self, c: &Configured) -> bool {
        let st = c.states;
        self.windows.get(&c.window).is_some_and(|s| {
            (s.maximized, s.fullscreen, s.tiles) != (st.maximized, st.fullscreen, st.tiles)
        })
    }

    /// What the property says from configure `c` on, and whether that goes
    /// before the size of the configure or after it; `None`: `c` is not of a
    /// shown toplevel. Asked before `c` is worked (the window's recorded state
    /// is the one before it).
    fn told_by(&self, c: &Configured) -> Option<(Told, csd::When)> {
        let s = self.windows.get(&c.window)?;
        if !matches!(s.role, Role::Toplevel(_)) {
            return None;
        }
        let st = c.states;
        let was = s.told;
        // not the client leaving its emulated mode (`configure_states`)
        if self.unset_to_present(c.window, st.fullscreen) {
            let told = Told {
                fullscreen: was.fullscreen && s.wm.fullscreen,
                ..was
            };
            return Some((told, csd::When::Before));
        }
        let changed = self.changes_state(c);
        // the rules of what was asked at the map, and of a fullscreen request
        // the desktop has not read, are the window manager's
        // (`wmstate::configured`)
        let mut wm = was.publish(s.wm);
        wmstate::configured(
            &mut wm,
            &mut s.answers.clone(),
            wmstate::Configure {
                changed,
                maximized: st.maximized,
                fullscreen: st.fullscreen,
                // (a request to leave it is not told before a configure says
                // so: one sent before the desktop read it can be the only one)
                before_request: c.before && s.wm.fullscreen,
            },
        );
        let mut told = Told::of(&wm);
        if self.axes_owned(c.window) {
            // (without the extension's `maximize-axes` a tile is no state;
            // the configure before the extension carried out an axis asked
            // before the map changes nothing)
            told.max = if changed {
                max_axes(st.maximized, st.tiles)
            } else {
                was.max
            };
        }
        let edges = self.edges_of(st);
        let when = if edges.restored_from(s.edges.configured_edges()) {
            csd::When::After
        } else {
            csd::When::Before
        };
        Some((told, when))
    }

    /// `_NET_WM_STATE` of shown toplevel `w` says `told` from its next write
    /// on (`publish_state`).
    fn tell(&mut self, w: Window, told: Told) {
        if let Some(s) = self.windows.get_mut(&w)
            && s.told != told
        {
            s.told = told;
            // (what a report before this said is older)
            s.told_due = None;
        }
    }

    /// The first frame of `w` no longer waits for the axes asked before the
    /// map, which no configure carried: the property says those of the last.
    pub(super) fn tell_configured_axes(&mut self, w: Window) {
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        let told = Told {
            max: max_axes(s.maximized, s.tiles),
            ..s.told
        };
        self.tell(w, told);
        self.publish_state(w);
    }

    /// The desktop reported shown toplevel `w` (its axes are
    /// `AskedAxes::reported`). When the property says other axes, the
    /// configures sent before the report are still to come, or there was none
    /// (the extension came after the change): one roundtrip tells
    /// ([`State::told_reports_due`]).
    pub(super) fn told_reported(&mut self, w: Window) {
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if s.told_due.is_some() || s.axes.reported().is_none_or(|max| max == s.told.max) {
            return;
        }
        let Role::Toplevel(t) = &s.role else {
            return;
        };
        s.told_due = t.backend().upgrade().map(|b| {
            WlConnection::from_backend(b)
                .display()
                .sync(&self.qh, ToldMark(w))
        });
    }

    /// The roundtrips of [`State::told_reported`] that came back, after the
    /// configures before them were worked: a property no configure changed
    /// since says the axes of the desktop's last report.
    pub(super) fn told_reports_due(&mut self) {
        for (w, callback) in std::mem::take(&mut self.told_back) {
            let Some(s) = self.windows.get_mut(&w) else {
                continue;
            };
            if s.told_due.as_ref() != Some(&callback) {
                continue;
            }
            s.told_due = None;
            if let Some(max) = s.axes.reported() {
                let told = Told { max, ..s.told };
                self.tell(w, told);
                self.publish_state(w);
            }
        }
    }

    /// Whether a configure of `w` that is not `fullscreen` answers the
    /// bridge's own unset before a presentation enters fullscreen again: not
    /// the client leaving its mode.
    pub(super) fn unset_to_present(&self, w: Window, fullscreen: bool) -> bool {
        !fullscreen
            && self.present_entering.is_some_and(|(pw, at)| {
                pw == w && at.elapsed() < std::time::Duration::from_millis(250)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{TopStates, carries_axes, winsync};
    use super::*;

    #[test]
    fn a_configures_edges_name_the_maximised_axes() {
        use decor::{TILE_ALL, TILE_BOTTOM as B, TILE_LEFT as L, TILE_RIGHT as R, TILE_TOP as T};

        // `update_edge_constraints` (core/window.c:3183-3237), every state
        for (maximized, tiles, want, what) in [
            (false, 0, (false, false), "none"),
            (true, TILE_ALL, (true, true), "both"),
            (
                true,
                0,
                (true, true),
                "both, from a desktop that tiles none",
            ),
            (false, T | B, (false, true), "vertically"),
            (false, L | R, (true, false), "horizontally"),
            (false, T | B | L, (false, true), "the left half"),
            (false, T | B | R, (false, true), "the right half"),
            (false, TILE_ALL, (false, true), "a half with a partner"),
            // (other desktops' corner and edge tiles)
            (false, T | L, (false, false), "a corner"),
            (false, L, (false, false), "one edge"),
        ] {
            assert_eq!(max_axes(maximized, tiles), want, "{what}");
        }
        // and each axis asked before the map is the one its configure carries
        for axes in 1..=3 {
            let st = TopStates {
                maximized: axes == winsync::MAXIMIZE_BOTH,
                tiles: [0, L | R, T | B, TILE_ALL][axes as usize],
                ..TopStates::default()
            };
            assert!(carries_axes(axes, st));
            let (h, v) = max_axes(st.maximized, st.tiles);
            assert_eq!(winsync::maximize_axes(h, v), axes);
        }
    }
}
