//! A client's requests to the window manager: the ClientMessage events
//! sent to the root (EWMH and ICCCM), for shown windows.

use wayland_client::{Connection as WlConnection, Proxy as _};
use wayland_protocols::xdg::shell::client::xdg_toplevel;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, StackMode,
};

use super::{FullscreenMark, Role, State, Window, menu_surface_point, wmstate};

impl State {
    /// A client's request to the window manager: `_NET_WM_STATE` (as
    /// mutter's handler applies it: `wmstate::request`), ICCCM's
    /// `WM_CHANGE_STATE` (iconify), `_NET_WM_MOVERESIZE` and
    /// `_GTK_SHOW_WINDOW_MENU`, for a shown toplevel.
    pub(super) fn client_message(&mut self, e: ClientMessageEvent) {
        if e.type_ == self.atoms.net_request_frame_extents {
            let d = e.data.as_data32();
            let target = if d[0] != 0 { d[0] } else { e.window };
            self.answer_frame_extents(target);
            return;
        }
        // the pager's close request (wmctrl -c): WM_DELETE_WINDOW when the
        // client takes it, else its connection goes, as mutter's
        // meta_window_delete
        if e.type_ == self.atoms.net_close_window {
            if self.is_toplevel(e.window) {
                self.close_window(e.window);
            }
            return;
        }
        // the pager's restack request: like a ConfigureRequest's stacking,
        // so the desktop stays the stacking authority (the raise gating sees
        // it and X goes back to the desktop's order)
        if e.type_ == self.atoms.net_restack_window {
            self.net_restack_window(&e);
            return;
        }
        if (self.state_synced_toplevel(e.window) || self.activation_toplevel(e.window))
            && self.sync_client_message(&e)
        {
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
            // the window manager's state changes as mutter changes it; a
            // HIDDEN request does nothing (EWMH and mutter leave minimising
            // to WM_CHANGE_STATE), nor do STAYS_ON_TOP and SHADED, which
            // mutter does not know
            let mut wm = s.wm;
            let mut asks = wmstate::request(&mut wm, d[0], d[1], d[2], &a.state());
            // W9d: mutter refuses the requests its features do not allow
            // (`has_maximize_func`, `has_fullscreen_func`); the refused part
            // of the request changes nothing
            let features = self.window_features(e.window);
            if asks.fullscreen.is_some() && !features.fullscreen {
                crate::vlog!(
                    "-showwindows: {:#x} asks for fullscreen but may not be fullscreen: refused",
                    e.window
                );
                asks.fullscreen = None;
            }
            if asks.maximize.is_some() && !features.maximize {
                crate::vlog!(
                    "-showwindows: {:#x} asks to be maximised but may not be: refused",
                    e.window
                );
                asks.maximize = None;
            }
            let mut mark = None;
            if let Some(on) = asks.fullscreen {
                // the compositor's configures sent before it reads this
                // request still say the state before it: a sync right before
                // it marks where it is read (`Shown::fullscreen_due`)
                mark = t.backend().upgrade().map(|b| {
                    WlConnection::from_backend(b)
                        .display()
                        .sync(&self.qh, FullscreenMark(e.window))
                });
                if on {
                    t.set_fullscreen(None);
                } else {
                    t.unset_fullscreen();
                }
                // A window manager adds _NET_WM_STATE_FULLSCREEN when it
                // accepts the request, not only once the compositor has
                // configured it (mutter does at once): a client that changes
                // its RandR mode right after asking (SDL) then has the
                // fullscreen state the mode emulation looks for, with no
                // race on re-entry.
                wm.fullscreen = on;
                crate::log!("-showwindows: {:#x} asks for fullscreen {}", e.window, on);
            }
            if let Some(m) = asks.maximize {
                // xdg-shell maximises both axes (one-axis maximise is not
                // carried out: the window is maximised or restored whole)
                if m.on {
                    t.set_maximized();
                } else {
                    t.unset_maximized();
                }
                let axes = match (m.horz, m.vert) {
                    (true, true) => "",
                    (true, false) => " (horizontally only: the desktop does both axes)",
                    _ => " (vertically only: the desktop does both axes)",
                };
                crate::log!(
                    "-showwindows: {:#x} asks to be maximised {}{axes}",
                    e.window,
                    m.on
                );
            }
            if let Some(s) = self.windows.get_mut(&e.window) {
                s.wm = wm;
                // a request of its own: the state it names is no longer
                // what was asked at map (`wmstate::Answers::superseded`)
                s.answers.superseded(&asks);
                s.fullscreen_due.extend(mark);
            }
            if asks.fullscreen == Some(true) {
                // a fullscreen window loses move, resize and maximise; its
                // header is hidden, so only the hint is rewritten
                self.publish_allowed_actions(e.window);
            } else if asks.fullscreen == Some(false) {
                // leaving fullscreen gives the functions back to the header
                self.refresh_actions(e.window);
            }
            if asks.attention {
                // told again even when it was (mutter decides afresh)
                self.ask_attention(e.window);
            }
            // a SKIP_* request may change the effective skip-taskbar
            // (E2: the type's forced skips are mutter's too)
            self.refresh_skips(e.window);
            // keep-above and attention go to the desktop (with the window
            // sync), and the property follows
            self.sync_flags(e.window);
            self.publish_state(e.window);
        } else if e.type_ == a.wm_change_state && d[0] == 3 {
            // W9d: mutter refuses the iconify without `has_minimize_func`
            if !self.window_features(e.window).minimize {
                crate::vlog!(
                    "-showwindows: {:#x} asks to be minimised but may not be: refused",
                    e.window
                );
                return;
            }
            t.set_minimized();
            let _ = self.x.delete_property(e.window, self.atoms.emulated_mode);
            crate::log!("-showwindows: {:#x} iconifies itself: minimised", e.window);
        } else if e.type_ == a.gtk_show_window_menu {
            // [device, x_root, y_root]: GTK 3's client-side title bar press
            // asks for GNOME's window menu at the pointer, as on Xwayland.
            // mutter checks the press's input serial, so use the last one on
            // this window's surface, not another window's.
            let serial = s.press_serial;
            if serial == 0 {
                crate::vlog!(
                    "-showwindows: {:#x} asks for the window menu but no press serial is held for it",
                    e.window
                );
                return;
            }
            let p = menu_surface_point(
                (s.x, s.y),
                s.frame.content_origin(),
                (d[1] as i32, d[2] as i32),
                self.scale(),
            );
            crate::log!(
                "-showwindows: {:#x} asks for GNOME's window menu at {},{} (serial {serial})",
                e.window,
                p.0.round() as i32,
                p.1.round() as i32
            );
            self.show_window_menu(t, serial, p);
        } else if e.type_ == a.net_wm_moveresize {
            // [x_root, y_root, direction, button, source]: an interactive move
            // or resize for the press that is down now, as the desktop does it
            if d[2] == 11 {
                // _NET_WM_MOVERESIZE_CANCEL: mutter ends its own drag (a
                // private operation), but the bridge's moves and resizes are
                // mutter's grabs, so there is nothing here to cancel; a
                // no-op, as documented in no-split.md.
                crate::vlog!(
                    "-showwindows: {:#x} asks to cancel the interactive move/resize: nothing to cancel (the desktop owns the drag)",
                    e.window
                );
                return;
            }
            let Some(seat) = self.seat.as_ref() else {
                return;
            };
            if self.buttons_down.is_empty() {
                return;
            }
            // W9d: mutter refuses a move without `has_move_func` and a resize
            // without `has_resize_func`
            let features = self.window_features(e.window);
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
                    if !features.move_ {
                        crate::vlog!(
                            "-showwindows: {:#x} asks for a move but may not be moved: refused",
                            e.window
                        );
                        return;
                    }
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
            if !features.resize {
                crate::vlog!(
                    "-showwindows: {:#x} asks for a resize but may not be resized: refused",
                    e.window
                );
                return;
            }
            t.resize(seat, self.press_serial, edge);
            crate::log!(
                "-showwindows: {:#x} asks for a resize ({edge:?}): the desktop resizes its window",
                e.window
            );
        }
    }

    /// `_NET_RESTACK_WINDOW`: restack `e.window` relative to the sibling in
    /// `data.l[1]` with the stack detail in `data.l[2]` (EWMH: the same
    /// values as a ConfigureWindow stack mode). Without the extension X does
    /// what was asked; with it, `x_restacked` applies the raise gating and
    /// returns X to the desktop's order, as for a client's own restack.
    fn net_restack_window(&mut self, e: &ClientMessageEvent) {
        let d = e.data.as_data32();
        let w = e.window;
        if !self.is_toplevel(w) {
            return;
        }
        let detail = d[2];
        let mode = match detail {
            0 => StackMode::ABOVE,
            1 => StackMode::BELOW,
            2 => StackMode::TOP_IF,
            3 => StackMode::BOTTOM_IF,
            4 => StackMode::OPPOSITE,
            _ => return,
        };
        // EWMH: a nonzero sibling must be a managed window too; one that is
        // not leaves the request alone, as mutter ignores it
        let sibling = Window::from(d[1]);
        let sibling = if sibling == x11rb::NONE {
            None
        } else if self.is_toplevel(sibling) && sibling != w {
            Some(sibling)
        } else {
            return;
        };
        let mut aux = ConfigureWindowAux::new().stack_mode(mode);
        if let Some(s) = sibling {
            aux = aux.sibling(s);
        }
        if self.x.configure_window(w, &aux).is_err() {
            return;
        }
        crate::vlog!(
            "-showwindows: {w:#x} asks to restack (detail {detail}, sibling {sibling:#x?})"
        );
        self.x_restacked(w);
    }

    /// With window state synced (the extension, whether or not the layout
    /// fits) or xdg_activation_v1 bound: `_NET_ACTIVE_WINDOW`, by GNOME's
    /// activation rule (the request's source indication and timestamp;
    /// `activation::decide`). True: nothing more to do with it.
    fn sync_client_message(&mut self, e: &ClientMessageEvent) -> bool {
        if e.type_ == self.atoms.net_active_window {
            let d = e.data.as_data32();
            self.net_active_window(e.window, d[0], d[1], "asks to be activated");
            return true;
        }
        false
    }
}
