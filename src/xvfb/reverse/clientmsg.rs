//! A client's requests to the window manager: the ClientMessage events
//! sent to the root (EWMH and ICCCM), for shown windows.

use wayland_protocols::xdg::shell::client::xdg_toplevel;
use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt as _, PropMode};
use x11rb::wrapper::ConnectionExt as _;

use super::{Role, State};

impl State {
    /// A client's request to the window manager: `_NET_WM_STATE` (maximise,
    /// fullscreen, hidden) and ICCCM's `WM_CHANGE_STATE` (iconify), for a
    /// shown toplevel.
    pub(super) fn client_message(&mut self, e: ClientMessageEvent) {
        if e.type_ == self.atoms.net_request_frame_extents {
            let d = e.data.as_data32();
            let target = if d[0] != 0 { d[0] } else { e.window };
            self.answer_frame_extents(target);
            return;
        }
        if self.state_synced_toplevel(e.window) && self.sync_client_message(&e) {
            return;
        }
        let d = e.data.as_data32();
        let a = &self.atoms;
        let Some(s) = self.windows.get(&e.window) else {
            return;
        };
        let Role::Toplevel(t) = &s.role else {
            return;
        };
        if e.type_ == a.net_wm_state {
            crate::vlog!(
                "-showwindows: {:#x} _NET_WM_STATE request {:?}",
                e.window,
                d
            );
            let want = |cur: bool| match d[0] {
                0 => false,
                1 => true,
                _ => !cur,
            };
            let props = [d[1], d[2]];
            if props.contains(&a.net_wm_state_fullscreen) {
                let on = want(s.fullscreen);
                if on {
                    t.set_fullscreen(None);
                } else {
                    t.unset_fullscreen();
                }
                // A window manager adds _NET_WM_STATE_FULLSCREEN when it
                // accepts the request, not only once the compositor has
                // configured it: a client that changes its RandR mode right
                // after asking (SDL) then has the fullscreen state the mode
                // emulation looks for, with no race on re-entry.
                self.set_net_wm_state(e.window, s.maximized, on);
                crate::log!("-showwindows: {:#x} asks for fullscreen {}", e.window, on);
            }
            if props.contains(&a.net_wm_state_max_vert) || props.contains(&a.net_wm_state_max_horz)
            {
                if want(s.maximized) {
                    t.set_maximized();
                } else {
                    t.unset_maximized();
                }
                crate::log!(
                    "-showwindows: {:#x} asks to be maximised {}",
                    e.window,
                    want(s.maximized)
                );
            }
            if props.contains(&a.net_wm_state_hidden) && want(false) {
                t.set_minimized();
                // leave case: minimise restores an emulated mode
                let _ = self.x.delete_property(e.window, self.atoms.emulated_mode);
            }
        } else if e.type_ == a.wm_change_state && d[0] == 3 {
            t.set_minimized();
            let _ = self.x.delete_property(e.window, self.atoms.emulated_mode);
            crate::log!("-showwindows: {:#x} iconifies itself: minimised", e.window);
        } else if e.type_ == a.net_wm_moveresize {
            // [x_root, y_root, direction, button, source]: an interactive move
            // or resize for the press that is down now, as the desktop does it
            let Some(seat) = self.seat.as_ref() else {
                return;
            };
            if self.buttons_down.is_empty() {
                return;
            }
            let edge = match d[2] {
                0 => xdg_toplevel::ResizeEdge::TopLeft,
                1 => xdg_toplevel::ResizeEdge::Top,
                2 => xdg_toplevel::ResizeEdge::TopRight,
                3 => xdg_toplevel::ResizeEdge::Right,
                4 => xdg_toplevel::ResizeEdge::BottomRight,
                5 => xdg_toplevel::ResizeEdge::Bottom,
                6 => xdg_toplevel::ResizeEdge::BottomLeft,
                7 => xdg_toplevel::ResizeEdge::Left,
                8 => {
                    t._move(seat, self.press_serial);
                    crate::log!(
                        "-showwindows: {:#x} asks for a move: the desktop moves its window",
                        e.window
                    );
                    self.moving = Some(e.window);
                    self.moving_pos = None;
                    return;
                }
                _ => return,
            };
            t.resize(seat, self.press_serial, edge);
            crate::log!(
                "-showwindows: {:#x} asks for a resize ({edge:?}): the desktop resizes its window",
                e.window
            );
        }
    }

    /// With window state synced (the extension, whether or not the layout
    /// fits): `_NET_ACTIVE_WINDOW` (through the raise gating), and
    /// `_NET_WM_STATE`'s keep-above and attention (the bridge, as the window
    /// manager, keeps the property). True: nothing more to do with it.
    fn sync_client_message(&mut self, e: &ClientMessageEvent) -> bool {
        let a = &self.atoms;
        let (active, state_atom) = (a.net_active_window, a.net_wm_state);
        let ours = [
            a.net_wm_state_above,
            a.net_wm_state_stays_on_top,
            a.net_wm_state_demands_attention,
        ];
        if e.type_ == active {
            self.raise_request(e.window, "asks to be activated");
            return true;
        }
        if e.type_ != state_atom {
            return false;
        }
        let d = e.data.as_data32();
        let props = [d[1], d[2]];
        if !props.iter().any(|p| ours.contains(p)) {
            return false;
        }
        let mut v = self.net_wm_state(e.window);
        let mut changed = false;
        for atom in ours {
            if !props.contains(&atom) {
                continue;
            }
            let cur = v.contains(&atom);
            let want = match d[0] {
                0 => false,
                1 => true,
                _ => !cur,
            };
            if want != cur {
                if want {
                    v.push(atom);
                } else {
                    v.retain(|x| *x != atom);
                }
                changed = true;
            }
        }
        if changed {
            let _ = self.x.change_property32(
                PropMode::REPLACE,
                e.window,
                state_atom,
                AtomEnum::ATOM,
                &v,
            );
        }
        self.sync_flags(e.window);
        false // its maximise and fullscreen parts, if any, as before
    }
}
