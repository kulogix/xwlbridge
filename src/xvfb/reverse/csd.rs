//! A client-side-decorated (CSD) window's geometry and edge constraints
//! (v_tiledcsd), as mutter has them on GNOME's own Xwayland.
//!
//! **Its frame leaves its shadow out.** A CSD client (GTK) draws its shadow
//! inside its X window and says how wide it is in `_GTK_FRAME_EXTENTS`.
//! mutter's frame rectangle, what it places, snaps and tiles, is the X window
//! less those extents (`custom_frame_extents`, core/window.c:4720-4800), so a
//! tiled window's X window is larger than its tile and its shadow lies
//! outside it. The bridge says the same with the xdg window geometry
//! ([`decor::FrameGeom::client_side`]): a configure's size is the X window's
//! less the extents. When the client changes its extents, mutter keeps the
//! frame and resizes the X window around it
//! (`meta_window_set_custom_frame_extents`, x11/window-props.c:326-368), and
//! so does [`State::csd_extents_changed`].
//!
//! A client that resizes itself in the same breath has its own requests worked
//! in their order there, as mutter works each ConfigureRequest with the
//! extents it has then: a resize after the property is the size it asked for,
//! one before it changes by the shadow's difference. No client's resize
//! waits for the bridge here, so it reads what the server has
//! ([`State::csd_reframe`]). A shadow that waits for the client's frame
//! ([`State::shadow_changed`]) is worked before a resize or a move that came
//! after it ([`State::shadow_first`]).
//!
//! **At a new S** (a live change of the desktop's scale) the X window keeps its
//! size and its shadow its X pixels, so the frame is made again from them
//! ([`State::csd_rescaled`]): the surface a window opened at that S has. A
//! client that follows the scale (GTK 3) then answers with two requests, its
//! shadow at the new S and its window's size at it. Its window is the size it
//! set, not that size with the difference of the shadows, so the shadow's
//! logical width from before the change ([`Rescaled`]) tells the answer from a
//! shadow of another width, and either of the two requests is enough to know
//! it: the frame is the client's again from the first of them on.
//!
//! **Its edges.** `_GTK_EDGE_CONSTRAINTS` tells GTK which edges of the window
//! are tiled and which can be resized. mutter writes it with every
//! `_NET_WM_STATE` it writes, right after it, and at the end of every
//! `meta_window_move_resize` (x11/window-x11.c:1194-1213, 1520, 2391), on the
//! client's window, or on its own frame's when it draws one. So:
//!
//! - every managed window gets [`EDGES_FREE`] at its map, right after its
//!   first `_NET_WM_STATE` (`manage_at_map`), a framed one too, whose frame
//!   does not exist yet, and a framed one never another value;
//! - the value changes only when mutter maximises, tiles or restores a
//!   window. A window that maps maximised keeps [`EDGES_FREE`], as mutter
//!   sets its state at manage without recalculating its edges
//!   (x11/window-props.c:851-853);
//! - a maximise or a tile writes it before it resizes the window
//!   (`meta_window_maximize_internal`, core/window.c:2870-2874, then
//!   `meta_window_move_resize`), and a restore after it
//!   (core/window.c:3560-3577).
//!
//! The bridge learns the two halves of a change by two ways that race: the
//! maximised axes from the window extension's report (`axes_owned`), and the
//! edges from the xdg_toplevel configure. GTK has a shadow for its tiled
//! state and none for its maximised one, so edges that arrive without their
//! `_NET_WM_STATE` make it lay out, and the bridge resize it, once more than
//! on GNOME's own Xwayland. So the axes write their edges with them wherever
//! they decide them ([`Edges::of_axes`]: all but the vertical one alone,
//! which is a side tile too), after the state a maximise sets and before the
//! one a restore leaves, as mutter does; the configure writes the others,
//! and all of them where the axes are the configure's.
//!
//! mutter also writes the value it wrote last again; the bridge writes a
//! property only when its value changes, as it does for `_NET_WM_STATE`
//! (`wmstate::Property`): such a write makes GTK read it back and do nothing.

use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, EventMask, PropMode, Window,
};
use x11rb::wrapper::ConnectionExt as _;

use super::{Role, State, TopStates, carries_axes, frame_x, framesync, synthetic_configure};
use crate::xvfb::{decor, winsync};

/// No edge tiled, every edge resizable (170): a window that is not
/// maximised, not tiled.
pub(super) const EDGES_FREE: u32 = gtk_edges(0, 0);

/// `_GTK_EDGE_CONSTRAINTS` (x11/window-x11.c:60-70, 1133-1191): per edge a
/// tiled bit and, above it, a resizable bit, from the least significant: top,
/// right, bottom, left. `tiled` and `constrained` are [`decor::TILE_LEFT`]..
/// bits: an edge against the monitor's (mutter's `META_EDGE_CONSTRAINT_MONITOR`)
/// is in both, one against another tiled window (`_WINDOW`) only tiled.
pub(super) const fn gtk_edges(tiled: u8, constrained: u8) -> u32 {
    const EDGES: [u8; 4] = [
        decor::TILE_TOP,
        decor::TILE_RIGHT,
        decor::TILE_BOTTOM,
        decor::TILE_LEFT,
    ];
    let mut v = 0;
    let mut i = 0;
    while i < EDGES.len() {
        if tiled & EDGES[i] != 0 {
            v |= 1 << (2 * i);
        }
        if constrained & EDGES[i] == 0 {
            v |= 2 << (2 * i);
        }
        i += 1;
    }
    v
}

/// A toplevel's edges as the compositor has them (its last configure's).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Edges {
    /// `tiled_*` ([`decor::TILE_LEFT`].. bits).
    pub tiled: u8,
    /// `constrained_*`: the edge cannot be resized.
    pub constrained: u8,
}

impl Edges {
    /// The edges of a configure in the states `st`. mutter sends exactly its
    /// `edge_constraints` (wayland/meta-wayland-xdg-shell.c:736-759): tiled
    /// unless NONE, constrained when MONITOR. A compositor with an
    /// xdg_wm_base older than 7 (`constrained_known` false) does not say
    /// which tiled edges can be resized: none, as mutter's side tile without
    /// a partner. One that says maximised and no edges (KWin, sway) means all
    /// of them.
    pub fn of(st: TopStates, constrained_known: bool) -> Edges {
        if st.maximized {
            return Edges {
                tiled: decor::TILE_ALL,
                constrained: decor::TILE_ALL,
            };
        }
        Edges {
            tiled: st.tiles,
            constrained: if constrained_known {
                st.constrained
            } else {
                st.tiles
            },
        }
    }

    /// The `_GTK_EDGE_CONSTRAINTS` value.
    pub fn gtk(self) -> u32 {
        gtk_edges(self.tiled, self.constrained)
    }

    /// The edges mutter gives a window maximised on these axes, (horizontal,
    /// vertical), where the axes say them (`update_edge_constraints`,
    /// core/window.c:3183-3237): not for the vertical one alone, which
    /// GNOME's half tiles have too.
    pub fn of_axes(axes: (bool, bool)) -> Option<Edges> {
        let e = match axes {
            (false, false) => 0,
            (true, false) => decor::TILE_LEFT | decor::TILE_RIGHT,
            (true, true) => decor::TILE_ALL,
            (false, true) => return None,
        };
        Some(Edges {
            tiled: e,
            constrained: e,
        })
    }

    /// Whether these are a side tile's (GNOME's left or right half): both
    /// horizontal edges and one side against the monitor.
    fn side_tile(self) -> bool {
        const V: u8 = decor::TILE_TOP | decor::TILE_BOTTOM;
        self.constrained == V | decor::TILE_LEFT || self.constrained == V | decor::TILE_RIGHT
    }

    /// Whether mutter comes from `old` to these by a restore
    /// (`meta_window_unmaximize`: edges are only given back, and the window
    /// is not a side tile after it, which a tile of a maximised window is):
    /// it resizes the window first and writes the property after.
    pub fn restored_from(self, old: Edges) -> bool {
        self.constrained != old.constrained
            && self.constrained & !old.constrained == 0
            && !self.side_tile()
    }
}

/// What the bridge wrote of a toplevel's edges.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct EdgeHint {
    /// The property as last written (`None`: not written).
    pub written: Option<u32>,
    /// The compositor's edges as last configured.
    seen: Edges,
    /// The maximise asked at the map (`Meta.MaximizeFlags`), until a
    /// configure after the one that carries it says other edges: mutter sets
    /// that state without the edges.
    at_map: Option<u32>,
    /// A configure carried `at_map`.
    carried: bool,
    /// The maximised axes `_NET_WM_STATE` says (`None`: not published yet).
    axes: Option<(bool, bool)>,
}

impl EdgeHint {
    /// The record of a window shown with the maximise axes `axes` asked at
    /// its map (0: none).
    pub fn at_map(axes: u32) -> EdgeHint {
        EdgeHint {
            at_map: (axes != 0).then_some(axes),
            ..EdgeHint::default()
        }
    }

    /// The edges that cannot be resized, as last configured.
    pub fn constrained(&self) -> u8 {
        self.seen.constrained
    }

    /// The compositor's edges as last configured.
    pub fn configured_edges(&self) -> Edges {
        self.seen
    }

    /// `_NET_WM_STATE` says the maximised axes `axes` from now on (`owned`:
    /// they are the desktop's reports' and the client's requests', not the
    /// configures'): what they make of the property, if it changes, and
    /// whether that goes before the state (a restore) or after it.
    pub fn stated(&mut self, axes: (bool, bool), owned: bool) -> Option<(u32, When)> {
        let old = self.axes.replace(axes)?;
        if old == axes {
            return None;
        }
        // mutter maximised or restored it: its edges are its state's now
        self.at_map = None;
        let v = Edges::of_axes(axes).filter(|_| owned)?.gtk();
        let gained = (axes.0 && !old.0) || (axes.1 && !old.1);
        (self.written != Some(v)).then_some((v, if gained { When::After } else { When::Before }))
    }

    /// Takes the edges `new` of a configure in the states `st`; what they
    /// make of the property, if it changes.
    fn configured(&mut self, new: Edges, st: TopStates, owned: bool) -> Option<u32> {
        if let Some(axes) = self.at_map {
            if carries_axes(axes, st) {
                self.carried = true;
                self.seen = new;
                return None;
            }
            // (its edges before the configure that carries it are none)
            if !self.carried && new == Edges::default() {
                return None;
            }
            self.at_map = None;
        }
        self.seen = new;
        // edges the axes decide go with the axes (`stated`), unless
        // `_NET_WM_STATE` says these axes already
        if owned
            && [(false, false), (true, false), (true, true)]
                .into_iter()
                .any(|a| Edges::of_axes(a) == Some(new) && self.axes != Some(a))
        {
            return None;
        }
        let v = new.gtk();
        (self.written != Some(v)).then_some(v)
    }
}

/// When the property is written, against the `_NET_WM_STATE` it goes with
/// ([`EdgeHint::stated`]) or the resize its configure asks for
/// ([`State::edges_configured`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum When {
    Before,
    After,
}

/// A client-side-decorated window whose client has not answered a change of S
/// (`State::csd_rescaled`): what its answer looks like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Rescaled {
    /// Its shadow in logical pixels at the S its client wrote it at: a client
    /// that follows the scale draws that shadow at every S.
    own: [i32; 4],
    /// That S.
    scale: u32,
    /// The X window's size when S changed.
    size: (u16, u16),
    /// The X size a configure of the desktop gave it since: its frame's, which
    /// the client's shadow goes around.
    pub sized: Option<(u16, u16)>,
}

impl Rescaled {
    /// The X size a client that follows to S `scale` gives its window: the
    /// same logical size (`None`: its size is no multiple of its S).
    fn followed(&self, scale: u32) -> Option<(u16, u16)> {
        let to = |v: u16| {
            let x = u32::from(v).checked_mul(scale)?;
            (x % self.scale == 0)
                .then_some(x / self.scale)?
                .try_into()
                .ok()
        };
        Some((to(self.size.0)?, to(self.size.1)?))
    }
}

/// Why a window's shadow is another one ([`State::csd_reframe`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reframe {
    /// The client draws another shadow: the X window goes around the frame.
    Shadow,
    /// The client answers a change of S with its shadow, or did not answer it
    /// after all: its X window has the size the client gives it (the one to
    /// wait for, if it is still to come).
    Answer(Option<(u16, u16)>),
    /// The client answers a change of S with its window's size.
    Size,
}

/// A shown window's rectangle as the X server has it.
#[derive(Clone, Copy, Debug)]
pub(super) struct ServerGeometry {
    pos: (i32, i32),
    /// Border included.
    pub size: (u16, u16),
    /// The size is neither the one the bridge knows nor one it asked for: the
    /// client resized its window, and the ConfigureNotify is still to be
    /// worked.
    pub clients: bool,
}

/// `_GTK_FRAME_EXTENTS` (X pixels) in logical pixels, each rounded up, as
/// mutter's `protocol_to_stage_size` rounds them
/// (`MTK_ROUNDING_STRATEGY_GROW`, wayland/meta-window-xwayland.c).
pub(super) fn logical_extents(ext: [i32; 4], scale: u32) -> [i32; 4] {
    let s = i32::try_from(scale).unwrap_or(1).max(1);
    ext.map(|v| {
        let v = v.clamp(0, i32::from(super::MAX_SIDE));
        v / s + i32::from(v % s != 0)
    })
}

/// [`State::client_side_frame`] at S `scale`.
fn client_side_frame(ext: Option<[i32; 4]>, scale: u32) -> decor::FrameGeom {
    ext.map_or(decor::FrameGeom::NONE, |e| {
        decor::FrameGeom::client_side(logical_extents(e, scale))
    })
}

/// `size` (X pixels, a CSD window's frame) with the shadow of `frame` around
/// it: the X window's size. `without_shadow` is the inverse.
pub(super) fn with_shadow(size: (u16, u16), frame: decor::FrameGeom, scale: u32) -> (u16, u16) {
    let [l, r, t, b] = frame_x(frame, scale).csd;
    let add = |v: u16, d: i32| (i32::from(v) + d).clamp(1, i32::from(u16::MAX)) as u16;
    (add(size.0, l + r), add(size.1, t + b))
}

/// The X window's `size` without the shadow of `frame` (at least 1x1).
pub(super) fn without_shadow(size: (u16, u16), frame: decor::FrameGeom, scale: u32) -> (u16, u16) {
    let [l, r, t, b] = frame_x(frame, scale).csd;
    let sub = |v: u16, d: i32| (i32::from(v) - d).clamp(1, i32::from(u16::MAX)) as u16;
    (sub(size.0, l + r), sub(size.1, t + b))
}

impl State {
    /// The frame of a window the bridge draws none around: its client's
    /// shadow, from its `_GTK_FRAME_EXTENTS` `ext` (X pixels).
    pub(super) fn client_side_frame(&self, ext: Option<[i32; 4]>) -> decor::FrameGeom {
        client_side_frame(ext, self.scale())
    }

    /// Writes `w`'s `_GTK_EDGE_CONSTRAINTS` `v`.
    pub(super) fn write_edges(&self, w: Window, v: u32) {
        if let Ok(c) = self.x.change_property32(
            PropMode::REPLACE,
            w,
            self.atoms.gtk_edge_constraints,
            AtomEnum::CARDINAL,
            &[v],
        ) {
            // (the window may be gone again already)
            c.ignore_error();
        }
    }

    /// The edges of a configure in the states `st` ([`Edges::of`]).
    pub(super) fn edges_of(&self, st: TopStates) -> Edges {
        use wayland_client::Proxy as _;
        Edges::of(
            st,
            self.wm_base.as_ref().is_some_and(|wm| wm.version() >= 7),
        )
    }

    /// The edges of a configure of shown toplevel `w` in the states `st`:
    /// `_GTK_EDGE_CONSTRAINTS` follows them, before or after the resize the
    /// configure asks for as mutter orders the two (`Edges::restored_from`).
    /// Called at both moments; it writes at the one that is right.
    pub(super) fn edges_configured(&mut self, w: Window, st: TopStates, when: When) {
        let owned = self.axes_owned(w);
        let new = self.edges_of(st);
        if !self.wm_announced {
            return;
        }
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if !matches!(s.role, Role::Toplevel(_)) || s.or_toplevel {
            return;
        }
        if new.restored_from(s.edges.seen) != (when == When::After) {
            return;
        }
        if let Some(v) = s.edges.configured(new, st, owned) {
            self.publish_edges(w, v);
        }
    }

    /// `_GTK_EDGE_CONSTRAINTS` of shown toplevel `w` is `v` now. mutter
    /// writes a framed window's on its frame's window (which this display has
    /// none of): the client's keeps the value of its map.
    pub(super) fn publish_edges(&mut self, w: Window, v: u32) {
        let Some(s) = self.windows.get_mut(&w).filter(|s| s.chrome.is_none()) else {
            return;
        };
        s.edges.written = Some(v);
        crate::vlog!("-showwindows: {w:#x}'s _GTK_EDGE_CONSTRAINTS: {v}");
        self.write_edges(w, v);
    }

    /// S changed from `from`: the frame of a window without a chrome is its
    /// X window less its client's shadow, both in the X pixels they keep, so
    /// it is made again at the new S. (`Geometry::set_scale` dropped the
    /// desktop's rectangle, which the resync gives again.)
    pub(super) fn csd_rescaled(&mut self, w: Window, from: u32) {
        let scale = self.scale();
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if s.chrome.is_some() || s.or_toplevel || !matches!(s.role, Role::Toplevel(_)) {
            return;
        }
        let new = client_side_frame(s.csd, scale);
        // (a client that has not answered the change before this one draws
        // for the S before that)
        let (own, at) = s.rescaled.map_or((s.frame.csd, from), |r| (r.own, r.scale));
        s.frame = new;
        s.rescaled = (own != new.csd).then(|| Rescaled {
            own,
            scale: at,
            size: s.x_size(),
            sized: None,
        });
    }

    /// `w`'s client changed its `_GTK_FRAME_EXTENTS`. GTK 4 does it when it lays
    /// its window out for a new state, right before it makes its images and
    /// draws the frame, and hears of no new size until that is done. It draws
    /// with Vulkan where the images have the size X says and the drawing the
    /// size GTK knows: a resize in between makes it draw past their end, and
    /// on Mesa's software Vulkan (no GPU) the app crashes. mutter answers from
    /// a main loop that is busy with the maximise itself, usually later than
    /// that. So the X window goes around the frame at the end of the client's
    /// frame, which its counter says (`framesync_alarm`), at the latest after
    /// [`framesync::TIMEOUT`]. The client could not have used the size sooner.
    /// A size or a place it gives its window itself ends the wait too
    /// ([`State::shadow_first`]).
    pub(super) fn shadow_changed(&mut self, w: Window) {
        let now = (self.commit_clock)();
        let ext = self.gtk_frame_extents(w);
        // (the same extents again, and those of a window the bridge frames,
        // resize nothing)
        if let Some(s) = self.windows.get_mut(&w)
            && s.chrome.is_none()
            && s.csd != ext
            && s.frames > 0
            && s.frame_sync.may_be_drawing()
        {
            s.shadow_due.get_or_insert(now + framesync::TIMEOUT);
            return;
        }
        self.csd_extents_changed(w, ext);
    }

    /// The shadow of `w` that waited for its client's frame is worked now.
    pub(super) fn shadow_due(&mut self, w: Window) {
        if (self.windows.get(&w)).is_some_and(|s| s.shadow_due.is_some()) {
            let ext = self.gtk_frame_extents(w);
            self.csd_extents_changed(w, ext);
        }
    }

    /// X has window `w` at `pos` with `size` now: a ConfigureNotify, of
    /// sequence number `seq`, that is not worked yet. If its client did that,
    /// it did it after it changed the shadow that waits here, and that shadow
    /// goes first: GTK 4 can ask for its size again when a window is
    /// restored, in one flush with the shadow. Read with the shadow before,
    /// its size would go to the desktop as another frame, and at the end of
    /// the wait X would be resized around that one. Like this it is the
    /// client's own to `csd_reframe`, which leaves it as it is, so nothing is
    /// resized under the client's frame. What the bridge asked X for itself
    /// (the resize of a maximise, a move to where the desktop has the window)
    /// ends no wait: the client is drawing then.
    pub(super) fn shadow_first(&mut self, w: Window, pos: (i16, i16), size: (u16, u16), seq: u64) {
        let Some(s) = self.windows.get(&w).filter(|s| s.shadow_due.is_some()) else {
            return;
        };
        let geo = (self.sync.as_ref())
            .filter(|_| self.synced_toplevel(w))
            .map(|sync| &sync.geo);
        // what is older than a request of the bridge's, that request replaced
        if geo.is_some_and(|geo| geo.x_overtaken(w, seq)) {
            return;
        }
        let resized = size != s.x_size()
            && self.desktop_size(w) != Some(size)
            && s.resized.is_none_or(|(_, sent)| seq >= sent);
        let at = (geo.and_then(|geo| geo.x_rect(w)))
            .map_or((i32::from(s.at.0), i32::from(s.at.1)), |r| (r.x, r.y));
        if resized || (i32::from(pos.0), i32::from(pos.1)) != at {
            self.shadow_due(w);
        }
    }

    /// The same of the windows whose clients drew no frame for it in time.
    pub(super) fn shadows_due(&mut self) {
        let now = (self.commit_clock)();
        let due: Vec<Window> = (self.windows.iter())
            .filter(|(_, s)| s.shadow_due.is_some_and(|at| now >= at))
            .map(|(w, _)| *w)
            .collect();
        for w in due {
            self.shadow_due(w);
        }
    }

    /// The `_GTK_FRAME_EXTENTS` of shown window `w` changed: the shadow its
    /// client draws inside its X window has another width. A toplevel's frame
    /// (the visible window, its xdg window geometry) stays where and as large
    /// as it is, and its X window is resized and moved around it, as mutter
    /// does it (`meta_window_set_custom_frame_extents` queues a move-resize
    /// to the same frame rectangle), unless this is the client's answer to a
    /// change of S.
    fn csd_extents_changed(&mut self, w: Window, ext: Option<[i32; 4]>) {
        let scale = self.scale();
        let new = client_side_frame(ext, scale);
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        s.shadow_due = None;
        // a framed window's (its header may be hidden: fullscreen) are not
        // read: the bridge's frame is its frame
        let framed = s.frame.is_framed() || s.chrome.is_some();
        let before = std::mem::replace(&mut s.csd, if framed { None } else { ext });
        // (the same extents again are no change at any S, and no answer)
        if framed || s.or_toplevel || !matches!(s.role, Role::Toplevel(_)) || s.frame == new {
            return;
        }
        let why = match s.rescaled.take() {
            Some(r) if r.own == new.csd => {
                // (the size the desktop gave it at this S is its frame's)
                if r.sized.is_some_and(|z| z == s.x_size()) {
                    Reframe::Shadow
                } else {
                    Reframe::Answer(r.followed(scale).filter(|_| s.x_size() == r.size))
                }
            }
            // the property is what it was, so the resize that looked like
            // the client's answer (`csd_resized`) was none
            _ if before == ext => Reframe::Answer(None),
            _ => Reframe::Shadow,
        };
        self.csd_reframe(w, new, why);
    }

    /// Shown window `w` has another X size: the one of a client that follows
    /// the new S (`Rescaled::followed`), and not a resize of the bridge's, is
    /// the client's answer to it, whose shadow is on its way. (Taken with
    /// the shadow of the old S until then, the size would go to the desktop
    /// as a frame of another size, and come back as a resize.)
    pub(super) fn csd_resized(&mut self, w: Window) {
        let scale = self.scale();
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let has = (s.width, s.height);
        let Some(r) = s.rescaled.take_if(|r| {
            s.resized.is_none() && r.sized != Some(has) && r.followed(scale) == Some(has)
        }) else {
            return;
        };
        self.csd_reframe(w, decor::FrameGeom::client_side(r.own), Reframe::Size);
    }

    /// Where the X server has shown window `w` now (a round trip).
    pub(super) fn server_geometry(&self, w: Window) -> Option<ServerGeometry> {
        let s = self.windows.get(&w)?;
        let g = self.x.get_geometry(w).ok()?.reply().ok()?;
        let outer = |v: u16| v.saturating_add(2 * g.border_width).max(1);
        let size = (outer(g.width), outer(g.height));
        Some(ServerGeometry {
            pos: (i32::from(g.x), i32::from(g.y)),
            size,
            clients: size != s.x_size() && self.desktop_size(w) != Some(size),
        })
    }

    /// The X size the desktop's reports gave shown window `w` last (`apply_x`),
    /// where its geometry is synced.
    pub(super) fn desktop_size(&self, w: Window) -> Option<(u16, u16)> {
        let r = self
            .sync
            .as_ref()
            .filter(|_| self.synced_toplevel(w))
            .and_then(|sync| sync.geo.x_rect(w))?;
        Some((u16::try_from(r.w).ok()?, u16::try_from(r.h).ok()?))
    }

    /// Shown toplevel `w`, whose client draws its own shadow, has the frame
    /// `new` (that shadow's) from now on: the visible window stays where it
    /// is, and the X window goes around it.
    fn csd_reframe(&mut self, w: Window, new: decor::FrameGeom, why: Reframe) {
        let scale = self.scale();
        let synced = self.synced_toplevel(w);
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let old = std::mem::replace(&mut s.frame, new);
        s.dirty = true;
        // the desktop's rectangles are kept in content coordinates: the frame
        // stays, so the content around it is the new shadow's
        let around = |r: winsync::Rect, old: decor::FrameGeom, new: decor::FrameGeom| {
            let (x, y, w, h) = old.window_rect(r.x, r.y, r.w, r.h);
            let (x, y, w, h) = new.window_content_rect(x, y, w, h);
            winsync::Rect::new(x, y, w, h)
        };
        let (old_x, new_x) = (frame_x(old, scale), frame_x(new, scale));
        let mut placed = false;
        if let Some(sync) = self.sync.as_mut() {
            sync.geo.reframe_asked(w, |r| around(r, old_x, new_x));
            if let Some(desk) = sync.geo.desk(w) {
                sync.geo.reframe_desk(w, around(desk, old, new));
                placed = true;
            }
        }
        // (the toplevel's size limits are its frame's: made with the commit
        // that has it, `limits`)
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        // an emulated mode: the X window is the mode's, not the desktop's
        if s.present.is_some() {
            return;
        }
        // where X has the window, or will once it worked what the bridge sent
        let known = self
            .sync
            .as_ref()
            .filter(|_| synced)
            .and_then(|sync| sync.geo.x_rect(w));
        let at = known.map_or((i32::from(s.at.0), i32::from(s.at.1)), |r| (r.x, r.y));
        let border = s.border;
        // An answer to a new S before the desktop's first report in the new
        // layout: that report places the window, in one move.
        let stays = why != Reframe::Shadow && !placed;
        // No client's request comes between what the server has here and what
        // the bridge makes of it: one before it is seen, one after it wins, as
        // on GNOME's own Xwayland, where they all wait for the window manager.
        let grabbed = self.x.grab_server().is_ok();
        let done = (|| {
            // (a client that resized or moved its window after the property
            // has the size and the place it asked for)
            let ServerGeometry {
                pos,
                size: has,
                clients,
            } = self.server_geometry(w)?;
            let size = if clients || why != Reframe::Shadow {
                has
            } else {
                with_shadow(without_shadow(has, old, scale), new, scale)
            };
            let (o, n) = (old_x.csd, new_x.csd);
            // (but for the place it had before a restore, which GTK 4 asks for
            // again with its size: that moves nothing)
            let moved = pos != at
                && !(self.sync.as_ref()).is_some_and(|sync| {
                    synced && sync.geo.left_place(w, pos, (self.commit_clock)())
                });
            let to = if stays || moved {
                pos
            } else {
                (at.0 + o[0] - n[0], at.1 + o[2] - n[2])
            };
            crate::vlog!(
                "-showwindows: {w:#x}'s own shadow is {:?} logical px now ({:?} before; {why:?}): content {}x{}+{}+{} -> {}x{}+{}+{} X around the same frame",
                new.csd,
                old.csd,
                has.0,
                has.1,
                pos.0,
                pos.1,
                size.0,
                size.1,
                to.0,
                to.1
            );
            // (the desktop hears of a place of the client's own too)
            let clients = clients || (why == Reframe::Shadow && moved);
            if size == has && to == pos {
                return Some((size, to, None, clients));
            }
            super::frame_bytes(size.0, size.1)?;
            let (iw, ih) = winsync::inner_size(i32::from(size.0), i32::from(size.1), border);
            let aux = ConfigureWindowAux::new()
                .x(to.0)
                .y(to.1)
                .width(iw)
                .height(ih);
            let seq = self.x.configure_window(w, &aux).ok()?.sequence_number();
            if size == has {
                // ICCCM 4.1.5: moved and not resized
                let ev = synthetic_configure(w, to.0, to.1, iw, ih, border);
                let _ = self.x.send_event(false, w, EventMask::STRUCTURE_NOTIFY, ev);
            }
            Some((size, to, Some((seq, size != has)), clients))
        })();
        if grabbed {
            let _ = self.x.ungrab_server();
            // out now, as `apply_x`'s: the grab holds every other X client
            let _ = self.x.flush();
        }
        let Some((size, to, sent, clients)) = done else {
            return;
        };
        let now = (self.commit_clock)();
        if let Some(s) = self.windows.get_mut(&w) {
            if let Some((seq, resized)) = sent {
                // X has the new place from this request on (as `reheader`):
                // the next configure registers its resize at it
                if let (Ok(x), Ok(y)) = (i16::try_from(to.0), i16::try_from(to.1)) {
                    s.at = (x, y);
                }
                if resized {
                    s.resized = Some((size, seq));
                }
            }
            // the frame around the pixels the client drew for the old shadow
            // would be wrong: the commit waits for its draw at the new one, at
            // the size it is about to have
            let target = match why {
                Reframe::Answer(Some(z)) if !clients => z,
                _ => size,
            };
            if sent.is_some() || target != size {
                let first = s.frames == 0;
                s.commit_hold.hold(target, now, first);
            }
        }
        // the bridge's own resize: its ConfigureNotify is not the client's
        if synced
            && let Some((seq, _)) = sent
            && let Some(sync) = self.sync.as_mut()
            && !sync.geo.pending(w)
        {
            let r = winsync::Rect::new(to.0, to.1, i32::from(size.0), i32::from(size.1));
            sync.geo.x_sent(w, r, seq);
            if why == Reframe::Shadow {
                sync.geo.shadow_moved(w, at, (self.commit_clock)());
            }
            // but the size it has may be: the desktop hears of it, and keeps
            // the window on its screen
            if clients || why == Reframe::Size {
                sync.geo.resized_by_client(w, (self.commit_clock)());
                self.sync_kick(w);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use decor::{TILE_ALL, TILE_BOTTOM, TILE_LEFT, TILE_RIGHT, TILE_TOP};

    #[test]
    fn the_value_is_mutters() {
        // measured on GNOME 50.1's own Xwayland (research v_tiledcsd)
        const V: u8 = TILE_TOP | TILE_BOTTOM;
        for (tiled, constrained, value) in [
            (0, 0, 170),
            (V | TILE_LEFT, V | TILE_LEFT, 89),
            (V | TILE_RIGHT, V | TILE_RIGHT, 149),
            (TILE_ALL, V | TILE_LEFT, 93),
            (TILE_ALL, V | TILE_RIGHT, 213),
            (V, V, 153),
            (TILE_LEFT | TILE_RIGHT, TILE_LEFT | TILE_RIGHT, 102),
            (TILE_ALL, TILE_ALL, 85),
        ] {
            assert_eq!(gtk_edges(tiled, constrained), value);
        }
        assert_eq!(EDGES_FREE, 170);
    }

    #[test]
    fn a_compositor_that_says_less_is_read_as_mutter_would_say_it() {
        // xdg_wm_base below 7: a tiled edge is taken as constrained
        let left = TopStates {
            tiles: TILE_TOP | TILE_BOTTOM | TILE_LEFT,
            ..TopStates::default()
        };
        assert_eq!(Edges::of(left, false).gtk(), 89);
        assert_eq!(Edges::of(left, true).constrained, 0);
        // maximised without edges (KWin, sway)
        let max = TopStates {
            maximized: true,
            ..TopStates::default()
        };
        assert_eq!(Edges::of(max, true).gtk(), 85);
    }

    #[test]
    fn the_shadow_is_rounded_up_to_logical_pixels_as_mutter_does() {
        assert_eq!(logical_extents([26, 26, 23, 29], 1), [26, 26, 23, 29]);
        assert_eq!(logical_extents([26, 26, 23, 29], 2), [13, 13, 12, 15]);
        assert_eq!(logical_extents([-1, 0, 1, i32::MAX], 1)[..3], [0, 0, 1]);
        let f = decor::FrameGeom::client_side([26, 26, 23, 29]);
        for scale in [1, 2] {
            let s = scale as u16;
            let frame = without_shadow((452 * s, 398 * s), f, scale);
            assert_eq!(frame, (400 * s, 346 * s));
            assert_eq!(with_shadow(frame, f, scale), (452 * s, 398 * s));
        }
        assert_eq!(without_shadow((10, 10), f, 1), (1, 1), "never nothing");
    }
}
