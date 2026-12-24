//! A client's requests to the window manager: the ClientMessage events
//! sent to the root (EWMH and ICCCM), for shown windows.

use wayland_client::{Connection as WlConnection, Proxy as _};
use wayland_protocols::xdg::shell::client::xdg_toplevel;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, StackMode,
};

use super::{
    FullscreenMark, Role, State, Window, decor, menu_surface_point, monotonic_ms, winsync, wmstate,
};
use crate::xvfb::winsync::Request;

impl State {
    /// A client's request to the window manager: `_NET_WM_STATE` (as
    /// mutter's handler applies it: `wmstate::request`), ICCCM's
    /// `WM_CHANGE_STATE` (iconify), `_NET_WM_MOVERESIZE` and
    /// `_GTK_SHOW_WINDOW_MENU`, for a shown toplevel.
    pub(super) fn client_message(&mut self, e: ClientMessageEvent) {
        // P2: the pong, on the root, type WM_PROTOCOLS, data[0] =
        // _NET_WM_PING; mutter matches it on data[1] alone. This comes
        // before the per-window lookup (its window is the root).
        if e.window == self.root && e.type_ == self.atoms.wm_protocols {
            let d = e.data.as_data32();
            if d[0] == self.atoms.net_wm_ping {
                self.ping_pong(d[1]);
            }
            return;
        }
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
                // EWMH: data[0] is the action's time; 0 for a ClientMessage
                // means the current event's time, which is 0 (mutter then
                // sends a delete with time 0 and no ping: measured on R)
                let t = e.data.as_data32()[0];
                self.close_window(e.window, Some(t));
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
        // E8: the root's workspace requests. These come before the
        // per-window lookup: their window is the root, which is not a shown
        // toplevel.
        if e.window == self.root && self.workspace_root_message(&e) {
            return;
        }
        if self.workspace_window_message(&e) {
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
            // E10: a fullscreen request that waits for the window's
            // SetMaximized calls (`Shown::fullscreen_after`)
            let mut fullscreen_after = None;
            // E10: the axes asked of the desktop, which its reports must
            // carry before they say otherwise (`wmstate::AskedAxes`)
            let mut asked_axes = None;
            // the maximise (both axes) the request leaves asked
            let mut asked_max = None;
            if let Some(on) = asks.fullscreen {
                if s.axes.unanswered() || s.fullscreen_after.is_some() {
                    // E10: a maximise asked before it went to the extension
                    // (D-Bus), which reaches the shell apart from xdg-shell's
                    // requests: this one goes once the extension answered,
                    // so mutter reads it after the maximise, as the client
                    // asked them (a fullscreen window is not maximised)
                    fullscreen_after = Some(on);
                    crate::vlog!(
                        "-showwindows: {:#x}'s fullscreen request waits for the desktop's answer to its maximise",
                        e.window
                    );
                } else {
                    // the compositor's configures sent before it reads this
                    // request still say the state before it: a sync right
                    // before it marks where it is read
                    // (`Shown::fullscreen_due`)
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
            // E10: the axes now asked, for a request before the first frame
            let mut first_axes = None;
            // tiled to a side by the desktop (GNOME's left/right half tile:
            // vertical, with the side's edge; the last configure's tiled
            // edges, `update_edge_constraints`)
            let side_tiled = {
                let edges = |e: u8| s.tiles & e == e;
                !s.maximized
                    && edges(decor::TILE_TOP | decor::TILE_BOTTOM)
                    && s.tiles & (decor::TILE_LEFT | decor::TILE_RIGHT) != 0
            };
            if let Some(m) = asks.maximize {
                // E10: with the extension's `maximize-axes` each named axis
                // is carried out on its own, as mutter does (xdg-shell would
                // maximise both); without it, or while the extension is away,
                // one axis still collapses to a full maximise, as before. Both
                // axes go by xdg-shell until the desktop knows the window
                // (`maximize_by_extension`)
                let axes = winsync::maximize_axes(m.horz, m.vert);
                if self.maximize_by_extension(e.window, axes) {
                    let first_frame = self.windows.get(&e.window).is_some_and(|s| s.frames == 0);
                    // (before its first frame a window with no position
                    // hints is not placed on the free axis: no Wayland window
                    // is placed before its first buffer, constraints.c:581,
                    // nor one maximised on an axis; on GNOME's own Xwayland
                    // mutter placed the X window at manage, before the
                    // request: docs/limitations.md)
                    if let Some(sync) = self.sync.as_mut() {
                        sync.tell(Request::SetMaximized {
                            xid: e.window,
                            axes,
                            on: m.on,
                        });
                    }
                    // the state has it from here on, as mutter sets its own
                    // (the property: with its size, `told`); the desktop's
                    // report confirms it.
                    // mutter's maximise of a window tiled to a side drops the
                    // tile and its vertical axis first (window.c:2912-2920
                    // `set_maximize_flags`): ADD HORZ leaves HORZ alone, in
                    // one write
                    let mut vert_asked = m.vert.then_some(m.on);
                    if m.on && side_tiled && ((m.horz && !wm.max_horz) || (m.vert && !wm.max_vert))
                    {
                        wm.max_vert = false;
                        vert_asked = Some(m.vert);
                    }
                    if m.horz {
                        wm.max_horz = m.on;
                    }
                    if m.vert {
                        wm.max_vert = m.on;
                    }
                    if first_frame {
                        first_axes = Some(winsync::maximize_axes(wm.max_horz, wm.max_vert));
                    }
                    asked_axes = Some((m.horz.then_some(m.on), vert_asked));
                    asked_max = Some(wm.max_horz && wm.max_vert);
                    crate::log!(
                        "-showwindows: {:#x} asks to be maximised {}{}",
                        e.window,
                        m.on,
                        match axes {
                            1 => " (horizontally only)",
                            2 => " (vertically only)",
                            _ => "",
                        }
                    );
                } else {
                    if m.on {
                        t.set_maximized();
                    } else {
                        t.unset_maximized();
                    }
                    asked_max = Some(m.on);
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
            }
            let now = (self.commit_clock)();
            if let Some(s) = self.windows.get_mut(&e.window) {
                // (the axes before this request)
                let had = s.first_axes.is_some() || s.wm.max_horz || s.wm.max_vert;
                s.wm = wm;
                // a request of its own: the state it names is no longer
                // what was asked at map (`wmstate::Answers::superseded`)
                s.answers.superseded(&asks);
                // (what a configure before the first frame is to settle to:
                // xdg-shell maximises both axes, the extension the axes now
                // asked)
                if let Some(max) = asked_max {
                    s.asked.0 = max;
                }
                if let Some(full) = asks.fullscreen {
                    s.asked.1 = full;
                }
                // (the property's other states change with their size: `told`)
                match asks.fullscreen {
                    Some(true) => s.told.fullscreen = true,
                    // the one this request takes back never went out
                    Some(false) if s.fullscreen_after == Some(true) => {
                        s.told.fullscreen = false;
                    }
                    _ => {}
                }
                s.fullscreen_due.extend(mark);
                if fullscreen_after.is_some() {
                    s.fullscreen_after = fullscreen_after;
                }
                if let Some((horz, vert)) = asked_axes {
                    s.axes.ask(horz, vert, Some(now));
                    // (the SetMaximized told above: its answer is counted,
                    // `axes_answered`)
                    s.axes.told();
                }
                // E10: a request through the extension before the first
                // frame: the frame waits (bounded) for the configure that
                // carries the axes now asked, as a pre-map one-axis maximise
                // does, so neither the state before the request nor a
                // maximise it undoes is painted (verifier V2), or until the
                // extension answered it and one roundtrip more (`AxesMark`):
                // mutter's configures for it are in by then. With no axis
                // left of axes it had only that roundtrip ends it: the
                // extension may have carried out the pre-map axis already,
                // and its configures race the request
                if let Some(target) = first_axes {
                    s.first_axes = (!wm.fullscreen && (target != 0 || had))
                        .then(|| (target, s.first_axes.map_or(now, |(_, at)| at)));
                }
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
            if let Some(on) = asks.sticky
                && self.state_synced()
                && self.sync.as_ref().is_some_and(|s| s.has("sticky"))
            {
                if let Some(sync) = self.sync.as_mut() {
                    sync.tell(Request::Stick { xid: e.window, on });
                }
                crate::log!(
                    "-showwindows: {:#x} asks to {} on all workspaces",
                    e.window,
                    if on { "be" } else { "stop being" }
                );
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
            // (menu_surface_point is surface-local already)
            let t = t.clone();
            self.show_window_menu_at(&t, serial, (p.0.round() as i32, p.1.round() as i32));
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
                    self.grab_asked = true;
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
            self.start_resize(e.window, self.press_serial, edge);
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

    /// E8: a workspace request on the root: `_NET_CURRENT_DESKTOP` activates
    /// a workspace and `_NET_NUMBER_OF_DESKTOPS` sets the count preference,
    /// as mutter's client-message handlers do. True: it was one of ours.
    fn workspace_root_message(&mut self, e: &ClientMessageEvent) -> bool {
        if e.type_ == self.atoms.net_showing_desktop {
            self.showing_desktop_message(e);
            return true;
        }
        let current = e.type_ == self.atoms.net_current_desktop;
        if !current && e.type_ != self.atoms.net_number_of_desktops {
            return false;
        }
        let d = e.data.as_data32();
        let Some(sync) = self.sync.as_ref() else {
            return true;
        };
        if !self.state_synced() || !sync.has("workspace-requests") {
            return true;
        }
        if current {
            let index = d[0] as i32;
            if d[0] >= 0x8000_0000
                || sync
                    .workspaces
                    .as_ref()
                    .is_some_and(|w| index as usize >= w.list.len())
            {
                self.workspace_refused("_NET_CURRENT_DESKTOP", index);
                return true;
            }
            // as mutter's handler: the X message's time, with 0 replaced by
            // the current time
            let timestamp = if d[1] == 0 {
                monotonic_ms().unwrap_or(0)
            } else {
                d[1]
            };
            if let Some(sync) = self.sync.as_mut() {
                sync.tell(Request::ActivateWorkspace { index, timestamp });
            }
            crate::vlog!(
                "-showwindows: _NET_CURRENT_DESKTOP asks for workspace {index} (timestamp {timestamp}): the desktop switches"
            );
        } else if let Some(sync) = self.sync.as_mut() {
            let count = d[0] as i32;
            sync.tell(Request::SetNumWorkspaces { count });
            crate::vlog!(
                "-showwindows: _NET_NUMBER_OF_DESKTOPS asks for {count} workspaces: the desktop sets the preference"
            );
        }
        true
    }

    /// E9/W13: a `_NET_SHOWING_DESKTOP` request on the root shows (data[0]
    /// != 0) or unshows the desktop, as mutter's handler does, where the
    /// extension can (`show-desktop`, `ShowDesktop`). mutter 50.1 exports no
    /// way to, so on GNOME 50.1 it is ignored (logged once). It is not
    /// emulated by minimising every window: that is another state (each
    /// window minimised, the flag unset, and no unshow brings them back).
    fn showing_desktop_message(&mut self, e: &ClientMessageEvent) {
        let on = e.data.as_data32()[0] != 0;
        let what = if on { "show" } else { "unshow" };
        let can = self.state_synced() && self.sync.as_ref().is_some_and(|s| s.has("show-desktop"));
        if can && let Some(sync) = self.sync.as_mut() {
            sync.tell(Request::ShowDesktop { on });
            crate::vlog!("-showwindows: _NET_SHOWING_DESKTOP asks to {what} the desktop");
        } else if !self.showing_desktop_ignored {
            self.showing_desktop_ignored = true;
            crate::log!(
                "-showwindows: an X client's _NET_SHOWING_DESKTOP ({what} the desktop) is ignored: the desktop offers no way to show the desktop (the window extension has no show-desktop; GNOME 50.1 exports none)"
            );
        } else {
            crate::vlog!("-showwindows: _NET_SHOWING_DESKTOP ({what} the desktop) ignored");
        }
    }

    /// E8/W4: a window's `_NET_WM_DESKTOP` request: move it to that workspace
    /// (an index that does not exist is ignored, as mutter ignores it) or,
    /// for 0xFFFFFFFF, stick it. True: it was this request.
    fn workspace_window_message(&mut self, e: &ClientMessageEvent) -> bool {
        if e.type_ != self.atoms.net_wm_desktop || !self.is_toplevel(e.window) {
            return e.type_ == self.atoms.net_wm_desktop;
        }
        let d = e.data.as_data32();
        let Some(sync) = self.sync.as_ref() else {
            return true;
        };
        if !self.state_synced() {
            return true;
        }
        if d[0] == u32::MAX {
            if !sync.has("sticky") {
                return true;
            }
            if let Some(sync) = self.sync.as_mut() {
                sync.tell(Request::Stick {
                    xid: e.window,
                    on: true,
                });
            }
            if let Some(s) = self.windows.get_mut(&e.window) {
                s.wm.sticky = true;
            }
            crate::log!("-showwindows: {:#x} asks to be on all workspaces", e.window);
            self.publish_state(e.window);
            return true;
        }
        if !sync.has("workspace-requests") {
            return true;
        }
        let index = d[0] as i32;
        if sync
            .workspaces
            .as_ref()
            .is_some_and(|w| index as usize >= w.list.len())
        {
            self.workspace_refused("_NET_WM_DESKTOP", index);
            return true;
        }
        if let Some(sync) = self.sync.as_mut() {
            sync.tell(Request::SetWorkspace {
                xid: e.window,
                index,
            });
        }
        // mutter's change_workspace clears the sticky request
        if let Some(s) = self.windows.get_mut(&e.window) {
            s.wm.sticky = false;
        }
        crate::log!("-showwindows: {:#x} asks for workspace {index}", e.window);
        self.publish_state(e.window);
        true
    }

    /// Logs an out-of-range workspace request once (then ignores it, as
    /// mutter ignores it).
    fn workspace_refused(&mut self, what: &str, index: i32) {
        let first = self.sync.as_mut().is_some_and(|s| {
            let first = !s.workspace_refused;
            s.workspace_refused = true;
            first
        });
        if first {
            crate::log!(
                "-showwindows: {what} asks for workspace {index}, which does not exist: ignored"
            );
        } else {
            crate::vlog!(
                "-showwindows: {what} asks for workspace {index}, which does not exist: ignored"
            );
        }
    }

    /// With window state synced (the extension, whether or not the layout
    /// fits) or xdg_activation_v1 bound: `_NET_ACTIVE_WINDOW`, by GNOME's
    /// activation rule (the request's source indication and timestamp;
    /// `activation::decide`). True: nothing more to do with it.
    fn sync_client_message(&mut self, e: &ClientMessageEvent) -> bool {
        if e.type_ == self.atoms.net_active_window {
            let d = e.data.as_data32();
            self.net_active_window(e.window, d[0], d[1], "asks to be activated");
            // P2: mutter's activation pings the window with the request's
            // time (`meta_window_activate_full`)
            self.ping_activate(e.window, d[1]);
            return true;
        }
        false
    }
}
