//! The window manager's state at a map (v_firstframe step 1): `WM_STATE`,
//! the managed `_NET_WM_STATE` and, after it, `_GTK_EDGE_CONSTRAINTS` (`csd`)
//! are the bridge's first requests at a client's
//! MapNotify, before anything else of the show, as mutter writes them at
//! manage (core/window.c:1447-1448, `set_wm_state` then `set_net_wm_state`)
//! before the client's MapNotify on GNOME's own Xwayland, whose map is
//! redirected.
//!
//! A GTK 3 window draws its first frame right after its MapNotify with GDK's
//! own pre-manage assumption (FOCUSED). Written at the end of show() the
//! managed state reached GTK after that first layout, so GTK drew a restyle
//! frame for it, and a first commit made before then carried the FOCUSED
//! frame: the desktop showed focused, backdrop, focused (review C9, C10).
//!
//! The early value is exactly what show()'s end-of-show `publish_state`
//! writes: both come from [`State::at_manage`], from one batch of the
//! client's pre-map properties ([`MapProps`]), and show() takes over the
//! property's record, so the end-of-show publish writes nothing unless the
//! state changed in between. A window the bridge then does not show gets its
//! own pre-map `_NET_WM_STATE` back and no `WM_STATE`, as mutter writes
//! nothing on a window it does not manage.

use x11rb::connection::Connection as _;
use x11rb::cookie::Cookie;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, GetPropertyReply, MapState, PropMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{State, csd, set_wm_state};
use crate::xvfb::winsync;
use crate::xvfb::wmstate;

/// How many 32-bit values of `_NET_WM_STATE` are read (as mutter's
/// `reload_net_wm_state` takes the whole list; no client sets more).
const STATE_LONGS: u32 = 64;

/// A property as the client left it: its type, format and bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RawProperty {
    pub type_: u32,
    pub format: u8,
    pub value: Vec<u8>,
}

/// The client's properties mutter reads at manage that decide the window
/// manager's state at the map, read once in one batch (one round trip).
#[derive(Clone, Debug, Default)]
pub(super) struct MapProps {
    /// `_NET_WM_STATE` as the client wrote it before the map (None: it has
    /// none).
    pub net_wm_state: Option<RawProperty>,
    /// `_NET_WM_DESKTOP` (what `initial_workspace` reads).
    pub net_wm_desktop: Option<u32>,
    /// `_NET_WM_WINDOW_TYPE` (what `declared_kind` reads).
    pub window_types: Vec<u32>,
    /// `WM_TRANSIENT_FOR` (a window other than None).
    pub transient_for: Option<Window>,
    /// `_MOTIF_WM_HINTS` (Motif's modal input mode, `is_modal`).
    pub motif: Vec<u32>,
    /// `WM_HINTS` (its urgency is told with the attention at map).
    pub wm_hints: Vec<u32>,
    /// `WM_NORMAL_HINTS` as 32-bit values (empty: none), which decide whether
    /// mutter's construction writes `_NET_WM_ALLOWED_ACTIONS`
    /// (`wmstate::construction_recalc`).
    pub normal_hints: Vec<u32>,
}

impl MapProps {
    /// Whether the client wrote a `_NET_WM_STATE` that mutter loads (type ATOM,
    /// format 32), even an empty one: its reload recalculates the window's
    /// features whatever it holds.
    pub fn state_present(&self) -> bool {
        self.net_wm_state
            .as_ref()
            .is_some_and(|p| p.type_ == u32::from(AtomEnum::ATOM) && p.format == 32)
    }

    /// The pre-map `_NET_WM_STATE` atoms, as `net_wm_state` read them: a
    /// property of type ATOM and format 32, else none.
    pub fn state_atoms(&self) -> Vec<u32> {
        self.net_wm_state
            .as_ref()
            .filter(|p| p.type_ == u32::from(AtomEnum::ATOM) && p.format == 32)
            .map(|p| {
                p.value
                    .chunks_exact(4)
                    .take(STATE_LONGS as usize)
                    .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The cookies of [`MapProps`]' batch.
pub(super) struct MapPropsCookies<'c> {
    net_wm_state: Cookie<'c, RustConnection, GetPropertyReply>,
    net_wm_desktop: Cookie<'c, RustConnection, GetPropertyReply>,
    window_types: Cookie<'c, RustConnection, GetPropertyReply>,
    transient_for: Cookie<'c, RustConnection, GetPropertyReply>,
    motif: Cookie<'c, RustConnection, GetPropertyReply>,
    wm_hints: Cookie<'c, RustConnection, GetPropertyReply>,
    normal_hints: Cookie<'c, RustConnection, GetPropertyReply>,
}

fn values32(r: Option<GetPropertyReply>) -> Vec<u32> {
    r.and_then(|r| r.value32().map(|v| v.collect()))
        .unwrap_or_default()
}

impl MapPropsCookies<'_> {
    /// The replies (an error reads as an absent property, as each single
    /// reader takes it).
    pub fn reply(self) -> MapProps {
        let state = self.net_wm_state.reply().ok();
        MapProps {
            net_wm_state: state
                .filter(|r| r.type_ != x11rb::NONE)
                .map(|r| RawProperty {
                    type_: r.type_,
                    format: r.format,
                    value: r.value,
                }),
            net_wm_desktop: self
                .net_wm_desktop
                .reply()
                .ok()
                .and_then(|r| r.value32().and_then(|mut v| v.next())),
            window_types: values32(self.window_types.reply().ok()),
            transient_for: self
                .transient_for
                .reply()
                .ok()
                .and_then(|r| r.value32().and_then(|mut v| v.next()))
                .filter(|&p| p != 0),
            motif: values32(self.motif.reply().ok()),
            wm_hints: values32(self.wm_hints.reply().ok()),
            normal_hints: values32(self.normal_hints.reply().ok()),
        }
    }
}

/// What the window manager's state at the map of a toplevel is, from its
/// [`MapProps`] ([`State::at_manage`]): show()'s inputs, and the value its
/// end-of-show `publish_state` writes.
#[derive(Clone, Debug)]
pub(super) struct AtManage {
    /// The client's pre-map state (`wmstate::initial`), with E8/W4's sticky
    /// rule applied.
    pub pre_map: wmstate::WinState,
    /// The workspace the client asked to open on (before the extension's
    /// feature check), `-1` for all.
    pub initial_workspace: Option<i32>,
    pub asks: wmstate::AtMap,
    /// The window manager's state at map (`wmstate::managed`, with E10's
    /// one-axis maximise kept) and ICCCM `WM_STATE`.
    pub managed_wm: wmstate::WinState,
    pub managed_state: wmstate::Icccm,
    pub kind: wmstate::Type,
    pub skip_taskbar: bool,
    pub skip_pager: bool,
    /// The extension takes an initial state (`initial-state`).
    pub synced_initial_state: bool,
    /// E10: the one maximised axis the extension carries out before the
    /// first commit.
    pub maximize_axes: Option<u32>,
    /// The attention told with the initial state: the client's
    /// DEMANDS_ATTENTION or WM_HINTS urgency.
    pub attention: bool,
    /// What `carried` says once show() told the desktop what it tells before
    /// its end-of-show publish.
    pub carried: wmstate::Carried,
    /// The `_NET_WM_STATE` atoms the end-of-show publish writes.
    pub value: Vec<u32>,
}

/// The managed state written at a map, until show() has run
/// ([`State::manage_at_map_done`]).
#[derive(Debug)]
pub(super) struct ManagedAtMap {
    /// The client's pre-map properties, read once at the map.
    pub props: MapProps,
    /// The `_NET_WM_STATE` record the early write went through; show() moves
    /// it into `Shown::property`.
    pub property: wmstate::Property,
    /// The `WM_STATE` written.
    pub icccm: wmstate::Icccm,
}

/// Whether a window asks to be modal: `_NET_WM_STATE_MODAL` (`state_modal`),
/// or `_MOTIF_WM_HINTS` (`motif`) with a modal input mode
/// ([`State::is_modal`]).
pub(super) fn modal_hints(motif: &[u32], state_modal: bool) -> bool {
    state_modal || (motif.len() >= 4 && motif[0] & 4 != 0 && motif[3] != 0)
}

impl State {
    /// Sends the requests of `w`'s [`MapProps`] batch (read them with
    /// [`MapPropsCookies::reply`]).
    pub(super) fn map_props_cookies(&self, w: Window) -> Option<MapPropsCookies<'_>> {
        let a = &self.atoms;
        let x = &self.x;
        Some(MapPropsCookies {
            net_wm_state: x
                .get_property(false, w, a.net_wm_state, AtomEnum::ANY, 0, STATE_LONGS)
                .ok()?,
            net_wm_desktop: x
                .get_property(false, w, a.net_wm_desktop, AtomEnum::CARDINAL, 0, 1)
                .ok()?,
            window_types: x
                .get_property(false, w, a.net_wm_window_type, AtomEnum::ATOM, 0, 32)
                .ok()?,
            transient_for: x
                .get_property(false, w, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)
                .ok()?,
            motif: x
                .get_property(false, w, a.motif_wm_hints, AtomEnum::ANY, 0, 5)
                .ok()?,
            wm_hints: x
                .get_property(false, w, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, 0, 9)
                .ok()?,
            normal_hints: x
                .get_property(
                    false,
                    w,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    0,
                    18,
                )
                .ok()?,
        })
    }

    /// `w`'s [`MapProps`], in one round trip.
    pub(super) fn map_props(&self, w: Window) -> MapProps {
        self.map_props_cookies(w)
            .map(MapPropsCookies::reply)
            .unwrap_or_default()
    }

    /// The window manager's state at the map of toplevel `w`, from its
    /// pre-map properties `p`: what show() starts the window with, and the
    /// value its end-of-show `publish_state` writes. The one place both the
    /// early write at MapNotify and show() take it from, so they cannot
    /// drift.
    pub(super) fn at_manage(&self, w: Window, p: &MapProps) -> AtManage {
        let has = |f: &str| self.sync.as_ref().is_some_and(|s| s.has(f));
        // the client's pre-map _NET_WM_STATE, read once as mutter reads it at
        // manage time; from here on the property is the bridge's
        // (`publish_state`)
        let mut pre_map = wmstate::initial(&p.state_atoms(), &self.atoms.state());
        // E8/W4: initial _NET_WM_DESKTOP = 0xFFFFFFFF asks for all
        // workspaces, as the client message's sentinel does; the pre-map
        // property is read once here, as mutter reads it at manage.
        let initial_workspace = self.initial_workspace_of(p.net_wm_desktop, pre_map.sticky);
        if initial_workspace == Some(-1) {
            pre_map.sticky = true;
        }
        // what of it the compositor carries out is asked for before the
        // first commit, as mutter applies it at manage (winstate audit W9a);
        // a pre-map HIDDEN is minimised after the first frame, as a WM_HINTS
        // IconicState is
        let asks = wmstate::at_map(&pre_map);
        // with the window extension's `hidden` feature a pre-map HIDDEN is
        // Iconic (and in the property) from the map on, as mutter manages it
        let (mut managed_wm, managed_state) = wmstate::managed(pre_map, has("hidden"));
        // the type mutter would see for this X window (its declared
        // `_NET_WM_WINDOW_TYPE` recalculated from modality and a transient
        // parent) and the skips it forces
        let transient_for = p.transient_for.is_some();
        let kind = wmstate::recalc_type(
            self.declared_kind_of(&p.window_types),
            modal_hints(&p.motif, pre_map.modal),
            transient_for,
        );
        let (skip_taskbar, skip_pager) = wmstate::skip_hints(
            kind,
            transient_for,
            pre_map.skip_taskbar,
            pre_map.skip_pager,
        );
        // V26: with the extension's keys a maximised window is placed at its
        // own requested rectangle before it maximises (so the first
        // unmaximise restores there), and an iconic map is minimised before
        // its first frame instead of after it
        let synced_initial_state = self.state_synced() && has("initial-state");
        // E10: with `maximize-axes` the extension carries out a pre-map
        // maximise on one axis (xdg-shell has none) before the first commit,
        // and the property keeps that axis, as mutter sets it at manage
        // (window-props.c:851-853). Both axes stay xdg_toplevel.set_maximized
        // before the initial commit: the protocol orders it before the first
        // configure, where a D-Bus call can come after it
        let has_maximize_axes = synced_initial_state && has("maximize-axes");
        let pre_map_axes = winsync::maximize_axes(pre_map.max_horz, pre_map.max_vert);
        let maximize_axes = has_maximize_axes
            .then_some(pre_map_axes)
            .filter(|a| *a == winsync::MAXIMIZE_HORIZONTAL || *a == winsync::MAXIMIZE_VERTICAL);
        if maximize_axes.is_some() {
            managed_wm.max_horz = pre_map.max_horz;
            managed_wm.max_vert = pre_map.max_vert;
        }
        // What show() tells the desktop before its end-of-show publish, and so
        // what `carried` says then: the initial state's keep-above and
        // attention (`mark_told`, with `initial-state`), or sync_flags' tells
        // (without it; and xdg_activation's attention without the extension).
        // A window with the desktop's keyboard has no attention (sync_flags).
        let focused = self.keyboard_on == Some(w);
        let attention = pre_map.attention || winsync::urgent(&p.wm_hints);
        let carried = self.carried_at_show(!focused && attention);
        let mut wm = managed_wm;
        if focused {
            wm.attention = false;
        }
        let published = wmstate::published_with_skips(&wm, carried, skip_taskbar, skip_pager);
        let value = wmstate::net_wm_state(&published, &self.atoms.state());
        AtManage {
            pre_map,
            initial_workspace,
            asks,
            managed_wm,
            managed_state,
            kind,
            skip_taskbar,
            skip_pager,
            synced_initial_state,
            maximize_axes,
            attention,
            carried,
            value,
        }
    }

    /// What [`State::carried`] says of a window show() just made, once it
    /// told the desktop what it tells before the end-of-show publish
    /// (`told_attention`: the attention sync_flags tells): with the window
    /// state synced, keep-above and keep-below follow the window's own
    /// state (sync_flags tells them, or the initial state marked them told),
    /// and the attention is told; without it, xdg_activation tells the
    /// attention. A flag outside the window's own state is never published
    /// (`WinState::published`), so the told values of a transient parent's
    /// keep-above do not matter here.
    fn carried_at_show(&self, told_attention: bool) -> wmstate::Carried {
        let synced = self.state_synced();
        let extension = self
            .sync
            .as_ref()
            .map_or_else(wmstate::Carried::default, |s| wmstate::Carried {
                above: s.has("above") && synced,
                below: s.has("below") && synced,
                attention: s.has("demands-attention") && synced && told_attention,
                skip_taskbar: s.has("skip-taskbar"),
                hidden: s.has("hidden"),
                sticky: s.has("sticky"),
            });
        wmstate::Carried {
            attention: extension.attention
                || (!synced && self.activation_bound() && told_attention),
            ..extension
        }
    }

    /// v_firstframe step 1: at `w`'s MapNotify, before anything else of its
    /// show, writes `WM_STATE`, the managed `_NET_WM_STATE` and the
    /// `_GTK_EDGE_CONSTRAINTS` that show() would write at its end (mutter's manage order), when `w` is a window
    /// show() is going to show: the checks are consider()'s before show()
    /// (not shown, not the root, not the bridge's, not a tray icon, viewable,
    /// InputOutput, not override-redirect, not -showscreen), with the bridge
    /// as the display's window manager. One round trip reads what it needs.
    pub(super) fn manage_at_map(&mut self, w: Window, override_redirect: bool) {
        if !self.wm_announced
            || override_redirect
            || self.screen_mode()
            || w == self.root
            || self.bridge_window(w)
            || self.windows.contains_key(&w)
        {
            return;
        }
        let x = &self.x;
        let Ok(attrs) = x.get_window_attributes(w) else {
            return;
        };
        // the tray-container property of a root child: a tray icon (or its
        // container) is never shown (`tray_icon`)
        let Ok(tray) = x.get_property(false, w, self.atoms.tray_container, AtomEnum::WINDOW, 0, 1)
        else {
            return;
        };
        let Some(props) = self.map_props_cookies(w) else {
            return;
        };
        let Ok(attrs) = attrs.reply() else {
            return;
        };
        let tray = tray.reply().is_ok_and(|r| r.value_len > 0);
        let props = props.reply();
        if attrs.map_state != MapState::VIEWABLE
            || attrs.class != WindowClass::INPUT_OUTPUT
            || attrs.override_redirect
            || tray
        {
            return;
        }
        let at = self.at_manage(w, &props);
        let mut property = wmstate::Property::default();
        let value = property.write(at.value.clone()).unwrap_or_default();
        if let Ok(c) = set_wm_state(&self.x, w, &self.atoms, at.managed_state) {
            // (the window may be gone again already)
            c.ignore_error();
        }
        if let Ok(c) = self.x.change_property32(
            PropMode::REPLACE,
            w,
            self.atoms.net_wm_state,
            AtomEnum::ATOM,
            &value,
        ) {
            c.ignore_error();
        }
        // and its edges, right after each _NET_WM_STATE mutter writes
        // (window-x11.c:2391): all free at manage, whatever its state
        self.write_edges(w, csd::EDGES_FREE);
        let _ = self.x.flush();
        crate::vlog!(
            "-showwindows: {w:#x} is managed at its map: WM_STATE {:?}, _NET_WM_STATE [{}]",
            at.managed_state,
            wmstate::names(&wmstate::published_with_skips(
                &at.managed_wm,
                at.carried,
                at.skip_taskbar,
                at.skip_pager
            ))
            .join(" ")
        );
        #[cfg(test)]
        self.map_steps.push((w, "managed"));
        self.managed_at_map.insert(
            w,
            ManagedAtMap {
                props,
                property,
                icccm: at.managed_state,
            },
        );
    }

    /// v_firstframe A2 and A4: sends the initial commits show() queued, once
    /// the X events read with the maps are worked (the loop calls it after
    /// its first X-event loop, and again before its end flush for a map read
    /// by a later X-event loop), and then paints the header and shadow of
    /// the framed windows among them (`chrome_due`).
    ///
    /// Not at the end of the turn: mutter answers an initial commit with the
    /// first configure, which the first buffer waits for. Not in show()
    /// itself: a client that maps and asks for a state in the same flush (a
    /// maximise, or a restore of a pre-map maximise: Java, Wine) has that
    /// request worked from the same read, and it goes to mutter in the same
    /// write as the initial commit. (Before v_firsthold, the flush from show()
    /// showed the other state first in run_max_axes.sh's "ADD both in the
    /// map's flush (no position hints)" and "pre-map both, REMOVE both in the
    /// map's flush (Wine)"; with it, both pass with either placement.)
    ///
    /// The chrome is painted after that flush, so its paint (1-2 ms, more at
    /// S=2) runs while mutter works the initial commit and sends the first
    /// configure, which the bridge reads only after this. X is flushed first
    /// (the end-of-show writes reach the client before the paint), the paint
    /// stages the header and shadow in their synchronized subsurfaces, and a
    /// flush of their own sends them: the first buffer commit, which needs
    /// that configure, applies them with the content (it carries the ack,
    /// so the parent is not committed here). A WouldBlock is retried by the
    /// loop's own flush.
    pub(super) fn flush_initial_commits(&mut self) {
        let queued = std::mem::take(&mut self.initial_commits_queued);
        if !queued.is_empty() {
            let _ = self.wl.flush();
            for w in queued {
                crate::vlog!("-showwindows: {w:#x}'s initial commit flushed");
            }
        }
        let due = std::mem::take(&mut self.chrome_due);
        if due.is_empty() {
            return;
        }
        let _ = self.x.flush();
        for w in due {
            // (`paint_chrome` paints nothing for a window gone or hidden
            // since, nor for one fullscreen by now)
            self.paint_chrome(w);
        }
        let _ = self.wl.flush();
    }

    /// After `w`'s MapNotify was worked (consider() returned): the early
    /// state's record goes. When the bridge did not show `w` after all (its
    /// show failed, or it was unmapped between the two reads), the client
    /// gets what it had: its pre-map `_NET_WM_STATE` (none when it had none)
    /// and no `WM_STATE`. Kept, a `WM_STATE` Normal would stay on a window
    /// the UnmapNotify arm never withdraws (it withdraws shown windows
    /// only), and an ICCCM client waiting for the withdraw (4.1.4) would
    /// never see it.
    pub(super) fn manage_at_map_done(&mut self, w: Window) {
        let Some(m) = self.managed_at_map.remove(&w) else {
            return;
        };
        if self.windows.contains_key(&w) {
            return;
        }
        let restored = match &m.props.net_wm_state {
            Some(p) => self.x.change_property(
                PropMode::REPLACE,
                w,
                self.atoms.net_wm_state,
                p.type_,
                p.format,
                p.value.len() as u32 / (u32::from(p.format.max(8)) / 8),
                &p.value,
            ),
            None => self.x.delete_property(w, self.atoms.net_wm_state),
        };
        if let Ok(c) = restored {
            c.ignore_error();
        }
        for a in [self.atoms.wm_state, self.atoms.gtk_edge_constraints] {
            if let Ok(c) = self.x.delete_property(w, a) {
                c.ignore_error();
            }
        }
        let _ = self.x.flush();
        crate::vlog!(
            "-showwindows: {w:#x} was not shown: its own _NET_WM_STATE is back, and no WM_STATE"
        );
    }
}
