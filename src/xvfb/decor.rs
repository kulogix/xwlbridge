//! `-showwindows` decorations: a bridge-drawn Adwaita-like header for X
//! windows shown on the desktop, in its own `wl_subsurface`.
//!
//! What it does for the user: docs/no-split.md, "Window decorations". This
//! module holds the parts that do not know about X or Wayland:
//!
//! - [`FrameGeom`]: the one conversion between the *content* rectangle (the X
//!   window and its border, which is the space winsync/P1/P2 work in), the
//!   *window* rectangle (content + header, the `xdg_surface` window geometry,
//!   i.e. what mutter's frame rect is) and the *surface* box (the window plus
//!   the invisible resize margin outside it on all four sides), and the hit
//!   test of the frame's zones ([`FrameGeom::hit`]): those of the same X
//!   window framed by GNOME's own Xwayland (R, measured:
//!   contrib/gnome-shell/tests/README-margins.md);
//! - [`decide`]: the section 5.1 decision table, from what the client declares
//!   (`_NET_WM_WINDOW_TYPE`, `_MOTIF_WM_HINTS`, `_GTK_FRAME_EXTENTS`,
//!   override-redirect and WM_HINTS), never from pixels;
//! - [`parse_layout`]: `org.gnome.desktop.wm.preferences button-layout`;
//! - [`Painter`]: cairo + pango through `dlopen` (no new crates; libloading is
//!   already in `Cargo.lock`), painting into a `wl_shm` ARGB8888 buffer.
//!
//! Without cairo/pango the frame is still there (geometry, extents, input):
//! only the title and buttons are missing, and the doctor says why.

use std::ffi::{CString, c_char, c_int, c_void};

use super::shape;

/// The title bar of a GNOME session's X11 frame, logical pixels: GNOME's own
/// Xwayland (R) frames an X11 window with mutter-x11-frames, a GTK 4 window
/// that loads libadwaita when the session is GNOME (mutter
/// src/frames/main.c), whose `headerbar.default-decoration { min-height:
/// 37px }` makes it 37 at the normal font sizes (measured on GNOME 50.1; more
/// when the system font's title line needs it, [`header_height`]).  39 only
/// under GTK's own theme (a gnome-shell started without GNOME in
/// XDG_CURRENT_DESKTOP, which is not what a session draws).
pub const HEADER_HEIGHT: i32 = 37;
/// The title's content box: GtkWindowControls' 30 px controls
/// (`headerbar.default-decoration { min-height: 37px }`, box padding 3 4 4 4).
pub const HEADER_CONTENT_MIN: i32 = 30;
/// The header's vertical padding around its content box (3 + 4).
pub const HEADER_PAD: i32 = 7;

/// The title bar's height for a title line `line` px high (logical): GNOME's
/// own X11 frame is `max(37, max(30, L) + 7)` (measured on GNOME 50.1: 37
/// for every font up to about 19 pt at 96 dpi, 45 at 24 pt).
pub fn header_height(line: i32) -> i32 {
    HEADER_HEIGHT.max(line.max(HEADER_CONTENT_MIN) + HEADER_PAD)
}
/// The invisible resize margin outside the visible frame, logical pixels, on
/// every side the window is not tiled against.  R's zone depth: GNOME's own
/// Xwayland frames an X window with mutter-x11-frames, a GTK 4 window whose
/// input region is its visible frame grown by 12 px on all four sides and
/// which resizes from all of it (README-margins.md, table f).
pub const RESIZE_MARGIN: i32 = 12;
/// How far a corner's diagonal resize zone reaches along each edge, counted
/// from the visible frame's top or left edge (logical pixels): R's corner
/// extent, 24 px from the top/left edge and 23 from the right/bottom edge
/// (GTK's test is `x < 24` on one side and `x > width - 24` on the other).
pub const RESIZE_CORNER: i32 = 24;
/// R's title bar takes no press in its top [`HEADER_DEAD_TOP`] rows, its
/// left [`HEADER_DEAD_LEFT`] columns and its bottom [`HEADER_DEAD_BOTTOM`]
/// rows (GTK's header bar is a window handle only inside them; there is no
/// such band on its right): a press there neither moves the window nor
/// reaches the X client, and a double click there does nothing
/// (README-margins.md).
pub const HEADER_DEAD_TOP: i32 = 4;
/// See [`HEADER_DEAD_TOP`].
pub const HEADER_DEAD_LEFT: i32 = 4;
/// See [`HEADER_DEAD_TOP`].
pub const HEADER_DEAD_BOTTOM: i32 = 4;
/// R's frame's top corners are rounded with this radius, and a press on a
/// pixel outside the rounding (GTK's integer pixel corner strictly outside
/// the circle of this radius centred this far in from both edges) is the
/// corner's diagonal resize (README-margins.md, the corner maps); a tiled,
/// square corner has none.
pub const RESIZE_CORNER_RADIUS: i32 = 8;

/// A framed window's geometry, logical pixels: the header above the content
/// (the visible frame is the content plus the header: the xdg window
/// geometry, mutter's frame rect) and the invisible resize margins outside
/// the visible frame, per side.  An edge the window is tiled against has no
/// margin (the visible frame reaches the screen edge there, as a native tiled
/// window's does).  All zero when a window is not framed.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FrameGeom {
    pub header: i32,
    pub left: i32,
    pub right: i32,
    pub top: i32,
    pub bottom: i32,
    /// The xdg_toplevel tiled states (`TILED_LEFT/RIGHT/TOP/BOTTOM`, as
    /// [`TILE_*`] bits): a corner touching a tiled edge is square, and a
    /// resize zone that would move a tiled edge is no zone.
    pub tiles: u8,
    /// The shadow a client draws inside its own window (left, right, top,
    /// bottom; its `_GTK_FRAME_EXTENTS`): the visible frame is the content
    /// less it, as mutter's frame rect is (`custom_frame_extents`). Zero on a
    /// window with a frame of the bridge's.
    pub csd: [i32; 4],
}

/// `xdg_toplevel_state` 5 (TILED_LEFT) as a [`FrameGeom::tiles`] bit.
pub const TILE_LEFT: u8 = 1;
/// `xdg_toplevel_state` 6 (TILED_RIGHT).
pub const TILE_RIGHT: u8 = 2;
/// `xdg_toplevel_state` 7 (TILED_TOP).
pub const TILE_TOP: u8 = 4;
/// `xdg_toplevel_state` 8 (TILED_BOTTOM).
pub const TILE_BOTTOM: u8 = 8;
/// Every edge: a maximised window's frame (no margin, square corners).
pub const TILE_ALL: u8 = TILE_LEFT | TILE_RIGHT | TILE_TOP | TILE_BOTTOM;

impl FrameGeom {
    pub const NONE: FrameGeom = FrameGeom {
        header: 0,
        left: 0,
        right: 0,
        top: 0,
        bottom: 0,
        tiles: 0,
        csd: [0; 4],
    };
    /// The frame of a window at the default font: [`HEADER_HEIGHT`] and the
    /// resize margins (a shown window's is `framed(header_height_for(""),
    /// 0)`, which is this at the normal font sizes; the tests build windows
    /// with it).
    #[cfg_attr(not(test), allow(dead_code))]
    pub const ADWAITA: FrameGeom = FrameGeom {
        header: HEADER_HEIGHT,
        left: RESIZE_MARGIN,
        right: RESIZE_MARGIN,
        top: RESIZE_MARGIN,
        bottom: RESIZE_MARGIN,
        tiles: 0,
        csd: [0; 4],
    };

    /// The frame of a window with a `header` px title bar tiled on `tiles`:
    /// the margin drops on the tiled edges (the content reaches the screen
    /// edge there) and the corners touching them are square; the header and
    /// the other margins stay.  A maximised window is tiled on every edge
    /// ([`TILE_ALL`]) and keeps its header, as on GNOME's own Xwayland.
    pub fn framed(header: i32, tiles: u8) -> FrameGeom {
        let m = |edge: u8| if tiles & edge != 0 { 0 } else { RESIZE_MARGIN };
        FrameGeom {
            header,
            left: m(TILE_LEFT),
            right: m(TILE_RIGHT),
            top: m(TILE_TOP),
            bottom: m(TILE_BOTTOM),
            tiles,
            csd: [0; 4],
        }
    }

    /// The frame of a window whose client draws its own decorations: nothing
    /// of the bridge's around the content, and the client's shadow `csd`
    /// inside it.
    pub fn client_side(csd: [i32; 4]) -> FrameGeom {
        FrameGeom {
            csd: csd.map(|v| v.max(0)),
            ..FrameGeom::NONE
        }
    }

    /// Whether the client draws a shadow inside its content.
    pub fn has_shadow(self) -> bool {
        self.csd != [0; 4]
    }

    pub fn is_framed(self) -> bool {
        self.header > 0 || self.left > 0 || self.right > 0 || self.top > 0 || self.bottom > 0
    }

    /// The four corner radii of the visible window: top left, top right,
    /// bottom left, bottom right. 0 where the corner touches a tiled edge
    /// (a native tiled window's square flush corner), `radius` at the top
    /// corners elsewhere.  The bottom corners are ALWAYS 0: GNOME 50.1's own
    /// X11 frame (mutter-x11-frames) rounds only its top (libadwaita's
    /// `window.csd.ssd-frame` sets both `border-bottom-*-radius` to 0),
    /// measured in v_sqbottom against R's shots: R's bottom-corner cut is
    /// 0 px at S=1 and S=2 (the client fills the frame to its corner
    /// pixel), while rounding them cost a 9.3/10.1 inward bottom-corner
    /// crop MAE.
    pub fn corner_radii(self, radius: f64) -> (f64, f64, f64, f64) {
        let square = |edges: u8| (self.tiles & edges != 0).then_some(0.0);
        (
            square(TILE_LEFT | TILE_TOP).unwrap_or(radius),
            square(TILE_RIGHT | TILE_TOP).unwrap_or(radius),
            0.0,
            0.0,
        )
    }

    /// The surface box: the visible frame (content + header) plus the
    /// margins on all four sides.
    pub fn surface_size(self, content: (u16, u16)) -> (u16, u16) {
        let m = (self.left.max(0) + self.right.max(0)) as u32;
        let v = (self.top.max(0) + self.header.max(0) + self.bottom.max(0)) as u32;
        (
            (u32::from(content.0) + m).min(u32::from(u16::MAX)) as u16,
            (u32::from(content.1) + v).min(u32::from(u16::MAX)) as u16,
        )
    }

    /// The visible frame (xdg window geometry): the content plus the header,
    /// with the invisible resize margins outside it, or less the client's own
    /// shadow.
    pub fn window_size(self, content: (u16, u16)) -> (u16, u16) {
        let hh = self.header.max(0) as u32;
        let [l, r, t, b] = self.csd.map(|v| v as u32);
        (
            u32::from(content.0).saturating_sub(l + r) as u16,
            (u32::from(content.1).saturating_sub(t + b) + hh).min(u32::from(u16::MAX)) as u16,
        )
    }

    /// The window rectangle around a content rectangle: the content's origin,
    /// moved up by the header; the resize margins lie outside it. The
    /// client's own shadow is taken off.
    pub fn window_rect(self, x: i32, y: i32, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let hh = self.header.max(0);
        let [l, r, t, b] = self.csd;
        (
            x.saturating_add(l),
            y.saturating_sub(hh).saturating_add(t),
            w.saturating_sub(l + r).max(0),
            h.saturating_add(hh).saturating_sub(t + b).max(0),
        )
    }

    /// The content rectangle inside a window rectangle (the inverse of
    /// [`Self::window_rect`]).
    pub fn window_content_rect(self, x: i32, y: i32, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let hh = self.header.max(0);
        let [l, r, t, b] = self.csd;
        (
            x.saturating_sub(l),
            y.saturating_add(hh).saturating_sub(t),
            w.saturating_add(l + r).max(0),
            h.saturating_sub(hh).saturating_add(t + b).max(0),
        )
    }

    /// Where the visible frame's outer corner (the header's top left, the
    /// xdg window geometry's origin) is inside the surface: the left and top
    /// margins, or the client's own shadow.
    pub fn frame_origin(self) -> (i32, i32) {
        (
            self.left.max(0) + self.csd[0],
            self.top.max(0) + self.csd[2],
        )
    }

    /// Where the content's outer corner is inside the surface: below the
    /// top margin and the header.
    pub fn content_origin(self) -> (i32, i32) {
        (
            self.left.max(0),
            self.top.max(0).saturating_add(self.header.max(0)),
        )
    }

    /// What a surface point is over (logical surface coordinates; `content`
    /// is the logical content size; the header's buttons are tested first by
    /// the caller, `hit_button`).  The zones are R's, as measured
    /// (README-margins.md): the whole pixel decides (R's frame gets the
    /// pointer's pixel, so a pixel's corner and its centre are the same
    /// point); outside the visible frame on all four sides, up to the margin,
    /// is a resize zone, except the first column right of it and the first
    /// row below it (GTK's `x > width`), which take the press and do nothing;
    /// a zone within [`RESIZE_CORNER`] of a corner is diagonal; a zone that
    /// would move a tiled edge is no zone (GTK's edge constraints).  Inside
    /// the visible frame there is no resize but in the rounding of the top
    /// corners ([`RESIZE_CORNER_RADIUS`]): the header is the title bar except
    /// its dead bands ([`HEADER_DEAD_TOP`]).
    pub fn hit(self, p: (f64, f64), content: (u16, u16)) -> Hit {
        let (sw, sh) = self.surface_size(content);
        let (x, y) = (p.0, p.1);
        if !(x >= 0.0 && y >= 0.0 && x < f64::from(sw) && y < f64::from(sh)) {
            return Hit::Outside;
        }
        // the pixel, relative to the visible frame's top-left pixel
        let fx = x.floor() as i32 - self.left.max(0);
        let fy = y.floor() as i32 - self.top.max(0);
        let w = i32::from(content.0);
        let h = i32::from(content.1).saturating_add(self.header.max(0));
        let c = RESIZE_CORNER;
        let edge = if fx < 0 {
            Some(if fy < c {
                Edge::NorthWest
            } else if fy > h - c {
                Edge::SouthWest
            } else {
                Edge::West
            })
        } else if fx > w {
            Some(if fy < c {
                Edge::NorthEast
            } else if fy > h - c {
                Edge::SouthEast
            } else {
                Edge::East
            })
        } else if fy < 0 {
            Some(if fx < c {
                Edge::NorthWest
            } else if fx > w - c {
                Edge::NorthEast
            } else {
                Edge::North
            })
        } else if fy > h {
            Some(if fx < c {
                Edge::SouthWest
            } else if fx > w - c {
                Edge::SouthEast
            } else {
                Edge::South
            })
        } else {
            None
        };
        // inside the visible frame: the rounding of the header's top corners
        // (outside the circle, a corner zone; GTK tests the pixel's corner)
        let r = RESIZE_CORNER_RADIUS;
        let rounded = |u: i32, corner: u8| {
            self.header > 0
                && self.tiles & corner == 0
                && (0..=r).contains(&u)
                && (0..r).contains(&fy)
                && (r - u) * (r - u) + (r - fy) * (r - fy) > r * r
        };
        let edge = edge.or_else(|| {
            if fx < w && rounded(fx, TILE_TOP | TILE_LEFT) {
                Some(Edge::NorthWest)
            } else if fx < w && rounded(w - fx, TILE_TOP | TILE_RIGHT) {
                Some(Edge::NorthEast)
            } else {
                None
            }
        });
        match edge {
            Some(e) if self.tiles & e.sides() == 0 => Hit::Edge(e),
            Some(_) => Hit::Border,
            None if fx >= w || fy >= h => Hit::Border,
            None if fy < self.header.max(0) => {
                if fy < HEADER_DEAD_TOP
                    || fx < HEADER_DEAD_LEFT
                    || fy >= self.header - HEADER_DEAD_BOTTOM
                {
                    Hit::Border
                } else {
                    Hit::Title
                }
            }
            None => Hit::Content,
        }
    }
}

/// What a press on a framed surface is over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    Outside,
    Content,
    Title,
    Edge(Edge),
    /// The frame's own pixel that is neither a resize zone nor the title
    /// bar (R: GTK's frame window takes the press and does nothing): the
    /// press is swallowed, the cursor is the default one.
    Border,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Edge {
    North,
    South,
    East,
    West,
    NorthWest,
    NorthEast,
    SouthWest,
    SouthEast,
}

impl Edge {
    /// The sides a resize from this edge moves, as [`TILE_*`] bits.
    pub fn sides(self) -> u8 {
        match self {
            Edge::North => TILE_TOP,
            Edge::South => TILE_BOTTOM,
            Edge::East => TILE_RIGHT,
            Edge::West => TILE_LEFT,
            Edge::NorthWest => TILE_TOP | TILE_LEFT,
            Edge::NorthEast => TILE_TOP | TILE_RIGHT,
            Edge::SouthWest => TILE_BOTTOM | TILE_LEFT,
            Edge::SouthEast => TILE_BOTTOM | TILE_RIGHT,
        }
    }

    /// The edge a resize that moves `sides` starts from (the inverse of
    /// [`Edge::sides`]; none for no side, or two opposite ones).
    pub fn of_sides(sides: u8) -> Option<Edge> {
        [
            Edge::North,
            Edge::South,
            Edge::East,
            Edge::West,
            Edge::NorthWest,
            Edge::NorthEast,
            Edge::SouthWest,
            Edge::SouthEast,
        ]
        .into_iter()
        .find(|e| e.sides() == sides)
    }
}

/// The window types that get a frame (section 5.1). The names are
/// `_NET_WM_WINDOW_TYPE` atom names without the prefix, lowercased; `None` is
/// an untyped window (framed, like `NORMAL`).
pub fn frame_type_ok(kind: Option<&str>) -> bool {
    match kind {
        None => true,
        // ("modal_dialog": a DIALOG mutter made modal, `refresh_actions`'s
        // recalculated type; GNOME's own Xwayland frames it as any dialog)
        Some(
            "normal" | "dialog" | "modal_dialog" | "utility" | "toolbar" | "untyped" | "unknown",
        ) => true,
        Some(_) => false,
    }
}

/// Why a window is or is not framed (logged and shown by the doctor).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    Normal,
    WindowType,
    MotifNoDecorations,
    ClientSideDecorations,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::Normal => "NORMAL, no client decorations",
            Why::WindowType => "_NET_WM_WINDOW_TYPE",
            Why::MotifNoDecorations => "_MOTIF_WM_HINTS decorations 0",
            Why::ClientSideDecorations => "_GTK_FRAME_EXTENTS (client-side decorations)",
        }
    }
}

/// What the frame may do, from `_MOTIF_WM_HINTS.functions` (absent = all),
/// and which controls it draws.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Decision {
    pub framed: bool,
    pub why: Why,
    /// What a press may do (mutter's features once [`Decision::actions`]
    /// ran): mutter refuses a minimise or a maximise the window has no
    /// function for, so a drawn control that is refused does nothing.
    pub move_: bool,
    pub resize: bool,
    pub close: bool,
    pub minimize: bool,
    pub maximize: bool,
    /// The controls GNOME's own X11 frame draws: mutter-x11-frames decides
    /// them from two properties and nothing else (meta-frame.c:354-439,
    /// re-read on every change): close unless `_MOTIF_WM_HINTS` functions
    /// remove it, maximise unless WM_NORMAL_HINTS fix the size (PMinSize and
    /// PMaxSize with min == max on both axes), minimise always.  The window
    /// type, transiency, modality and the Motif minimise/maximise bits change
    /// nothing (measured on GNOME 50.1).
    pub show_close: bool,
    pub show_minimize: bool,
    pub show_maximize: bool,
}

impl Decision {
    /// Not framed, no controls.
    pub const NONE: Decision = Decision {
        framed: false,
        why: Why::WindowType,
        move_: false,
        resize: false,
        close: false,
        minimize: false,
        maximize: false,
        show_close: false,
        show_minimize: false,
        show_maximize: false,
    };

    /// Takes what a press may do (the drag handles and what a drawn
    /// control's click does) from the window's features
    /// (`wmstate::features`, mutter's `recalc_features`): mutter refuses a
    /// minimise without `has_minimize_func` (core/window.c:2737) and a
    /// maximise without `has_maximize_func` (x11/window-x11.c:3341). Which
    /// controls are drawn is the frames client's rule (`show_*`), not this.
    /// A window that is not framed keeps no buttons.
    pub fn actions(mut self, features: &super::wmstate::Features) -> Decision {
        if self.framed {
            self.move_ = features.move_;
            self.resize = features.resize;
            self.close = features.close;
            self.minimize = features.minimize;
            self.maximize = features.maximize;
        }
        self
    }
}

const MWM_HINTS_FUNCTIONS: u32 = 1 << 0;
const MWM_HINTS_DECORATIONS: u32 = 1 << 1;
const MWM_FUNC_ALL: u32 = 1 << 0;
const MWM_FUNC_RESIZE: u32 = 1 << 1;
const MWM_FUNC_MOVE: u32 = 1 << 2;
const MWM_FUNC_MINIMIZE: u32 = 1 << 3;
const MWM_FUNC_MAXIMIZE: u32 = 1 << 4;
const MWM_FUNC_CLOSE: u32 = 1 << 5;
/// WM_NORMAL_HINTS flags: PMinSize, PMaxSize.
const P_MIN_SIZE: u32 = 1 << 4;
const P_MAX_SIZE: u32 = 1 << 5;

/// Whether `WM_NORMAL_HINTS` (32-bit values) make the window not resizable
/// for mutter's frames client (meta-frame.c `frame_sync_wm_normal_hints`):
/// PMinSize and PMaxSize both set and min == max on both axes. A property
/// shorter than Xlib's oldest layout (15 values) is no hints.
pub fn fixed_size(normal_hints: &[u32]) -> bool {
    let flags = normal_hints.first().copied().unwrap_or(0);
    normal_hints.len() >= 15
        && flags & P_MIN_SIZE != 0
        && flags & P_MAX_SIZE != 0
        && normal_hints[5] == normal_hints[7]
        && normal_hints[6] == normal_hints[8]
}

/// The section 5.1 decision table. `motif` is `_MOTIF_WM_HINTS` as 32-bit
/// values (empty: none), `gtk_extents` a present `_GTK_FRAME_EXTENTS`,
/// `no_input` WM_HINTS `input == False` without `WM_TAKE_FOCUS`, and
/// `normal_hints` WM_NORMAL_HINTS (empty: none; only for which controls are
/// drawn).
pub fn decide(
    kind: Option<&str>,
    motif: &[u32],
    gtk_extents: Option<[i32; 4]>,
    no_input: bool,
    normal_hints: &[u32],
) -> Decision {
    // WM_HINTS `input == False` alone does not mean "no frame": an X window
    // manager frames xclock and display-only tools too (the toolkit matrix
    // measures this); only an override-redirect window has no frame.
    let _ = no_input;
    if gtk_extents.is_some() {
        return Decision {
            why: Why::ClientSideDecorations,
            ..Decision::NONE
        };
    }
    if !frame_type_ok(kind) {
        return Decision {
            why: Why::WindowType,
            ..Decision::NONE
        };
    }
    let flags = motif.first().copied().unwrap_or(0);
    if flags & MWM_HINTS_DECORATIONS != 0 && motif.len() >= 3 && motif[2] == 0 {
        return Decision {
            why: Why::MotifNoDecorations,
            ..Decision::NONE
        };
    }
    // _MOTIF_WM_HINTS functions: with MWM_FUNC_ALL the listed bits remove
    // functions, without it only the listed bits are allowed (mutter's rule,
    // `wmstate::features`, and the frames client's for close)
    let funcs = (flags & MWM_HINTS_FUNCTIONS != 0 && motif.len() >= 2).then(|| motif[1]);
    let may = |bit: u32| match funcs {
        None => true,
        Some(f) if f & MWM_FUNC_ALL != 0 => f & bit == 0,
        Some(f) => f & bit != 0,
    };
    Decision {
        framed: true,
        why: Why::Normal,
        move_: may(MWM_FUNC_MOVE),
        resize: may(MWM_FUNC_RESIZE),
        close: may(MWM_FUNC_CLOSE),
        minimize: may(MWM_FUNC_MINIMIZE),
        maximize: may(MWM_FUNC_MAXIMIZE),
        show_close: may(MWM_FUNC_CLOSE),
        show_minimize: true,
        show_maximize: !fixed_size(normal_hints),
    }
}

/// A titlebar click action (`org.gnome.desktop.wm.preferences
/// action-*-click-titlebar`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TitlebarAction {
    None,
    Menu,
    Lower,
    Minimize,
    Maximize,
    ToggleMaximize,
}

impl TitlebarAction {
    /// The name GNOME's `action-*-click-titlebar` value has. Asked for by
    /// `decor_settings` alone (the `gnome` feature's watcher), so without it
    /// nothing parses a name.
    #[cfg_attr(not(feature = "gnome"), allow(dead_code))]
    pub fn parse(s: &str) -> Option<TitlebarAction> {
        Some(match s {
            "none" => TitlebarAction::None,
            "menu" => TitlebarAction::Menu,
            "lower" => TitlebarAction::Lower,
            "minimize" | "minimise" => TitlebarAction::Minimize,
            "maximize" | "maximise" => TitlebarAction::Maximize,
            "toggle-maximize" => TitlebarAction::ToggleMaximize,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TitlebarAction::None => "none",
            TitlebarAction::Menu => "menu",
            TitlebarAction::Lower => "lower",
            TitlebarAction::Minimize => "minimize",
            TitlebarAction::Maximize => "maximize",
            TitlebarAction::ToggleMaximize => "toggle-maximize",
        }
    }
}

/// A header control. `Spacer` takes room but draws nothing; GNOME's X11
/// frame draws no window-menu control (`appmenu`, `menu` and `icon` in
/// `button-layout` draw nothing and take no room: measured for `menu` on
/// GNOME 50.1).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Button {
    Close,
    Minimize,
    Maximize,
    Spacer,
}

/// `button-layout` split into the two sides.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Layout {
    pub left: Vec<Button>,
    pub right: Vec<Button>,
}

impl Layout {
    /// The buttons as mutter/libdecor read the string: `(none)` and an empty
    /// string mean none, a missing `:` puts everything on the left, unknown
    /// names are ignored (as mutter ignores them).
    pub fn parse(s: &str) -> Layout {
        let s = s.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("(none)") {
            return Layout::default();
        }
        let (left, right) = match s.split_once(':') {
            Some((l, r)) => (l, r),
            None => (s, ""),
        };
        let side = |part: &str| {
            part.split(',')
                .filter_map(|name| match name.trim() {
                    "close" => Some(Button::Close),
                    "minimize" | "minimise" => Some(Button::Minimize),
                    "maximize" | "maximise" => Some(Button::Maximize),
                    "spacer" => Some(Button::Spacer),
                    _ => None,
                })
                .collect()
        };
        Layout {
            left: side(left),
            right: side(right),
        }
    }

    /// The controls GNOME's own X11 frame draws for the window, in layout
    /// order (`Decision::show_*`, the frames client's rule).
    pub fn shown(&self, d: &Decision) -> Layout {
        let keep = |b: Button| match b {
            Button::Close => d.show_close,
            Button::Minimize => d.show_minimize,
            Button::Maximize => d.show_maximize,
            Button::Spacer => true,
        };
        Layout {
            left: self.left.iter().copied().filter(|b| keep(*b)).collect(),
            right: self.right.iter().copied().filter(|b| keep(*b)).collect(),
        }
    }
}

/// The look of GNOME's own X11 frame (mutter-x11-frames under libadwaita,
/// the `headerbar.default-decoration` of an `ssd-frame` window) in one theme
/// and colour scheme: its geometry and its palette, as measured on GNOME
/// 50.1's own Xwayland (R).
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    /// The frame's invisible resize margin (settings/look, M3).
    #[allow(dead_code)]
    pub margin: i32,
    /// The frame's TOP corner radius (`--window-radius: 15px`); its bottom
    /// corners are square, as GNOME's own X11 frame's are (v_sqbottom; see
    /// [`FrameGeom::corner_radii`]).
    pub radius: f64,
    /// The visible window-control circle (`windowcontrols > button {
    /// min-width: 22px }`).
    pub button: f64,
    /// The control around it (22 px + 2 x 4 px padding = 30).
    pub control: f64,
    /// The symbolic icon box, at the control's origin + 7 (`> image {
    /// padding: 3px }`).
    pub icon: f64,
    /// The controls' inset from the header's left and right edges (measured:
    /// the rightmost control ends 3 px in) and from its top.
    pub pad: f64,
    pub top: f64,
    /// Between two controls (pitch = control + spacing = 33).
    pub spacing: f64,
    pub bg_active: [f64; 4],
    pub bg_backdrop: [f64; 4],
    /// The header's foreground, with its alpha (0.80 in Adwaita light).
    pub fg: [f64; 4],
    /// The window's 1 px outline on the header's top row and side columns
    /// (dark only: white at 6.6 %), in the active and the backdrop state.
    pub edge: Option<[f64; 4]>,
    /// The header's bottom row (`box-shadow: inset 0 -1px
    /// headerbar-shade-color`).
    pub shade: [f64; 4],
    /// GNOME's accent colour (M3); kept in the table for the measured look.
    #[allow(dead_code)]
    pub accent: [f64; 4],
}

const fn rgba(r: u8, g: u8, b: u8, a: f64) -> [f64; 4] {
    [r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0, a]
}

/// The windowhandle's opacity in the backdrop state (`headerbar:backdrop >
/// windowhandle { filter: opacity(.5) }`): the controls and the title are
/// drawn as one group at this opacity, which gives every measured backdrop
/// pixel (title, circle and glyph) of the four palettes.
pub const BACKDROP_OPACITY: f64 = 0.5;
/// A control's circle is the foreground at this share of its alpha
/// (`currentColor 10%`; 15 % on hover and 30 % when pressed): 0.10 x 0.80 in
/// Adwaita light, measured 235 over white.
pub const CIRCLE_ALPHA: f64 = 0.10;

/// Whether the session's gtk-theme is drawn with Ubuntu's Yaru stylesheets
/// of libadwaita (`gtk-theme` starts with "Yaru"); any other name gets the
/// upstream palette.
pub fn yaru_theme(gtk_theme: &str) -> bool {
    gtk_theme.starts_with("Yaru")
}

/// The gtk-theme to assume before GNOME's settings arrive (and without
/// them): Yaru on an Ubuntu session (`XDG_CURRENT_DESKTOP` names it), else
/// GNOME's own Adwaita.
pub fn default_gtk_theme(current_desktop: Option<&str>) -> &'static str {
    if current_desktop.is_some_and(|d| d.to_ascii_lowercase().contains("ubuntu")) {
        "Yaru"
    } else {
        "Adwaita"
    }
}

impl Metrics {
    /// The frame of a GNOME session in gtk-theme family `yaru` (Ubuntu's
    /// libadwaita Yaru stylesheets) or upstream Adwaita, light or `dark`.
    /// Measured on GNOME 50.1's own Xwayland (libadwaita 1.9.1-0ubuntu0.2),
    /// header band at S = 1:
    ///
    /// |                 | Yaru light | Yaru dark | Adwaita light    | Adwaita dark |
    /// |-----------------|------------|-----------|------------------|--------------|
    /// | active bg       | 250        | 57        | 255              | 46,46,50     |
    /// | backdrop bg     | 250        | 44        | 250,250,251      | 34,34,38     |
    /// | fg              | 61         | 247       | rgba(0,0,6,0.80) | 255          |
    /// | 1 px edge       | none       | white 6.6 %                  || white 6.6 % |
    ///
    /// The shade row is rgb(0,0,6) at 12 % (light) / 36 % (dark).
    pub fn theme(yaru: bool, dark: bool) -> Metrics {
        let white_edge = Some(rgba(0xff, 0xff, 0xff, 0.066));
        let (bg_active, bg_backdrop, fg, edge) = match (yaru, dark) {
            // Yaru `default-light.css`: --headerbar-bg-color #FAFAFA (also
            // in the backdrop), fg #3d3d3d
            (true, false) => (
                rgba(0xfa, 0xfa, 0xfa, 1.0),
                rgba(0xfa, 0xfa, 0xfa, 1.0),
                rgba(0x3d, 0x3d, 0x3d, 1.0),
                None,
            ),
            // Yaru `default-dark.css`: #393939 active, #2c2c2c backdrop,
            // fg #f7f7f7
            (true, true) => (
                rgba(0x39, 0x39, 0x39, 1.0),
                rgba(0x2c, 0x2c, 0x2c, 1.0),
                rgba(0xf7, 0xf7, 0xf7, 1.0),
                white_edge,
            ),
            // libadwaita: headerbar #ffffff, backdrop the window's #fafafb,
            // fg rgb(0 0 6 / 80%)
            (false, false) => (
                rgba(0xff, 0xff, 0xff, 1.0),
                rgba(0xfa, 0xfa, 0xfb, 1.0),
                rgba(0x00, 0x00, 0x06, 0.80),
                None,
            ),
            // libadwaita dark: #2e2e32, backdrop #222226, fg white
            (false, true) => (
                rgba(0x2e, 0x2e, 0x32, 1.0),
                rgba(0x22, 0x22, 0x26, 1.0),
                rgba(0xff, 0xff, 0xff, 1.0),
                white_edge,
            ),
        };
        Metrics {
            margin: RESIZE_MARGIN,
            // `--window-radius: 15px` (the top corner profile is v_realr's)
            radius: 15.0,
            button: 22.0,
            control: 30.0,
            icon: 16.0,
            pad: 3.0,
            top: 3.0,
            spacing: 3.0,
            bg_active,
            bg_backdrop,
            fg,
            edge,
            shade: rgba(0x00, 0x00, 0x06, if dark { 0.36 } else { 0.12 }),
            // (not measured on R: v_realr)
            accent: rgba(0x35, 0x84, 0xe4, 1.0),
        }
    }
}

/// What the header shows.
#[derive(Clone, Debug)]
pub struct HeaderState {
    pub title: String,
    /// The window appears focused (xdg_toplevel's `activated`: mutter's
    /// `meta_window_appears_focused`, which its own Xwayland writes as
    /// `_NET_WM_STATE_FOCUSED` on the frame): the active colours, else the
    /// backdrop ones.
    pub active: bool,
    pub dark: bool,
    /// The session's gtk-theme is Yaru ([`yaru_theme`]).
    pub yaru: bool,
    pub layout: Layout,
    /// The pointer is over this button (null when not on a button).
    pub hover: Option<Button>,
    /// This button is held down.
    pub pressed: Option<Button>,
    /// The title's font description (GNOME's system font, `font-name`; the
    /// title is drawn at weight 700): [`DEFAULT_FONT`] when None.
    pub font: Option<String>,
    /// GNOME's `text-scaling-factor`: the title is laid out at 96 x this dpi.
    pub text_scale: f64,
    /// The window's tiled states (`TILE_*`): a top corner touching a tiled
    /// edge is drawn square.
    pub tiles: u8,
    /// The window is maximised: the maximise control draws the restore
    /// glyph.
    pub maximized: bool,
    /// The header's height H in logical pixels (the controls are centred in
    /// it; the buffer may carry an overlap row below it).
    pub height: i32,
}

impl Default for HeaderState {
    fn default() -> Self {
        HeaderState {
            title: String::new(),
            active: true,
            dark: false,
            yaru: false,
            layout: Layout::default(),
            hover: None,
            pressed: None,
            font: None,
            text_scale: 1.0,
            tiles: 0,
            maximized: false,
            height: HEADER_HEIGHT,
        }
    }
}

/// The rectangle of each drawn control in header coordinates (logical), left
/// to right: (button, x, y, w, h). R's frame: 30 px controls at y = 3 + (H -
/// 37) / 2 (integer division, so they stay centred in a taller header), the
/// right group ending 3 px in from the right edge, the left one starting 3 px
/// in, 33 px apart; a spacer takes a control's room and draws nothing.
pub fn button_rects(
    m: &Metrics,
    surface_w: f64,
    header_h: i32,
    layout: &Layout,
) -> Vec<(Button, f64, f64, f64, f64)> {
    let mut out = Vec::with_capacity(layout.left.len() + layout.right.len());
    let y = m.top + f64::from((header_h - HEADER_HEIGHT).max(0) / 2);
    let pitch = m.control + m.spacing;
    let mut x = m.pad;
    for &b in &layout.left {
        if b != Button::Spacer {
            out.push((b, x, y, m.control, m.control));
        }
        x += pitch;
    }
    let mut x = surface_w - m.pad - m.control;
    for &b in layout.right.iter().rev() {
        if b != Button::Spacer {
            out.push((b, x, y, m.control, m.control));
        }
        x -= pitch;
    }
    out.sort_by(|a, b| a.1.total_cmp(&b.1));
    out
}

/// The control under a header point, if any (`header_h`: the header's
/// height H). R's takes one pixel more on its right and below than it is
/// drawn (GTK's point test includes the far edge, and X's points are whole
/// pixels; measured on GNOME 50.1), so `p` is the pixel's top left corner.
pub fn hit_button(
    m: &Metrics,
    surface_w: f64,
    header_h: i32,
    layout: &Layout,
    p: (f64, f64),
) -> Option<Button> {
    button_rects(m, surface_w, header_h, layout)
        .into_iter()
        .find(|&(_, x, y, w, h)| p.0 >= x && p.0 <= x + w && p.1 >= y && p.1 <= y + h)
        .map(|(b, ..)| b)
}

/// The title's left edge in a header `w` wide (logical px) for a title `tw`
/// wide between the control groups' band `[left_end, right_start]`:
/// centred in the header when it fits there, else moved aside into the band
/// (GtkHeaderBar's centre layout).
pub fn title_x(w: f64, tw: f64, left_end: f64, right_start: f64) -> f64 {
    let centred = (w - tw) / 2.0;
    centred.min(right_start - tw).max(left_end)
}

/// The title's top in the header (logical px) for a title line `line` px
/// high: GtkLabel in the 30 px content box below the 3 px top padding,
/// centred (`3 + (max(30, L) - L) / 2`, integer division; 9 for L = 18).
pub fn title_y(line: i32) -> i32 {
    3 + (line.max(30) - line) / 2
}

// ---------------------------------------------------------------- painting

type CairoSurface = *mut c_void;
type Cairo = *mut c_void;
type PangoLayout = *mut c_void;
type PangoFontDescription = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PangoRectangle {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
}

const CAIRO_FORMAT_ARGB32: c_int = 0;
const CAIRO_OPERATOR_OVER: c_int = 2;
const CAIRO_OPERATOR_SOURCE: c_int = 1;
const CAIRO_FILL_RULE_EVEN_ODD: c_int = 1;
const PANGO_ELLIPSIZE_END: c_int = 3;
const PANGO_ALIGN_CENTER: c_int = 1;
const PANGO_SCALE: c_int = 1024;
/// `cairo_hint_metrics_t` CAIRO_HINT_METRICS_OFF (DEFAULT 0, OFF 1, ON 2).
const CAIRO_HINT_METRICS_OFF: c_int = 1;
/// `cairo_hint_style_t` CAIRO_HINT_STYLE_SLIGHT.
const CAIRO_HINT_STYLE_SLIGHT: c_int = 2;
/// `cairo_antialias_t` CAIRO_ANTIALIAS_GRAY: GTK 4 draws text with
/// greyscale antialiasing.
const CAIRO_ANTIALIAS_GRAY: c_int = 2;
/// The title's weight (`.title { font-weight: bold }`).
const TITLE_WEIGHT: c_int = 700;
/// The title's font description before GNOME's settings arrive: GNOME 50's
/// `font-name` default.
pub const DEFAULT_FONT: &str = "Adwaita Sans 11";

#[cfg(test)]
thread_local! {
    /// How many title lines [`Painter::title_line`] laid out on this thread
    /// (tests count the layouts a map or a title change makes).
    pub static TITLE_LINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// cairo + pango + gobject, opened by `dlopen` at start. Every symbol is
/// resolved once; a missing library or symbol is an error the caller logs and
/// turns into "frames without titles" (geometry and input still work).
pub struct Painter {
    metrics: Metrics,
    dark: bool,
    yaru: bool,
    /// Buffer scale: the buffer is `scale` times the logical header size
    /// (sharp at 2x); painting is done in logical pixels through a cairo
    /// transform.  1.0 = the 0.2.0 behaviour.
    scale: f64,
    cairo: libloading::Library,
    pango: libloading::Library,
    gobject: libloading::Library,
    image_surface_create_for_data:
        unsafe extern "C" fn(*mut u8, c_int, c_int, c_int, c_int) -> CairoSurface,
    create: unsafe extern "C" fn(CairoSurface) -> Cairo,
    destroy: unsafe extern "C" fn(Cairo),
    surface_destroy: unsafe extern "C" fn(CairoSurface),
    surface_flush: unsafe extern "C" fn(CairoSurface),
    surface_mark_dirty: unsafe extern "C" fn(CairoSurface),
    set_source_rgba: unsafe extern "C" fn(Cairo, f64, f64, f64, f64),
    set_operator: unsafe extern "C" fn(Cairo, c_int),
    paint: unsafe extern "C" fn(Cairo),
    rectangle: unsafe extern "C" fn(Cairo, f64, f64, f64, f64),
    fill: unsafe extern "C" fn(Cairo),
    set_fill_rule: unsafe extern "C" fn(Cairo, c_int),
    new_sub_path: unsafe extern "C" fn(Cairo),
    arc: unsafe extern "C" fn(Cairo, f64, f64, f64, f64, f64),
    close_path: unsafe extern "C" fn(Cairo),
    move_to: unsafe extern "C" fn(Cairo, f64, f64),
    line_to: unsafe extern "C" fn(Cairo, f64, f64),
    curve_to: unsafe extern "C" fn(Cairo, f64, f64, f64, f64, f64, f64),
    stroke: unsafe extern "C" fn(Cairo),
    set_line_width: unsafe extern "C" fn(Cairo, f64),
    set_antialias: unsafe extern "C" fn(Cairo, c_int),
    scale_ctx: unsafe extern "C" fn(Cairo, f64, f64),
    save: unsafe extern "C" fn(Cairo),
    restore: unsafe extern "C" fn(Cairo),
    push_group: unsafe extern "C" fn(Cairo),
    pop_group_to_source: unsafe extern "C" fn(Cairo),
    paint_with_alpha: unsafe extern "C" fn(Cairo, f64),
    pango_create_layout: unsafe extern "C" fn(Cairo) -> PangoLayout,
    layout_set_text: unsafe extern "C" fn(PangoLayout, *const c_char, c_int),
    layout_set_font_description: unsafe extern "C" fn(PangoLayout, PangoFontDescription),
    layout_set_ellipsize: unsafe extern "C" fn(PangoLayout, c_int),
    layout_set_width: unsafe extern "C" fn(PangoLayout, c_int),
    layout_set_alignment: unsafe extern "C" fn(PangoLayout, c_int),
    layout_get_pixel_extents:
        unsafe extern "C" fn(PangoLayout, *mut PangoRectangle, *mut PangoRectangle),
    pango_show_layout: unsafe extern "C" fn(Cairo, PangoLayout),
    font_description_from_string: unsafe extern "C" fn(*const c_char) -> PangoFontDescription,
    font_description_free: unsafe extern "C" fn(PangoFontDescription),
    font_description_set_weight: unsafe extern "C" fn(PangoFontDescription, c_int),
    layout_set_single_paragraph_mode: unsafe extern "C" fn(PangoLayout, c_int),
    layout_get_context: unsafe extern "C" fn(PangoLayout) -> *mut c_void,
    layout_context_changed: unsafe extern "C" fn(PangoLayout),
    context_set_font_options: unsafe extern "C" fn(*mut c_void, *const c_void),
    context_set_resolution: unsafe extern "C" fn(*mut c_void, f64),
    image_surface_create: unsafe extern "C" fn(c_int, c_int, c_int) -> CairoSurface,
    font_options_create: unsafe extern "C" fn() -> *mut c_void,
    font_options_destroy: unsafe extern "C" fn(*mut c_void),
    font_options_set_hint_metrics: unsafe extern "C" fn(*mut c_void, c_int),
    font_options_set_hint_style: unsafe extern "C" fn(*mut c_void, c_int),
    font_options_set_antialias: unsafe extern "C" fn(*mut c_void, c_int),
    g_object_unref: unsafe extern "C" fn(*mut c_void),
    /// How many headers were painted (tests: the warm-up).
    #[cfg(test)]
    paints: std::cell::Cell<u32>,
    /// How many cairo groups the paints pushed (tests: only a backdrop
    /// header composites its windowhandle through one).
    #[cfg(test)]
    groups: std::cell::Cell<u32>,
}

unsafe fn symbol<T: Copy>(lib: &libloading::Library, name: &str) -> Result<T, String> {
    let bytes = name.as_bytes();
    // SAFETY: `get` copies the symbol address; the caller stores it with the
    // exact C signature of that symbol.
    unsafe { lib.get::<T>(bytes) }
        .map(|s| *s)
        .map_err(|e| format!("{name}: {e}"))
}

impl Painter {
    /// Loads cairo/pango and picks the frame's metrics for the gtk-theme
    /// family (`yaru`) and the colour scheme (`dark`).
    pub fn load(yaru: bool, dark: bool) -> Result<Painter, String> {
        let painter = Self::open(yaru, dark)?;
        // fontconfig, pango, cairo and the default title face load at the
        // first paint (5.7-7.4 ms measured at a run's first map): done now,
        // before any map (v_firstframe A4b)
        painter.warm(None, 1.0);
        Ok(painter)
    }

    /// Paints one header into a scratch buffer with the title font `font`
    /// (None: the default one), so the first header painted with it does not
    /// load it: 400 logical px wide at the painter's scale.
    pub fn warm(&self, font: Option<&str>, text_scale: f64) {
        let scale = self.scale.max(1.0);
        let width = (400.0 * scale).round() as u16;
        let height = (f64::from(HEADER_HEIGHT) * scale).round() as u16;
        let stride = usize::from(width) * 4;
        let mut scratch = vec![0u8; stride * usize::from(height)];
        let st = HeaderState {
            title: "xwlbridge".into(),
            font: font.map(str::to_owned),
            text_scale,
            ..HeaderState::default()
        };
        self.paint(&mut scratch, width, height, stride, &st);
        // the measuring context's font options are another cache entry of
        // the face: a cold first show must not pay it either
        let _ = self.title_line(font.unwrap_or(DEFAULT_FONT), 96.0 * text_scale, &st.title);
    }

    fn open(yaru: bool, dark: bool) -> Result<Painter, String> {
        // SAFETY: the libraries are opened with RTLD_NODELETE, so they stay
        // mapped for the life of the process: GLib, pango and fontconfig are
        // not safe to unload (they leave thread-exit destructors and caches
        // that point into their code; on Ubuntu 24.04's pango 1.52 a thread
        // exiting after a Painter was dropped jumped into unmapped code).
        // Every use below goes through the function pointers resolved here.
        unsafe {
            let open = |name: &str| -> Result<libloading::Library, String> {
                libloading::os::unix::Library::open(
                    Some(name),
                    libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
                )
                .map(libloading::Library::from)
                .map_err(|e| format!("{name}: {e}"))
            };
            let cairo = open("libcairo.so.2")?;
            let pango = open("libpangocairo-1.0.so.0")?;
            let gobject = open("libgobject-2.0.so.0")?;
            Ok(Painter {
                metrics: Metrics::theme(yaru, dark),
                dark,
                yaru,
                scale: 1.0,
                image_surface_create_for_data: symbol(
                    &cairo,
                    "cairo_image_surface_create_for_data",
                )?,
                create: symbol(&cairo, "cairo_create")?,
                destroy: symbol(&cairo, "cairo_destroy")?,
                surface_destroy: symbol(&cairo, "cairo_surface_destroy")?,
                surface_flush: symbol(&cairo, "cairo_surface_flush")?,
                surface_mark_dirty: symbol(&cairo, "cairo_surface_mark_dirty")?,
                set_source_rgba: symbol(&cairo, "cairo_set_source_rgba")?,
                set_operator: symbol(&cairo, "cairo_set_operator")?,
                paint: symbol(&cairo, "cairo_paint")?,
                rectangle: symbol(&cairo, "cairo_rectangle")?,
                fill: symbol(&cairo, "cairo_fill")?,
                set_fill_rule: symbol(&cairo, "cairo_set_fill_rule")?,
                new_sub_path: symbol(&cairo, "cairo_new_sub_path")?,
                arc: symbol(&cairo, "cairo_arc")?,
                close_path: symbol(&cairo, "cairo_close_path")?,
                move_to: symbol(&cairo, "cairo_move_to")?,
                line_to: symbol(&cairo, "cairo_line_to")?,
                curve_to: symbol(&cairo, "cairo_curve_to")?,
                stroke: symbol(&cairo, "cairo_stroke")?,
                set_line_width: symbol(&cairo, "cairo_set_line_width")?,
                set_antialias: symbol(&cairo, "cairo_set_antialias")?,
                scale_ctx: symbol(&cairo, "cairo_scale")?,
                save: symbol(&cairo, "cairo_save")?,
                restore: symbol(&cairo, "cairo_restore")?,
                push_group: symbol(&cairo, "cairo_push_group")?,
                pop_group_to_source: symbol(&cairo, "cairo_pop_group_to_source")?,
                paint_with_alpha: symbol(&cairo, "cairo_paint_with_alpha")?,
                pango_create_layout: symbol(&pango, "pango_cairo_create_layout")?,
                layout_set_text: symbol(&pango, "pango_layout_set_text")?,
                layout_set_font_description: symbol(&pango, "pango_layout_set_font_description")?,
                layout_set_ellipsize: symbol(&pango, "pango_layout_set_ellipsize")?,
                layout_set_width: symbol(&pango, "pango_layout_set_width")?,
                layout_set_alignment: symbol(&pango, "pango_layout_set_alignment")?,
                layout_get_pixel_extents: symbol(&pango, "pango_layout_get_pixel_extents")?,
                pango_show_layout: symbol(&pango, "pango_cairo_show_layout")?,
                font_description_from_string: symbol(&pango, "pango_font_description_from_string")?,
                font_description_free: symbol(&pango, "pango_font_description_free")?,
                font_description_set_weight: symbol(&pango, "pango_font_description_set_weight")?,
                layout_set_single_paragraph_mode: symbol(
                    &pango,
                    "pango_layout_set_single_paragraph_mode",
                )?,
                layout_get_context: symbol(&pango, "pango_layout_get_context")?,
                layout_context_changed: symbol(&pango, "pango_layout_context_changed")?,
                context_set_font_options: symbol(&pango, "pango_cairo_context_set_font_options")?,
                context_set_resolution: symbol(&pango, "pango_cairo_context_set_resolution")?,
                image_surface_create: symbol(&cairo, "cairo_image_surface_create")?,
                font_options_create: symbol(&cairo, "cairo_font_options_create")?,
                font_options_destroy: symbol(&cairo, "cairo_font_options_destroy")?,
                font_options_set_hint_metrics: symbol(
                    &cairo,
                    "cairo_font_options_set_hint_metrics",
                )?,
                font_options_set_hint_style: symbol(&cairo, "cairo_font_options_set_hint_style")?,
                font_options_set_antialias: symbol(&cairo, "cairo_font_options_set_antialias")?,
                g_object_unref: symbol(&gobject, "g_object_unref")?,
                cairo,
                pango,
                gobject,
                #[cfg(test)]
                paints: std::cell::Cell::new(0),
                #[cfg(test)]
                groups: std::cell::Cell::new(0),
            })
        }
    }

    pub fn metrics(&self) -> Metrics {
        self.metrics
    }

    /// How many headers this painter painted (tests).
    #[cfg(test)]
    pub fn paints(&self) -> u32 {
        self.paints.get()
    }

    /// Sets the buffer scale (X pixels per logical pixel) used by [`Self::paint`].
    pub fn set_scale(&mut self, scale: f64) {
        self.scale = scale.max(1.0);
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// Follows the session's theme family and colour scheme: the metrics
    /// a header of that look is painted with without a lookup. Only the
    /// settings the `gnome` build watches say a new theme (`apply_settings`).
    #[cfg_attr(not(feature = "gnome"), allow(dead_code))]
    pub fn set_theme(&mut self, yaru: bool, dark: bool) {
        if (self.yaru, self.dark) != (yaru, dark) {
            (self.yaru, self.dark) = (yaru, dark);
            self.metrics = Metrics::theme(yaru, dark);
        }
    }

    /// Paints a header of `width`x`height` into `pixels` (ARGB8888,
    /// premultiplied, `stride` bytes per row), clearing the slice first so a
    /// repaint of the same state paints byte-identical pixels. `height` is
    /// normally [`HEADER_HEIGHT`].
    pub fn paint(
        &self,
        pixels: &mut [u8],
        width: u16,
        height: u16,
        stride: usize,
        st: &HeaderState,
    ) {
        #[cfg(test)]
        self.paints.set(self.paints.get() + 1);
        let scale = self.scale.max(1.0);
        // `width`/`height` are the buffer's physical (X) pixels; all drawing
        // below is in logical pixels, scaled up by the cairo transform.
        let (w, h) = (f64::from(width) / scale, f64::from(height) / scale);
        if w <= 0.0
            || h <= 0.0
            || stride < width as usize * 4
            || pixels.len() < stride * usize::from(height)
        {
            return;
        }
        // The buffers are reused (two per header), and the paint must not
        // read the previous one: the SOURCE fill replaces only what its path
        // covers, and the OVER strokes, buttons and text blend with what is
        // there, so partly covered pixels (the rounded top corners first)
        // drift toward opaque repaint after repaint. Cleared, a repaint of
        // the same state paints byte-identical pixels.
        pixels[..stride * usize::from(height)].fill(0);
        let m = if (st.yaru, st.dark) == (self.yaru, self.dark) {
            self.metrics
        } else {
            Metrics::theme(st.yaru, st.dark)
        };
        // SAFETY: all pointers are the cairo/pango entry points resolved in
        // `load`; `pixels` is the caller's mapped wl_shm buffer, at least
        // `stride * height` bytes (checked by the caller), and every cairo
        // object created here is destroyed below.
        unsafe {
            let surface = (self.image_surface_create_for_data)(
                pixels.as_mut_ptr(),
                CAIRO_FORMAT_ARGB32,
                c_int::from(width),
                c_int::from(height),
                stride as c_int,
            );
            if surface.is_null() {
                return;
            }
            let cr = (self.create)(surface);
            if cr.is_null() {
                (self.surface_destroy)(surface);
                return;
            }
            (self.scale_ctx)(cr, scale, scale);
            (self.set_antialias)(cr, 6); // CAIRO_ANTIALIAS_BEST

            // Rounded top corners — square where the window is tiled
            // against an edge there (a maximised window on every edge) — and
            // a square bottom (the header joins the content); outside the
            // radius is transparent.
            let r = m.radius.min(h / 2.0).min(w / 2.0);
            let square = |edges: u8| (st.tiles & edges != 0).then_some(0.0);
            let (tl, tr) = (
                square(TILE_LEFT | TILE_TOP).unwrap_or(r),
                square(TILE_RIGHT | TILE_TOP).unwrap_or(r),
            );
            (self.new_sub_path)(cr);
            // quarter circles as cubic Beziers (k = 4*(sqrt(2)-1)/3):
            // cairo_arc is avoided here because on some cairo builds the
            // arc's implicit line-to produced a notched right edge.
            const K: f64 = 0.552_284_749_830_793_4;
            (self.move_to)(cr, tl, 0.0);
            (self.line_to)(cr, w - tr, 0.0);
            (self.curve_to)(cr, w - tr + K * tr, 0.0, w, tr - K * tr, w, tr);
            (self.line_to)(cr, w, h);
            (self.line_to)(cr, 0.0, h);
            (self.line_to)(cr, 0.0, tl);
            (self.curve_to)(cr, 0.0, tl - K * tl, tl - K * tl, 0.0, tl, 0.0);
            (self.close_path)(cr);
            let bg = if st.active {
                m.bg_active
            } else {
                m.bg_backdrop
            };
            let fg = m.fg;
            (self.set_operator)(cr, CAIRO_OPERATOR_SOURCE);
            (self.set_source_rgba)(cr, bg[0], bg[1], bg[2], bg[3]);
            (self.fill)(cr);

            // The windowhandle: the controls and the title, drawn as one
            // group and composited at the backdrop opacity when the window
            // is not active (`filter: opacity(.5)`), so a glyph over its
            // circle fades as a whole, as GTK's filter does. An active
            // header has no filter: drawn straight onto the background, no
            // intermediate surface
            (self.set_operator)(cr, CAIRO_OPERATOR_OVER);
            let backdrop = !st.active;
            if backdrop {
                #[cfg(test)]
                self.groups.set(self.groups.get() + 1);
                (self.push_group)(cr);
            }
            let rects = button_rects(&m, w, st.height, &st.layout);
            for &(b, bx, by, bw, bh) in &rects {
                let hovered = st.hover == Some(b);
                let pressed = st.pressed == Some(b);
                // libadwaita's windowcontrols draw a 22 px circle always
                // (`currentColor 10%` of the foreground, whose own alpha
                // counts: 15 % on hover and 30 % when pressed), close as the
                // others (measured on R, header_buttons.py)
                let share = if pressed {
                    0.30
                } else if hovered {
                    0.15
                } else {
                    CIRCLE_ALPHA
                };
                let color = [fg[0], fg[1], fg[2], fg[3] * share];
                (self.set_source_rgba)(cr, color[0], color[1], color[2], color[3]);
                let (cx, cy) = (bx + bw / 2.0, by + bh / 2.0);
                (self.new_sub_path)(cr);
                (self.arc)(cr, cx, cy, m.button / 2.0, 0.0, 2.0 * std::f64::consts::PI);
                (self.fill)(cr);
                // the 16 px icon box at the control's origin + 7
                let inset = (m.control - m.icon) / 2.0;
                self.glyph(cr, b, (bx + inset, by + inset), st.maximized, fg);
            }

            // Title: GtkHeaderBar centres it in the *window* when it fits
            // there, else it moves it aside, into the band between the
            // left/right control groups (plus the CSS 6 px box margin and 12
            // px title padding), and ellipsizes it only when the band is too
            // narrow (`title_x`; measured on GNOME 50.1's own Xwayland: a
            // 240 px window's title ends 18 px before its controls).
            // (the groups by their side of the layout, not by where they lie:
            // in a narrow header the right group reaches past the middle)
            let pitch = m.control + m.spacing;
            let group = |n: usize| n as f64 * pitch - m.spacing;
            let left_group = match st.layout.left.len() {
                0 => 0.0,
                n => m.pad + group(n) + 6.0,
            };
            let right_group = match st.layout.right.len() {
                0 => w,
                n => w - m.pad - group(n),
            };
            let left_end = left_group + 12.0;
            let right_start = right_group - 6.0 - 12.0;
            // The system font from GNOME (`font-name`) at weight 700, at 96
            // x text-scaling-factor dpi, one line: the layout `title_line`
            // measures, so what is painted is the height that was measured
            let font = st.font.as_deref().unwrap_or(DEFAULT_FONT);
            let pl = (self.pango_create_layout)(cr);
            let desc = if pl.is_null() {
                std::ptr::null_mut()
            } else {
                self.title_layout(pl, font, 96.0 * st.text_scale, &st.title)
            };
            if !desc.is_null() && !pl.is_null() {
                let mut ink = PangoRectangle::default();
                let mut logical = PangoRectangle::default();
                // the title's natural width; one that does not fit the band
                // takes all of it from the left control group (or the
                // header's edge) on, ellipsized (R, a 150 px window: its
                // title's first letter and the ellipsis at the left edge)
                (self.layout_get_pixel_extents)(pl, &mut ink, &mut logical);
                let natural = f64::from(logical.width);
                let (tw, left_end) = if natural <= right_start - left_end {
                    (natural.max(1.0), left_end)
                } else {
                    ((right_start - left_group).max(1.0), left_group)
                };
                (self.layout_set_ellipsize)(pl, PANGO_ELLIPSIZE_END);
                (self.layout_set_width)(pl, (tw * PANGO_SCALE as f64) as c_int);
                (self.layout_set_alignment)(pl, PANGO_ALIGN_CENTER);
                (self.layout_get_pixel_extents)(pl, &mut ink, &mut logical);
                let _ = ink;
                // GtkLabel in the 30 px content box below the 3 px top
                // padding (`title_y`)
                let ty = f64::from(title_y(logical.height));
                (self.set_source_rgba)(cr, fg[0], fg[1], fg[2], fg[3]);
                (self.move_to)(cr, title_x(w, tw, left_end, right_start), ty);
                (self.pango_show_layout)(cr, pl);
            }
            if !pl.is_null() {
                (self.g_object_unref)(pl.cast::<c_void>());
            }
            if !desc.is_null() {
                (self.font_description_free)(desc);
            }
            if backdrop {
                (self.pop_group_to_source)(cr);
                (self.paint_with_alpha)(cr, BACKDROP_OPACITY);
            }

            // `headerbar { box-shadow: inset 0 -1px headerbar-shade }`
            let shade = m.shade;
            (self.set_source_rgba)(cr, shade[0], shade[1], shade[2], shade[3]);
            (self.rectangle)(cr, 0.0, h - 1.0, w, 1.0);
            (self.fill)(cr);
            // The window's outline (`window.csd { outline: 1px solid
            // rgb(255 255 255 / 7%); outline-offset: -1px }`, dark only),
            // on the header's top row and side columns, active and backdrop
            // alike; none on a tiled or maximised window (`outline: none`).
            if let (Some(e), 0) = (m.edge, st.tiles) {
                (self.set_source_rgba)(cr, e[0], e[1], e[2], e[3]);
                (self.set_line_width)(cr, 1.0);
                (self.new_sub_path)(cr);
                (self.move_to)(cr, 0.5, h);
                (self.line_to)(cr, 0.5, tl);
                (self.curve_to)(cr, 0.5, tl - K * tl, tl - K * tl, 0.5, tl, 0.5);
                (self.line_to)(cr, w - tr, 0.5);
                (self.curve_to)(cr, w - tr + K * tr, 0.5, w - 0.5, tr - K * tr, w - 0.5, tr);
                (self.line_to)(cr, w - 0.5, h);
                (self.stroke)(cr);
            }

            (self.surface_flush)(surface);
            (self.surface_mark_dirty)(surface);
            (self.destroy)(cr);
            (self.surface_destroy)(surface);
        }
    }

    /// Sets up `pl` as GNOME's own X11 frame lays its title out: GtkLabel in
    /// single-line mode (a newline or a tab adds no line), the description
    /// `desc` at weight 700 (its own weight word is replaced), at `dpi`
    /// (96 x text-scaling-factor), unhinted metrics, greyscale antialiasing
    /// and slight hinting (GTK 4's), the text `title`. Returns the font
    /// description, which the caller frees after the layout is used (null
    /// when `desc` is no description).
    unsafe fn title_layout(
        &self,
        pl: PangoLayout,
        desc: &str,
        dpi: f64,
        title: &str,
    ) -> PangoFontDescription {
        // SAFETY: `pl` is a live PangoLayout from pango_cairo_create_layout;
        // the font options are copied by pango and destroyed here; every
        // pointer is an entry point resolved in `open`
        unsafe {
            let ctx = (self.layout_get_context)(pl);
            let options = (self.font_options_create)();
            if !ctx.is_null() && !options.is_null() {
                (self.font_options_set_hint_metrics)(options, CAIRO_HINT_METRICS_OFF);
                (self.font_options_set_hint_style)(options, CAIRO_HINT_STYLE_SLIGHT);
                (self.font_options_set_antialias)(options, CAIRO_ANTIALIAS_GRAY);
                (self.context_set_font_options)(ctx, options);
                (self.context_set_resolution)(ctx, dpi.max(1.0));
                (self.layout_context_changed)(pl);
            }
            if !options.is_null() {
                (self.font_options_destroy)(options);
            }
            let desc = CString::new(desc).unwrap_or_default();
            let fd = (self.font_description_from_string)(desc.as_ptr());
            if fd.is_null() {
                return fd;
            }
            (self.font_description_set_weight)(fd, TITLE_WEIGHT);
            (self.layout_set_font_description)(pl, fd);
            (self.layout_set_single_paragraph_mode)(pl, 1);
            (self.layout_set_text)(
                pl,
                title.as_ptr().cast::<c_char>(),
                title.len().min(i32::MAX as usize) as c_int,
            );
            fd
        }
    }

    /// The height L of the title's line, logical pixels, as GNOME's own X11
    /// frame lays it out (`title_layout`: the system font `desc` at weight
    /// 700, at `dpi`, unhinted metrics, one line, `title` included): what
    /// [`header_height`] needs. Measured in its own context (a 1x1 image
    /// surface, identity matrix), never the S-scaled paint context, so the
    /// metrics do not depend on S. [`HEADER_HEIGHT`]'s line when the layout
    /// cannot be made.
    pub fn title_line(&self, desc: &str, dpi: f64, title: &str) -> i32 {
        #[cfg(test)]
        TITLE_LINES.with(|n| n.set(n.get() + 1));
        // SAFETY: every object created here is destroyed below; the entry
        // points are the ones resolved in `open`
        unsafe {
            let surface = (self.image_surface_create)(CAIRO_FORMAT_ARGB32, 1, 1);
            if surface.is_null() {
                return HEADER_HEIGHT - HEADER_PAD;
            }
            let cr = (self.create)(surface);
            let pl = if cr.is_null() {
                std::ptr::null_mut()
            } else {
                (self.pango_create_layout)(cr)
            };
            let mut line = HEADER_HEIGHT - HEADER_PAD;
            if !pl.is_null() {
                let fd = self.title_layout(pl, desc, dpi, title);
                if !fd.is_null() {
                    let mut ink = PangoRectangle::default();
                    let mut logical = PangoRectangle::default();
                    (self.layout_get_pixel_extents)(pl, &mut ink, &mut logical);
                    line = logical.height;
                    (self.font_description_free)(fd);
                }
                (self.g_object_unref)(pl.cast::<c_void>());
            }
            if !cr.is_null() {
                (self.destroy)(cr);
            }
            (self.surface_destroy)(surface);
            line
        }
    }

    /// One symbolic glyph in the 16 px icon box at `origin` (logical), as
    /// GNOME's X11 frame draws it (measured on GNOME 50.1; Yaru and Adwaita
    /// draw the same ones): minimise an 8x2 bar (rows 10-11, cols 4-11);
    /// maximise an 8x8 outline 2 px thick (rows/cols 4-11); restore
    /// (`maximized`) a 6x6 outline 2 px thick (rows/cols 5-10), whole
    /// logical pixels, so exact at S = 1 and exactly twice as large at S = 2;
    /// close an X filling rows/cols 4-11 whose arms are sqrt(2) px wide along
    /// the box's edges, antialiased (its pixels within a few levels of R's at
    /// S = 1, its mask R's at S = 2; at S = 1 its mask is the 8x8 bitmap
    /// `##....##`, `###..###`, `.######.`, `..####..` and back).
    unsafe fn glyph(
        &self,
        cr: Cairo,
        b: Button,
        origin: (f64, f64),
        maximized: bool,
        color: [f64; 4],
    ) {
        // the close X's outline (icon px): arms sqrt(2) wide along the box's
        // edges, meeting at (8, 8)
        const A: f64 = std::f64::consts::SQRT_2;
        const CLOSE: [(f64, f64); 16] = [
            (4.0, 4.0),
            (4.0 + A, 4.0),
            (8.0, 8.0 - A),
            (12.0 - A, 4.0),
            (12.0, 4.0),
            (12.0, 4.0 + A),
            (8.0 + A, 8.0),
            (12.0, 12.0 - A),
            (12.0, 12.0),
            (12.0 - A, 12.0),
            (8.0, 8.0 + A),
            (4.0 + A, 12.0),
            (4.0, 12.0),
            (4.0, 12.0 - A),
            (8.0 - A, 8.0),
            (4.0, 4.0 + A),
        ];
        let (ox, oy) = origin;
        unsafe {
            let rect = |x: f64, y: f64, w: f64, h: f64| (self.rectangle)(cr, ox + x, oy + y, w, h);
            (self.set_source_rgba)(cr, color[0], color[1], color[2], color[3]);
            (self.new_sub_path)(cr);
            match b {
                Button::Close => {
                    (self.set_fill_rule)(cr, 0); // CAIRO_FILL_RULE_WINDING
                    (self.move_to)(cr, ox + CLOSE[0].0, oy + CLOSE[0].1);
                    for (x, y) in &CLOSE[1..] {
                        (self.line_to)(cr, ox + x, oy + y);
                    }
                    (self.close_path)(cr);
                }
                Button::Minimize => {
                    (self.set_fill_rule)(cr, 0);
                    rect(4.0, 10.0, 8.0, 2.0);
                }
                Button::Maximize if maximized => {
                    (self.set_fill_rule)(cr, CAIRO_FILL_RULE_EVEN_ODD);
                    rect(5.0, 5.0, 6.0, 6.0);
                    rect(7.0, 7.0, 2.0, 2.0);
                }
                Button::Maximize => {
                    (self.set_fill_rule)(cr, CAIRO_FILL_RULE_EVEN_ODD);
                    rect(4.0, 4.0, 8.0, 8.0);
                    rect(6.0, 6.0, 4.0, 4.0);
                }
                Button::Spacer => {}
            }
            (self.fill)(cr);
            (self.set_fill_rule)(cr, 0);
        }
    }

    /// The library versions, for the doctor.
    pub fn versions(&self) -> (String, String) {
        // SAFETY: both libraries stay open for `self`'s life.
        unsafe {
            let cairo = self
                .cairo
                .get::<unsafe extern "C" fn() -> c_int>(b"cairo_version\0")
                .map(|f| *f)
                .ok()
                .map(|f| {
                    let v = f();
                    format!("{}.{}.{}", v / 10000, (v / 100) % 100, v % 100)
                })
                .unwrap_or_else(|| "?".into());
            let pango = self
                .pango
                .get::<unsafe extern "C" fn() -> c_int>(b"pango_version\0")
                .map(|f| *f)
                .ok()
                .map(|f| {
                    let v = f();
                    format!("{}.{}.{}", v / 10000, (v / 100) % 100, v % 100)
                })
                .unwrap_or_else(|| "?".into());
            (cairo, pango)
        }
    }
}

// Silence "field is never read": the libraries are held to keep the symbols
// valid (dropping them would unmap the code the function pointers point at).
const _: fn() = || {
    fn assert_fields(p: &Painter) {
        let _ = &p.pango;
        let _ = &p.gobject;
        let _ = &p.set_operator;
        let _ = &p.set_antialias;
        let _ = &p.save;
        let _ = &p.restore;
        let _ = &p.paint;
        let _ = &p.set_line_width;
    }
    let _ = assert_fields;
};

/// Rearranges a freshly read X pixmap (packed rows of `content` width) at
/// `base` in a surface buffer whose rows are `surface_w` wide: moves each row
/// to the surface stride (bottom-up, the destination is longer), clears the
/// transparent margins and, for a depth-24 client, makes the content opaque
/// for ARGB32. A window's bounding shape (`mask`) keeps only the pixels it
/// covers, with everything else exactly transparent. The parent buffer's
/// header band is above `base` and is left alone on purpose: it belongs to
/// the header's own surface.
#[allow(clippy::too_many_arguments)]
pub fn arrange_content(
    buf: &mut [u8],
    base: usize,
    surface_w: u16,
    content: (u16, u16),
    left: u16,
    opaque: bool,
    mask: Option<&shape::Region>,
    radius: (f64, f64),
) {
    let sw = surface_w as usize;
    let cw = content.0 as usize;
    let ch = content.1 as usize;
    let m = left as usize;
    let sstride = sw * 4;
    let cstride = cw * 4;
    if cw == 0 || ch == 0 || sstride < cstride || base + ch * cstride > buf.len() {
        return;
    }
    for r in (0..ch).rev() {
        let from = base + r * cstride;
        let to = base + r * sstride;
        if to + cstride > buf.len() {
            continue;
        }
        buf.copy_within(from..from + cstride, to);
    }
    for r in 0..ch {
        // `base` is the content's first row at its x offset; the surface row
        // starts `left` pixels before it
        let row = base + r * sstride - m * 4;
        if row + sstride > buf.len() {
            break;
        }
        for b in &mut buf[row..row + m * 4] {
            *b = 0;
        }
        for b in &mut buf[row + (m + cw) * 4..row + sstride] {
            *b = 0;
        }
        if opaque {
            for px in 0..cw {
                buf[row + (m + px) * 4 + 3] = 0xff;
            }
        }
        if let Some(region) = mask {
            let spans = region
                .rows()
                .get(r)
                .map_or(&[][..], |spans| spans.as_slice());
            shape::mask_row(buf, row + m * 4, 0, cw as i32, spans, opaque);
        }
    }
    round_bottom(
        &mut buf[base - m * 4..],
        content.0,
        content.1,
        sstride,
        (m, 0),
        radius,
    );
}

/// The 8-bit coverage a rounded corner's linear ramp `c` becomes in the A8
/// mask, so the CPU path multiplies by exactly what RENDER's mask holds.
pub fn mask_coverage(c: f64) -> u8 {
    (c * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Multiplies one premultiplied byte by an A8 mask value exactly as pixman
/// does in a RENDER Composite: `t = b*m + 128; (t + (t >> 8)) >> 8`.
pub fn multiply_mask(b: u8, m: u8) -> u8 {
    let t = u32::from(b) * u32::from(m) + 128;
    ((t + (t >> 8)) >> 8) as u8
}

/// Rounds the bottom corners of the content buffer (the window's own bottom
/// corners, as an Adwaita window has them — square where the window is tiled
/// against the floor or a side) with the shape's pixel coverage:
/// a pixel outside the rounded rectangle is fully transparent and one it
/// partly covers is scaled down on *all four* bytes. The buffer is
/// premultiplied ARGB8888, so alpha and colour go together — cutting the
/// alpha alone (0.3.x) left the client's colour at full strength over
/// nothing, which the compositor added to the wallpaper as coloured corners,
/// and the cut was binary (jagged). `pixels` is the content region, `origin`
/// its offset in the surface buffer and `stride` the surface stride.
/// `radius` is `(bottom left, bottom right)`.
pub fn round_bottom(
    pixels: &mut [u8],
    width: u16,
    height: u16,
    stride: usize,
    origin: (usize, usize),
    radius: (f64, f64),
) {
    let (w, h) = (width as usize, height as usize);
    let (bl, br) = (radius.0.max(0.0), radius.1.max(0.0));
    let r = bl.max(br) as usize;
    if r == 0 || w < bl as usize + br as usize || h < r || stride < w * 4 {
        return;
    }
    // one corner pixel: its coverage of the rounded shape (the signed
    // distance the shadow uses, negative inside) as a linear ramp over the
    // pixel, then all four bytes scaled by it
    let cover = |pixels: &mut [u8], x: usize, y: usize| {
        let d = rounded_sdf_corners(
            x as f64 + 0.5,
            y as f64 + 0.5,
            w as f64,
            h as f64,
            (0.0, 0.0, bl, br),
        );
        let c = (0.5 - d).clamp(0.0, 1.0);
        if c >= 1.0 {
            return;
        }
        let m = mask_coverage(c);
        let px = (origin.1 + y) * stride + (origin.0 + x) * 4;
        if px + 4 > pixels.len() {
            return;
        }
        for b in &mut pixels[px..px + 4] {
            *b = multiply_mask(*b, m);
        }
    };
    for y in h - r..h {
        for x in 0..r.min(w) {
            cover(pixels, x, y);
        }
        for x in w.saturating_sub(r)..w {
            cover(pixels, x, y);
        }
    }
}

/// The debug invariant of every ARGB8888 buffer the bridge composes itself
/// (the masked content, the header, the shadow, the letterbox, the cursor):
/// wl_shm ARGB8888 is *premultiplied* — each of r, g, b is at most the alpha
/// (the bytes are b, g, r, a). A straight-alpha byte is what the compositor
/// adds to the wallpaper as a colour of its own. Release builds skip the
/// scan.
pub fn debug_assert_premultiplied(pixels: &[u8]) {
    if !cfg!(debug_assertions) {
        return;
    }
    for (i, px) in pixels.chunks_exact(4).enumerate() {
        let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
        debug_assert!(
            r <= a && g <= a && b <= a,
            "pixel {i} not premultiplied: r {r}, g {g}, b {b} over a {a}"
        );
    }
}

// ------------------------------------------------------------- drop shadow

/// Space reserved around the window geometry for the client-side drop shadow,
/// in logical pixels.  GTK's extents for `0 3px 9px 1px` at scale 1 are 15 px
/// sideways and 18 px down (GSK's triple-box blur); 20 covers both and is one
/// value for active and backdrop, so a focus change never reallocates.
pub const SHADOW_PAD: i32 = 26;

/// One rendered drop shadow.  The CSS values are GTK's `window.csd`
/// (`0 3px 9px 1px rgba(0,0,0,.5)` and the backdrop
/// `0 2px 6px 2px rgba(0,0,0,.2)`); `sigma` is the Gaussian fitted to the
/// field a native libadwaita window actually renders on GNOME 50.1 (the
/// measured field is symmetric top/bottom, see the report).  The 1 px ring is
/// the CSS `0 0 0 1px` shadow.
#[derive(Clone, Copy, Debug)]
pub struct ShadowSpec {
    /// CSS blur radius (the fitted `sigma` is what is rendered; kept so the
    /// table reads as GTK's CSS).
    #[allow(dead_code)]
    pub blur: f64,
    /// Opacity of the blurred layer at the window edge.
    pub alpha: f64,
    /// The crisp 1 px ring just outside the window shape.
    pub ring: f64,
    pub sigma: f64,
}

/// The measured active/backdrop shadow of GNOME 50.1's libadwaita window.
pub fn shadow_spec(active: bool) -> ShadowSpec {
    if active {
        ShadowSpec {
            blur: 9.0,
            alpha: 0.39,
            ring: 0.23,
            sigma: 6.0,
        }
    } else {
        ShadowSpec {
            blur: 6.0,
            alpha: 0.22,
            ring: 0.18,
            sigma: 4.5,
        }
    }
}

/// `erfc` (A&S 7.1.26, |error| < 1.5e-7): the Gaussian-blurred edge profile.
fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * z);
    let y = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let y = y * (-z * z).exp();
    if x >= 0.0 { y } else { 2.0 - y }
}

/// libadwaita's `box-shadow` layers of a frame window (`window.csd` and its
/// `:backdrop`, libadwaita 1.9's gtk.css), none of which has an offset: blur
/// radius and spread in logical px, and the black's opacity. Its last layer
/// is the crisp ring, [`CSS_RING`].
fn css_shadow(active: bool) -> &'static [(f64, f64, f64)] {
    if active {
        &[(14.0, 5.0, 0.15), (5.0, 2.0, 0.10)]
    } else {
        &[(10.0, 5.0, 0.08)]
    }
}

/// `0 0 0 1px RGB(0 0 0/5%)`, focused or not.
const CSS_RING: f64 = 0.05;

/// The shadow's opacity (0..1) `d` buffer pixels outside the window shape,
/// `s` buffer pixels to a logical one. At 1 it is [`shadow_spec`]'s fit. Above
/// that it is the field of the stylesheet itself (a CSS blur radius is two
/// sigmas), all of it in logical px: the ring, the blur and the spread are `s`
/// times as wide, as on GNOME's own X11 frame at that scale, whose measured
/// field it is within one level of 255 along the edges.
fn shadow_opacity(active: bool, s: f64, d: f64) -> f64 {
    // a crisp band one logical px wide just outside the shape (the CSS
    // `0 0 0 1px` ring): full at its last pixel, gone by the next
    let ring = (s + 0.5 - d).clamp(0.0, 1.0);
    let clear = if s > 1.0 {
        css_shadow(active)
            .iter()
            .map(|(blur, spread, alpha)| {
                let sigma = blur / 2.0 * s;
                1.0 - alpha * 0.5 * erfc((d - spread * s) / (sigma * std::f64::consts::SQRT_2))
            })
            .fold(1.0 - CSS_RING * ring, |clear, layer| clear * layer)
    } else {
        let spec = shadow_spec(active);
        // the measured blurred field starts just outside that ring
        let blur = if d >= 1.0 {
            spec.alpha * 0.5 * erfc(d / (spec.sigma * std::f64::consts::SQRT_2))
        } else {
            0.0
        };
        (1.0 - spec.ring * ring) * (1.0 - blur)
    };
    1.0 - clear
}

/// How far (buffer pixels) outside the window shape the shadow is painted:
/// what is left beyond it is no level of 255.
fn shadow_reach(active: bool, s: f64) -> f64 {
    if s > 1.0 {
        f64::from(SHADOW_PAD) * s
    } else {
        4.0 * shadow_spec(active).sigma + 2.0
    }
}

/// Signed distance to a `w`x`h` rounded rectangle of radius `r` whose top
/// left is (0,0); negative inside.  Used for the window shape and its shadow.
pub fn rounded_sdf(x: f64, y: f64, w: f64, h: f64, r: f64) -> f64 {
    let r = r.min(w / 2.0).min(h / 2.0);
    let qx = (x - w / 2.0).abs() - (w / 2.0 - r);
    let qy = (y - h / 2.0).abs() - (h / 2.0 - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Signed distance to a `w`x`h` rectangle whose top left is (0,0) with
/// per-corner radii `(top left, top right, bottom left, bottom right)` —
/// a corner the window is tiled against has 0, so the shadow hugs its
/// square flush edge.
pub fn rounded_sdf_corners(x: f64, y: f64, w: f64, h: f64, r: (f64, f64, f64, f64)) -> f64 {
    let rad = match (x >= w / 2.0, y >= h / 2.0) {
        (false, false) => r.0,
        (true, false) => r.1,
        (false, true) => r.2,
        (true, true) => r.3,
    };
    rounded_sdf(x, y, w, h, rad)
}

/// Paints the window's drop shadow into an ARGB8888 buffer of
/// `width`x`height`: the *visible* rectangle (`geom`'s insets name where it
/// sits inside the surface box, so a tiled edge with no margin gets its
/// shadow right against the content) is inset by [`SHADOW_PAD`] on every
/// side, and the shadow lives outside its rounded shape (the visible corner
/// cuts show it; corners touching a tiled edge are square).  The buffer is
/// transparent inside the window: the parent surface covers it there.
/// Painted once per size, focus or scheme change, never per client frame.
pub fn paint_shadow(
    pixels: &mut [u8],
    width: u16,
    height: u16,
    stride: usize,
    active: bool,
    geom: FrameGeom,
    radius: f64,
) {
    let _ = paint_shadow_at(pixels, width, height, stride, active, geom, radius, 1);
}

/// Paints the drop shadow in X pixels at scale `S`: the buffer is the logical
/// shadow box times S and `geom`/`radius` are in X pixels, so its ring is
/// crisp under a logical viewport destination (no 1x stretch), and the field
/// is S times as many pixels wide ([`shadow_opacity`]).
#[allow(clippy::too_many_arguments)]
pub fn paint_shadow_scaled(
    pixels: &mut [u8],
    width: u16,
    height: u16,
    stride: usize,
    active: bool,
    geom: FrameGeom,
    radius: f64,
    scale: u32,
) {
    let _ = paint_shadow_at(pixels, width, height, stride, active, geom, radius, scale);
}

/// [`paint_shadow_scaled`]: how many pixels it worked the field out for.
#[allow(clippy::too_many_arguments)]
fn paint_shadow_at(
    pixels: &mut [u8],
    width: u16,
    height: u16,
    stride: usize,
    active: bool,
    geom: FrameGeom,
    radius: f64,
    scale: u32,
) -> usize {
    let (bw, bh) = (width as usize, height as usize);
    if bw == 0 || bh == 0 || stride < bw * 4 || pixels.len() < stride * bh {
        return 0;
    }
    let scale = f64::from(scale.max(1));
    let pad = f64::from(SHADOW_PAD) * scale;
    let l = f64::from(geom.left.max(0));
    let t = f64::from(geom.top.max(0));
    let r = f64::from(geom.right.max(0));
    let b = f64::from(geom.bottom.max(0));
    let (ww, wh) = (bw as f64 - 2.0 * pad - l - r, bh as f64 - 2.0 * pad - t - b);
    if ww <= 1.0 || wh <= 1.0 {
        return 0;
    }
    let radii = geom.corner_radii(radius);
    let cut = shadow_reach(active, scale);
    pixels[..stride * bh].fill(0);
    // The shape's box in buffer pixels; the shadow only reaches `cut` past
    // it.  Rows above and below the box need the whole width (rounded
    // corners spread the field sideways); rows beside it need just the two
    // vertical bands, widened by the largest corner radius for the corner
    // cuts inside the box.  The interior is transparent and stays zero.
    let (x0, y0) = (pad + l, pad + t);
    let (x1, y1) = (x0 + ww, y0 + wh);
    let rmax = radii.0.max(radii.1).max(radii.2).max(radii.3);
    let xs = (x0 - cut).floor().max(0.0) as usize;
    let xe = ((x1 + cut).ceil() as usize).min(bw);
    let ys = (y0 - cut).floor().max(0.0) as usize;
    let ye = ((y1 + cut).ceil() as usize).min(bh);
    let left_end = ((x0 + rmax).ceil() as usize).min(xe);
    let right_start = ((x1 - rmax).floor().max(0.0) as usize).clamp(left_end, xe);
    // Between the corners an edge is straight and the distance to it is one
    // value: per row above and below the box, and per column beside it, where
    // every row is the first one again.
    let sides = ((y0 + rmax).ceil() as usize)..((y1 - rmax).floor().max(0.0) as usize);
    let mut evaluated = 0;
    // the parent covers the window; only the outside is ours
    let mut opacity = |x: usize, y: usize| -> u8 {
        evaluated += 1;
        let (px, py) = (x as f64 + 0.5 - x0, y as f64 + 0.5 - y0);
        let d = rounded_sdf_corners(px, py, ww, wh, radii);
        if d <= 0.0 || d > cut {
            return 0;
        }
        (shadow_opacity(active, scale, d) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    for y in ys..ye {
        let row = y * stride;
        if y > sides.start && sides.contains(&y) {
            let first = sides.start * stride;
            for (start, end) in [(xs, left_end), (right_start, xe)] {
                pixels.copy_within(first + start * 4..first + end * 4, row + start * 4);
            }
            continue;
        }
        // (black: the alpha is all there is to write)
        for x in (xs..left_end).chain(right_start..xe) {
            pixels[row + x * 4 + 3] = opacity(x, y);
        }
        let py = y as f64 + 0.5 - y0;
        if (py < 0.0 || py >= wh) && left_end < right_start {
            let edge = [0, 0, 0, opacity(left_end, y)];
            for px in pixels[row + left_end * 4..row + right_start * 4].chunks_exact_mut(4) {
                px.copy_from_slice(&edge);
            }
        }
    }
    evaluated
}

/// The shadow band's outer size for a surface box.
pub fn shadow_size(surface: (u16, u16)) -> (u16, u16) {
    let p = SHADOW_PAD.max(0) as u32;
    (
        (u32::from(surface.0) + 2 * p).min(u32::from(u16::MAX)) as u16,
        (u32::from(surface.1) + 2 * p).min(u32::from(u16::MAX)) as u16,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_geom_round_trip() {
        for &(w, h) in &[(1u16, 1u16), (640, 480), (1920, 1080), (16384, 4000)] {
            for g in [
                FrameGeom::NONE,
                FrameGeom::ADWAITA,
                FrameGeom::framed(HEADER_HEIGHT, TILE_LEFT),
                FrameGeom::framed(HEADER_HEIGHT, TILE_RIGHT),
                FrameGeom::framed(HEADER_HEIGHT, TILE_TOP),
                FrameGeom::framed(HEADER_HEIGHT, TILE_BOTTOM),
                FrameGeom::framed(HEADER_HEIGHT, TILE_LEFT | TILE_TOP | TILE_BOTTOM),
                FrameGeom::framed(
                    HEADER_HEIGHT,
                    TILE_LEFT | TILE_RIGHT | TILE_TOP | TILE_BOTTOM,
                ),
            ] {
                let (sw, sh) = g.surface_size((w, h));
                let (ox, oy) = g.content_origin();
                // the surface box is the visible frame plus a margin on all
                // four sides
                assert_eq!(
                    (
                        i32::from(sw) - g.left.max(0) - g.right.max(0),
                        i32::from(sh) - g.top.max(0) - g.header.max(0) - g.bottom.max(0)
                    ),
                    (i32::from(w), i32::from(h)),
                    "{g:?} {w}x{h}"
                );
                // the visible frame excludes the margins (and, for a framed
                // window, has the header on top); it starts at the frame
                // origin, the content a header below it
                let (vw, vh) = g.window_size((w, h));
                assert_eq!(i32::from(vw), i32::from(w), "{g:?} {w}x{h}");
                assert_eq!(
                    i32::from(vh),
                    i32::from(h) + g.header.max(0),
                    "{g:?} {w}x{h}"
                );
                assert_eq!(g.frame_origin(), (g.left.max(0), g.top.max(0)));
                assert_eq!((ox, oy - g.header.max(0)), g.frame_origin());
                // the content <-> visible frame conversion does not see the
                // margins
                let (wx, wy, ww, wh) = g.window_rect(0, 0, i32::from(w), i32::from(h));
                assert_eq!((wx, wy), (0, -g.header.max(0)));
                assert_eq!((ww, wh), (i32::from(vw), i32::from(vh)));
                let (cx, cy, cw, ch) = g.window_content_rect(wx, wy, ww, wh);
                assert_eq!((cx, cy), (0, 0));
                assert_eq!((cw, ch), (i32::from(w), i32::from(h)));
            }
        }
    }

    /// v_tiledcsd: a client's own shadow is in its content and not in its
    /// visible frame, and nothing of the bridge's is around either.
    #[test]
    fn a_clients_own_shadow_lies_outside_its_frame() {
        let f = FrameGeom::client_side([26, 26, 23, 29]);
        assert!(f.has_shadow() && !f.is_framed());
        assert!(!FrameGeom::client_side([0; 4]).has_shadow());
        assert_eq!(FrameGeom::client_side([0; 4]), FrameGeom::NONE);
        assert_eq!(f.surface_size((452, 398)), (452, 398));
        assert_eq!(f.window_size((452, 398)), (400, 346));
        assert_eq!(f.window_size((20, 20)), (0, 0));
        assert_eq!(f.content_origin(), (0, 0));
        assert_eq!(f.frame_origin(), (26, 23));
        // R: the X window of a frame at 440,203
        assert_eq!(f.window_rect(414, 180, 452, 398), (440, 203, 400, 346));
        assert_eq!(
            f.window_content_rect(440, 203, 400, 346),
            (414, 180, 452, 398)
        );
    }

    #[test]
    fn tiling_drops_the_margin_and_squares_the_tiled_corners() {
        let m = Metrics::theme(true, false).radius;
        let g = FrameGeom::framed(HEADER_HEIGHT, TILE_LEFT | TILE_BOTTOM);
        // the tiled edges have no margin, the others keep the Adwaita one
        assert_eq!(g.left, 0);
        assert_eq!(g.bottom, 0);
        assert_eq!(g.right, RESIZE_MARGIN);
        assert_eq!(g.top, RESIZE_MARGIN);
        assert_eq!(g.header, HEADER_HEIGHT);
        // the corners touching a tiled edge are square (top left the left
        // edge; the bottom ones are square in any case, v_sqbottom)
        assert_eq!(g.corner_radii(m), (0.0, m, 0.0, 0.0));
        // and the hit test: no resize edge on the tiled side, content flush
        let top = f64::from(RESIZE_MARGIN + HEADER_HEIGHT);
        assert_eq!(
            g.hit((0.0, top + 60.0), (100, 100)),
            Hit::Content,
            "tiled west"
        );
        assert_eq!(
            g.hit((50.0, top + 99.5), (100, 100)),
            Hit::Content,
            "tiled south"
        );
        // the zones left: north (untiled) and east; a corner that would move
        // a tiled edge (GTK's edge constraints) is none: R's frame takes the
        // press and does nothing
        assert_eq!(g.hit((50.5, 5.5), (100, 100)), Hit::Edge(Edge::North));
        assert_eq!(
            g.hit((105.5, top + 40.5), (100, 100)),
            Hit::Edge(Edge::East)
        );
        assert_eq!(
            g.hit((5.5, 5.5), (100, 100)),
            Hit::Border,
            "NW would move the tiled left edge"
        );
        assert_eq!(
            g.hit((105.5, top + 95.5), (100, 100)),
            Hit::Border,
            "SE would move the tiled bottom"
        );
        assert_eq!(g.hit((105.5, 5.5), (100, 100)), Hit::Edge(Edge::NorthEast));
        // tiled on top: no margin above the header, no north zone
        let t = FrameGeom::framed(HEADER_HEIGHT, TILE_TOP);
        assert_eq!((t.top, t.frame_origin()), (0, (RESIZE_MARGIN, 0)));
        assert_eq!(t.content_origin(), (RESIZE_MARGIN, HEADER_HEIGHT));
        assert_eq!(
            t.hit((60.5, 0.5), (100, 100)),
            Hit::Border,
            "the header's dead top row"
        );
        assert_eq!(t.hit((60.5, 10.5), (100, 100)), Hit::Title);
        // the untiled frame keeps its rounded TOP corners and its margins;
        // its bottom corners are square, as GNOME's own X11 frame has them
        // (v_sqbottom: R's bottom-corner cut is 0 px at S=1 and S=2)
        let u = FrameGeom::ADWAITA;
        assert_eq!(u.corner_radii(m), (m, m, 0.0, 0.0));
    }

    #[test]
    fn the_shadow_starts_at_the_visible_edge_not_the_surface_box() {
        // the surface box carries invisible resize margins on all four sides;
        // the shadow must wrap the *visible* rectangle (the header's top edge
        // included), so there is no transparent gap between the frame's edge
        // and the shadow's ring, and no shadow inside it
        let content = (120u16, 80u16);
        let g = FrameGeom::ADWAITA;
        let (sw, sh) = g.surface_size(content);
        let (bw, bh) = shadow_size((sw, sh));
        let stride = usize::from(bw) * 4;
        let mut px = vec![0u8; stride * usize::from(bh)];
        paint_shadow(&mut px, bw, bh, stride, true, g, 15.0);
        let pad = SHADOW_PAD as usize;
        let (fx, fy) = g.frame_origin();
        let (ww, wh) = g.window_size(content);
        // the visible rect in shadow-buffer pixels: the frame origin + SHADOW_PAD
        let vx = pad + usize::try_from(fx).unwrap();
        let vy = pad + usize::try_from(fy).unwrap();
        let (cw, ch) = (usize::from(ww), usize::from(wh));
        let (vr, vb) = (vx + cw, vy + ch);
        // just inside each edge is covered by the parent: transparent (the
        // straight part of each edge, not the rounded corners)
        for (x, y) in [
            (vx, vy + ch / 2),
            (vr - 1, vy + ch / 2),
            (vx + cw / 2, vb - 1),
            (vx + cw / 2, vy),
        ] {
            assert_eq!(
                shadow_alpha(&px, stride, x, y),
                0,
                "({x},{y}) inside the window"
            );
        }
        // just outside the left, right, bottom and top edge: the ring
        for (x, y) in [
            (vx - 1, vy + ch / 2),
            (vr, vy + ch / 2),
            (vx + cw / 2, vb),
            (vx + cw / 2, vy - 1),
        ] {
            let a = shadow_alpha(&px, stride, x, y);
            assert!(a > 0, "no shadow at ({x},{y}): the ring has a gap");
        }
    }

    /// R's X11 frame casts its CSS `box-shadow` around a shape rounded on
    /// top only (libadwaita's `window.csd.ssd-frame`; v_sqbottom measured R's
    /// bottom-corner cut as 0 px at S=1 and S=2): inside the square bottom
    /// corner there is no shadow at all (the parent covers it), the diagonal
    /// outside it carries the crisp ring a square corner gives, and the top
    /// corner keeps its arc (nothing there).  Mutation: give
    /// [`FrameGeom::corner_radii`] back its bottom radius and the two
    /// `== 0` and the diagonal-ring assertions fail (the arc carves the
    /// corner and moves the ring ~5 px inward).
    #[test]
    fn the_shadow_follows_the_square_bottom_corners_of_rs_frame() {
        let content = (120u16, 80u16);
        let g = FrameGeom::ADWAITA;
        let r = Metrics::theme(true, false).radius;
        let (sw, sh) = g.surface_size(content);
        let (bw, bh) = shadow_size((sw, sh));
        let stride = usize::from(bw) * 4;
        let mut px = vec![0u8; stride * usize::from(bh)];
        paint_shadow(&mut px, bw, bh, stride, true, g, r);
        let (fx, fy) = g.frame_origin();
        let (ww, wh) = g.window_size(content);
        // the visible rect in shadow-buffer pixels (the shape's box)
        let (x0, y0) = (SHADOW_PAD + fx, SHADOW_PAD + fy);
        let (x0, y0) = (usize::try_from(x0).unwrap(), usize::try_from(y0).unwrap());
        let (ww, wh) = (usize::from(ww), usize::from(wh));
        let rr = r as usize; // the top radius, 15
        // bottom left: inside the corner square, 4 px from both edges - the
        // shape covers it, so the buffer is transparent there
        assert_eq!(
            shadow_alpha(&px, stride, x0 + rr / 4, y0 + wh - 1 - rr / 4),
            0,
            "no shadow inside the square bottom-left corner"
        );
        // bottom right, the same
        assert_eq!(
            shadow_alpha(&px, stride, x0 + ww - 1 - rr / 4, y0 + wh - 1 - rr / 4),
            0,
            "no shadow inside the square bottom-right corner"
        );
        // the diagonal outside the bottom-left corner pixel: a square corner
        // carries the crisp ring right to its corner (an arc of r 15 leaves
        // 12 there, d 6.9; the square corner 47)
        let diag = shadow_alpha(&px, stride, x0 - 1, y0 + wh);
        assert!(diag > 20, "the ring must reach the square corner: {diag}");
        // and the top keeps its arc: inside the corner square below/left of
        // where the arc runs is shadow, and the diagonal outside the TOP
        // corner is not ringed (the arc rounds it away from it)
        assert!(
            shadow_alpha(&px, stride, x0 + rr / 4, y0 + rr / 4) > 0,
            "the top corner keeps its rounding"
        );
        let top_diag = shadow_alpha(&px, stride, x0 - 1, y0 - 1);
        assert!(
            top_diag < diag,
            "the bottom corner carries more shadow than the round top's: {top_diag} vs {diag}"
        );
    }

    #[test]
    fn unframed_is_p123() {
        let g = FrameGeom::NONE;
        assert_eq!(g.surface_size((100, 50)), (100, 50));
        assert_eq!(g.content_origin(), (0, 0));
        assert_eq!(g.frame_origin(), (0, 0));
        assert_eq!(g.hit((99.9, 49.9), (100, 50)), Hit::Content);
        assert_eq!(g.hit((0.0, 0.0), (100, 50)), Hit::Content);
        assert_eq!(g.hit((100.0, 10.0), (100, 50)), Hit::Outside);
    }

    /// R's zones as measured (contrib/gnome-shell/tests/README-margins.md,
    /// table f: GNOME 50.1's own Xwayland frames the X window with
    /// mutter-x11-frames, a GTK 4 window), at every point of the table, at a
    /// pixel's corner (an exact integer) and at its centre (+0.5): the frame
    /// is 320 wide and a 37 px header (`HEADER_HEIGHT`, a GNOME session's
    /// libadwaita frame) plus 220 tall here (table f's R had a 39 px header,
    /// GTK's own theme; the points are relative to the frame's edges, the
    /// header's points to the header's top and left edge).
    #[test]
    fn hit_is_rs_measured_zones() {
        use Edge::*;
        let g = FrameGeom::ADWAITA;
        let content = (320u16, 220u16);
        let (w, h) = (320, 220 + HEADER_HEIGHT);
        let m = RESIZE_MARGIN;
        assert_eq!(m, 12, "R's zone depth on every side");
        let (mx, my) = (w / 2, h / 2);
        for frac in [0.0, 0.5] {
            // a frame-relative pixel (0,0 = the frame's top-left pixel)
            let hit =
                |x: i32, y: i32| g.hit((f64::from(m + x) + frac, f64::from(m + y) + frac), content);
            let at = |x: i32, y: i32| format!("{x},{y} +{frac}");
            // left and top: the zone is the 12 pixels outside the frame
            for d in 1..=12 {
                assert_eq!(hit(-d, my), Hit::Edge(West), "L+{d} {}", at(-d, my));
                assert_eq!(hit(mx, -d), Hit::Edge(North), "T+{d} {}", at(mx, -d));
            }
            // right and bottom: the first pixel outside takes the press and
            // does nothing (GTK's x > width), the zone is the 11 beyond
            assert_eq!(hit(w, my), Hit::Border, "R+1");
            assert_eq!(hit(mx, h), Hit::Border, "B+1");
            assert_eq!(hit(w, h), Hit::Border, "SE.D+1");
            for d in 2..=12 {
                assert_eq!(hit(w - 1 + d, my), Hit::Edge(East), "R+{d}");
                assert_eq!(hit(mx, h - 1 + d), Hit::Edge(South), "B+{d}");
            }
            // beyond: the pointer falls through (outside the surface)
            assert_eq!(hit(-13, my), Hit::Outside, "L+13");
            assert_eq!(hit(mx, -13), Hit::Outside, "T+13");
            assert_eq!(hit(w + 12, my), Hit::Outside, "R+13");
            assert_eq!(hit(mx, h + 12), Hit::Outside, "B+13");
            // the content's own pixels, to its edges, are the client's
            for (x, y) in [
                (0, my),
                (1, my),
                (3, my),
                (6, my),
                (w - 1, my),
                (w - 4, my),
                (mx, h - 1),
            ] {
                assert_eq!(hit(x, y), Hit::Content, "content {}", at(x, y));
            }
            // inside the visible frame no resize: the header's top 4 rows and
            // left 4 columns take the press and do nothing, the rest is the
            // title bar (a move; the double click is its action)
            let hh = HEADER_HEIGHT;
            for d in 0..4 {
                assert_eq!(hit(mx, d), Hit::Border, "T-{d}: the header's dead top band");
                assert_eq!(hit(d, 20), Hit::Border, "HL+{d}: its dead left band");
                assert_eq!(hit(mx, hh - 1 - d), Hit::Border, "its dead bottom band");
                assert_eq!(hit(d, hh - 1), Hit::Border);
            }
            for d in [4, 5, 6, 8] {
                assert_eq!(hit(mx, d), Hit::Title, "T-{d}");
            }
            for y in [4, 8, 20, hh - 5] {
                for k in 4..=6 {
                    assert_eq!(hit(k, y), Hit::Title, "HL+{k} row {y}");
                }
            }
            for y in [5, 8, 20, hh - 5] {
                for k in 0..=6 {
                    assert_eq!(hit(w - 1 - k, y), Hit::Title, "HR+{k} row {y}");
                }
            }
            // the rounding of the header's top corners (R's corner maps:
            // radius 8, GTK's integer pixel corner outside the circle): the
            // corner's diagonal resize, before the dead bands
            let nw: [&[i32]; 9] = [
                &[0, 1, 2, 3, 4, 5, 6, 7],
                &[0, 1, 2, 3, 4],
                &[0, 1, 2],
                &[0, 1],
                &[0, 1],
                &[0],
                &[0],
                &[0],
                &[],
            ];
            for (y, cols) in nw.iter().enumerate() {
                let y = y as i32;
                for x in 0..10 {
                    assert_eq!(
                        hit(x, y) == Hit::Edge(NorthWest),
                        cols.contains(&x),
                        "the top left rounding at {}",
                        at(x, y)
                    );
                    // the right corner is the left one mirrored about the
                    // frame's right edge, so one pixel further in on the
                    // screen (R: GTK tests the pixel's left edge, w - u)
                    let u = x + 1;
                    assert_eq!(
                        hit(w - u, y) == Hit::Edge(NorthEast),
                        cols.contains(&u),
                        "the top right rounding at {}",
                        at(w - u, y)
                    );
                }
            }
            // R's right corner as measured: row 0 the columns w-7..w-1, row
            // 1 w-4.., row 2 w-2.., rows 3 and 4 w-1, row 5 none
            for (y, from) in [(0, 7), (1, 4), (2, 2), (3, 1), (4, 1)] {
                for u in 1..=from {
                    assert_eq!(
                        hit(w - u, y),
                        Hit::Edge(NorthEast),
                        "NE at {}",
                        at(w - u, y)
                    );
                }
                assert_ne!(hit(w - from - 1, y), Hit::Edge(NorthEast));
            }
            assert_ne!(hit(w - 1, 5), Hit::Edge(NorthEast), "row 5 is inside");
            // the corners: diagonal 24 px along the top and left edge from
            // the frame's top/left edge, 23 along the right and bottom edge
            // (GTK: x < 24, x > width - 24), on the zone 3 px outside
            for k in 0..=32 {
                let near = if k < 24 { None } else { Some(()) };
                let far = if k < 23 { None } else { Some(()) };
                let pick = |side: Option<()>, corner: Edge, edge: Edge| {
                    if side.is_some() {
                        Hit::Edge(edge)
                    } else {
                        Hit::Edge(corner)
                    }
                };
                assert_eq!(hit(k, -3), pick(near, NorthWest, North), "NW.T+3@{k}");
                assert_eq!(hit(-3, k), pick(near, NorthWest, West), "NW.L+3@{k}");
                assert_eq!(
                    hit(w - 1 - k, -3),
                    pick(far, NorthEast, North),
                    "NE.T+3@{k}"
                );
                assert_eq!(hit(w + 2, k), pick(near, NorthEast, East), "NE.R+3@{k}");
                assert_eq!(hit(k, h + 2), pick(near, SouthWest, South), "SW.B+3@{k}");
                assert_eq!(hit(-3, h - 1 - k), pick(far, SouthWest, West), "SW.L+3@{k}");
                assert_eq!(
                    hit(w - 1 - k, h + 2),
                    pick(far, SouthEast, South),
                    "SE.B+3@{k}"
                );
                assert_eq!(
                    hit(w + 2, h - 1 - k),
                    pick(far, SouthEast, East),
                    "SE.R+3@{k}"
                );
            }
            for d in [1, 3, 6, 10] {
                assert_eq!(hit(-d, -d), Hit::Edge(NorthWest), "NW.D+{d}");
            }
            for d in [3, 6, 10] {
                assert_eq!(hit(w - 1 + d, h - 1 + d), Hit::Edge(SouthEast), "SE.D+{d}");
                assert_eq!(hit(w - 1 + d, -d), Hit::Edge(NorthEast), "NE.D+{d}");
                assert_eq!(hit(-d, h - 1 + d), Hit::Edge(SouthWest), "SW.D+{d}");
            }
        }
    }

    #[test]
    fn hit_button_layout() {
        let m = Metrics::theme(true, false);
        let l = Layout::parse("appmenu:minimize,maximize,close");
        let rects = button_rects(&m, 400.0, HEADER_HEIGHT, &l);
        assert_eq!(rects.len(), 3);
        let close = rects.iter().find(|r| r.0 == Button::Close).unwrap();
        let p = (close.1 + 1.0, close.2 + 1.0);
        assert_eq!(
            hit_button(&m, 400.0, HEADER_HEIGHT, &l, p),
            Some(Button::Close)
        );
        assert_eq!(
            hit_button(&m, 400.0, HEADER_HEIGHT, &l, (200.0, 10.0)),
            None
        );
    }

    /// v_ssdheader T8: the controls and the title of GNOME's own X11 frame
    /// (mutter-x11-frames under libadwaita, measured on GNOME 50.1): 30 px
    /// controls at y = 3 + (H - 37) / 2, the rightmost ending 3 px in from
    /// the right edge, a left group starting 3 px in, 33 px apart; no
    /// window-menu control; the title at 3 + (max(30, L) - L) / 2. Mutation
    /// M11: the old metrics (34 px controls 7 px in, 37 px apart, +0.5).
    #[test]
    fn the_frame_header_has_r_controls_and_title_place() {
        let m = Metrics::theme(true, false);
        let at = |rects: &[(Button, f64, f64, f64, f64)], b: Button| {
            rects
                .iter()
                .find(|r| r.0 == b)
                .map(|r| (r.1, r.2, r.3, r.4))
        };
        let l = Layout::parse("appmenu:minimize,maximize,close");
        let shown = |d: &Decision| l.shown(d);
        let free = decide(None, &[], None, false, &[]);
        let rects = button_rects(&m, 640.0, 37, &shown(&free));
        assert_eq!(rects.len(), 3, "no rectangle for appmenu: {rects:?}");
        assert_eq!(at(&rects, Button::Close), Some((607.0, 3.0, 30.0, 30.0)));
        assert_eq!(at(&rects, Button::Maximize), Some((574.0, 3.0, 30.0, 30.0)));
        assert_eq!(at(&rects, Button::Minimize), Some((541.0, 3.0, 30.0, 30.0)));
        // a fixed-size window (PMinSize | PMaxSize, min == max): no maximise
        let fixed = [
            (1 << 4) | (1 << 5),
            0,
            0,
            0,
            0,
            400,
            240,
            400,
            240,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        let d = decide(None, &[], None, false, &fixed);
        let rects = button_rects(&m, 640.0, 37, &shown(&d));
        assert_eq!(rects.len(), 2, "{rects:?}");
        assert_eq!(at(&rects, Button::Minimize), Some((574.0, 3.0, 30.0, 30.0)));
        assert_eq!(at(&rects, Button::Close), Some((607.0, 3.0, 30.0, 30.0)));
        // a taller header (45 at 24 pt) centres them: y = 3 + 8 / 2
        let rects = button_rects(&m, 640.0, 45, &shown(&free));
        assert_eq!(at(&rects, Button::Close), Some((607.0, 7.0, 30.0, 30.0)));
        assert_eq!(
            button_rects(&m, 640.0, 38, &shown(&free))[0].2,
            3.0,
            "integer division"
        );
        // a left group starts 3 px in, 33 px apart; menu draws nothing
        let left = Layout::parse("close,menu,minimize:");
        let rects = button_rects(&m, 640.0, 37, &left.shown(&free));
        assert_eq!(at(&rects, Button::Close), Some((3.0, 3.0, 30.0, 30.0)));
        assert_eq!(at(&rects, Button::Minimize), Some((36.0, 3.0, 30.0, 30.0)));
        // the hit test: the first row and column of a control and, one past
        // its last ones, R's far edges (measured: 31 px each way)
        for p in [(607.0, 3.0), (637.0, 33.0)] {
            assert_eq!(
                hit_button(&m, 640.0, 37, &shown(&free), p),
                Some(Button::Close)
            );
        }
        for p in [(606.0, 10.0), (638.0, 10.0), (620.0, 2.0), (620.0, 34.0)] {
            assert_eq!(hit_button(&m, 640.0, 37, &shown(&free), p), None, "{p:?}");
        }
        // the title is centred in the header when it fits, else moved aside
        // into the band before the controls (R, a 240 px window: its title
        // 'ssdh3-R-a' ends 18 px before the minimise control at 141)
        assert_eq!(title_x(480.0, 81.0, 18.0, 360.0), 199.5);
        assert_eq!(title_x(240.0, 81.0, 18.0, 123.0), 42.0);
        assert_eq!(
            title_x(240.0, 200.0, 18.0, 123.0),
            18.0,
            "too wide: from the band's start"
        );
        // the title: 9 for an 18 px line (DejaVu Sans Bold 11 at 96 dpi), 3
        // for a line taller than the 30 px box
        assert_eq!(title_y(18), 9);
        assert_eq!(title_y(19), 8);
        assert_eq!(title_y(30), 3);
        assert_eq!(title_y(38), 3);
    }

    #[test]
    fn decision_table_every_type() {
        for (kind, framed) in [
            (None, true),
            (Some("normal"), true),
            (Some("dialog"), true),
            (Some("utility"), true),
            (Some("toolbar"), true),
            (Some("dock"), false),
            (Some("desktop"), false),
            (Some("splash"), false),
            (Some("menu"), false),
            (Some("dropdown_menu"), false),
            (Some("popup_menu"), false),
            (Some("tooltip"), false),
            (Some("notification"), false),
            (Some("combo"), false),
            (Some("dnd"), false),
        ] {
            let d = decide(kind, &[], None, false, &[]);
            assert_eq!(d.framed, framed, "{kind:?}");
            if framed {
                assert!(d.close && d.minimize && d.maximize && d.move_ && d.resize);
            }
        }
    }

    #[test]
    fn decision_motif_and_csd_and_input() {
        // decorations 0 (flags: functions|decorations, funcs all, decor 0)
        let d = decide(Some("normal"), &[3, 1, 0, 0, 0], None, false, &[]);
        assert!(!d.framed);
        assert_eq!(d.why, Why::MotifNoDecorations);
        // decorations 1, functions without close/maximize
        let funcs = MWM_FUNC_MOVE | MWM_FUNC_RESIZE | MWM_FUNC_MINIMIZE;
        let d = decide(Some("normal"), &[3, funcs, 1, 0, 0], None, false, &[]);
        assert!(d.framed && d.move_ && d.resize && d.minimize);
        assert!(!d.close && !d.maximize);
        // functions absent: everything
        let d = decide(Some("normal"), &[2, 0, 1, 0, 0], None, false, &[]);
        assert!(d.framed && d.close && d.maximize && d.move_);
        // client-side decorations win over the type
        let d = decide(Some("normal"), &[], Some([0, 0, 40, 0]), false, &[]);
        assert!(!d.framed);
        assert_eq!(d.why, Why::ClientSideDecorations);
        // WM_HINTS input false alone still gets a frame (xclock), as an X WM
        let d = decide(Some("normal"), &[], None, true, &[]);
        assert!(d.framed);
        // a frameless dialog whose parent is frameless (GIMP docks) inherits
        let d = decide(Some("dialog"), &[3, 1, 0, 0, 0], None, false, &[]);
        assert!(!d.framed);
    }

    #[test]
    fn layout_parser() {
        assert!(Layout::parse("").left.is_empty() && Layout::parse("").right.is_empty());
        assert!(
            Layout::parse("(none)").left.is_empty() && Layout::parse("(none)").right.is_empty()
        );
        assert!(Layout::parse(":").left.is_empty() && Layout::parse(":").right.is_empty());
        let l = Layout::parse(":minimize,close");
        assert!(l.left.is_empty());
        assert_eq!(l.right, vec![Button::Minimize, Button::Close]);
        // GNOME's X11 frame draws no window-menu control: appmenu, menu and
        // icon take no room
        let l = Layout::parse("appmenu:minimize,maximize,close");
        assert_eq!(l.left, Vec::new());
        assert_eq!(Layout::parse("menu,icon,close:").left, vec![Button::Close]);
        assert_eq!(
            l.right,
            vec![Button::Minimize, Button::Maximize, Button::Close]
        );
        // no colon: everything on the left, as mutter reads it
        let l = Layout::parse("close,minimize");
        assert_eq!(l.left, vec![Button::Close, Button::Minimize]);
        assert!(l.right.is_empty());
        // unknown names are ignored, not invented
        let l = Layout::parse(":close,bogus,maximize");
        assert_eq!(l.left, Vec::new());
        assert_eq!(l.right, vec![Button::Close, Button::Maximize]);
    }

    #[test]
    fn button_allowed_by_functions() {
        let l = Layout::parse(":minimize,maximize,close");
        // the frames client draws minimise and maximise whatever the Motif
        // functions say (they only gate what a click does), and close by
        // the Motif rule
        let d = decide(
            Some("normal"),
            &[3, MWM_FUNC_MOVE | MWM_FUNC_RESIZE | MWM_FUNC_CLOSE, 1, 0, 0],
            None,
            false,
            &[],
        );
        let a = l.shown(&d);
        assert_eq!(
            a.right,
            vec![Button::Minimize, Button::Maximize, Button::Close]
        );
        assert!(
            !d.minimize && !d.maximize,
            "but a click does nothing: {d:?}"
        );
        let d = decide(
            Some("normal"),
            &[1, MWM_FUNC_ALL | MWM_FUNC_CLOSE, 0, 0, 0],
            None,
            false,
            &[],
        );
        assert_eq!(l.shown(&d).right, vec![Button::Minimize, Button::Maximize]);
    }

    #[test]
    fn round_bottom_scales_whole_pixels_by_the_coverage() {
        let mut px = vec![0xffu8; 10 * 6 * 4];
        // the bottom corners take the rounded shape's coverage: outside it
        // every byte is 0 (not the colour over a zero alpha, which the
        // compositor adds to the wallpaper), a partly covered pixel scales
        // all four bytes together, an inside one keeps them
        round_bottom(&mut px, 10, 6, 40, (0, 0), (3.0, 3.0));
        let at =
            |x: usize, y: usize| -> [u8; 4] { px[(y * 40) + x * 4..][..4].try_into().unwrap() };
        assert_eq!(at(0, 5), [0, 0, 0, 0], "bottom-left corner, coverage 0");
        assert_eq!(at(9, 5), [0, 0, 0, 0], "bottom-right corner, coverage 0");
        assert_eq!(at(5, 5), [0xff; 4], "middle bottom, coverage 1");
        assert_eq!(at(1, 4), [0xff; 4], "inside the corner, coverage 1");
        for (x, y) in [(0usize, 4usize), (1usize, 5usize)] {
            let px = at(x, y);
            assert!(
                0 < px[0] && px[0] < 0xff,
                "({x},{y}) is partly covered: {px:?}"
            );
            assert_eq!(
                &px[1..],
                &px[..3],
                "({x},{y}) all four bytes scale together"
            );
        }
    }

    /// The A8 mask value and pixman's multiply, for every byte and mask:
    /// `t = b*m + 128; (t + (t >> 8)) >> 8` (the corner coverages are checked
    /// against V1's float multiply in frame.rs, with its `corner_coverage`).
    #[test]
    fn mask_multiply_is_pixmans() {
        for m in 0..=255u16 {
            for b in 0..=255u16 {
                let t = b * m + 128;
                let want = ((t + (t >> 8)) >> 8) as u8;
                assert_eq!(multiply_mask(b as u8, m as u8), want, "b {b} m {m}");
            }
        }
        assert_eq!(mask_coverage(0.0), 0);
        assert_eq!(mask_coverage(1.0), 255);
        assert_eq!(mask_coverage(0.9914), 253);
    }

    /// 1000 random client frames through the masking (`arrange_content`),
    /// each depth and buffer scale: the buffer the bridge composes stays
    /// premultiplied (no channel over the alpha), and a corner pixel the
    /// shape does not cover at all is exactly nothing, all four bytes.
    #[test]
    fn arranged_content_is_premultiplied_at_every_depth_and_scale() {
        let radius = Metrics::theme(true, false).radius;
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..1000 {
            for depth in [24u8, 32] {
                for s in [1u32, 2] {
                    // the framed surface box in X pixels: the content plus
                    // the margin on three sides and the header above, the
                    // radius in X pixels too
                    let r = (radius * f64::from(s)) as usize;
                    let m = usize::try_from(RESIZE_MARGIN).unwrap_or(0) * s as usize;
                    let hh = usize::try_from(HEADER_HEIGHT).unwrap_or(0) * s as usize;
                    let cw = (2 * r + 1 + (next() % 24) as usize) as u16;
                    let ch = (r + 1 + (next() % 24) as usize) as u16;
                    let sw = usize::from(cw) + 2 * m;
                    let sh = usize::from(ch) + hh + m;
                    let (sstride, cstride) = (sw * 4, usize::from(cw) * 4);
                    let base = (hh * sw + m) * 4;
                    let mut buf = vec![0u8; sstride * sh];
                    // the client's frame as GetImage writes it: packed rows
                    // at `base`. Depth 32 is premultiplied; depth 24 can be
                    // anything (its fourth byte is the server's padding,
                    // which arrange_content makes opaque)
                    for px in buf[base..base + usize::from(ch) * cstride].chunks_exact_mut(4) {
                        if depth == 32 {
                            let a = (next() % 256) as u8;
                            px[3] = a;
                            for b in &mut px[..3] {
                                *b = (next() % (u64::from(a) + 1)) as u8;
                            }
                        } else {
                            for b in px.iter_mut() {
                                *b = (next() % 256) as u8;
                            }
                        }
                    }

                    arrange_content(
                        &mut buf,
                        base,
                        sw as u16,
                        (cw, ch),
                        m as u16,
                        depth != 32,
                        None,
                        (radius * f64::from(s), radius * f64::from(s)),
                    );
                    for (i, px) in buf.chunks_exact(4).enumerate() {
                        assert!(
                            px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3],
                            "depth {depth}, S {s}, {cw}x{ch}: pixel {i} not premultiplied: {px:?}"
                        );
                    }
                    // a corner pixel fully outside the shape is exactly
                    // nothing, all four bytes
                    let bottom = hh + usize::from(ch) - 1;
                    for cx in [m, m + usize::from(cw) - 1] {
                        let px = &buf[(bottom * sw + cx) * 4..][..4];
                        assert_eq!(px, [0, 0, 0, 0], "depth {depth}, S {s}, corner at x {cx}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_premultiplied_invariant_holds_on_valid_buffers() {
        debug_assert_premultiplied(&[]);
        debug_assert_premultiplied(&[0, 0, 0, 0]);
        // b, g, r at most the alpha (b, g, r, a byte order)
        debug_assert_premultiplied(&[0x10, 0x20, 0x40, 0x80]);
        debug_assert_premultiplied(&[0xff, 0xff, 0xff, 0xff]);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn the_premultiplied_invariant_rejects_straight_alpha() {
        // r 0x40 over a 0x10: what a corner cut that zeroed only the alpha
        // byte left behind
        debug_assert_premultiplied(&[0x10, 0x20, 0x40, 0x10]);
    }

    fn shadow_alpha(px: &[u8], stride: usize, x: usize, y: usize) -> u8 {
        px[y * stride + x * 4 + 3]
    }

    #[test]
    fn shadow_is_outside_the_window_only() {
        let (bw, bh) = (120u16, 120u16);
        let stride = bw as usize * 4;
        let mut px = vec![0u8; stride * bh as usize];
        paint_shadow(&mut px, bw, bh, stride, true, FrameGeom::NONE, 15.0);
        let p = SHADOW_PAD as usize;
        let ww = bw as usize - 2 * p;
        // inside the window geometry (covered by the parent) is transparent
        assert_eq!(shadow_alpha(&px, stride, p + ww / 2, p + ww / 2), 0);
        assert_eq!(shadow_alpha(&px, stride, p + ww / 2, p + 2), 0);
        // 1 px outside the straight edge: the CSS ring
        let ring = shadow_alpha(&px, stride, p + ww / 2, p - 1);
        assert!((55..=62).contains(&ring), "ring alpha {ring}");
        // 2 px outside: the blurred layer starts, and is lighter than the ring
        let near = shadow_alpha(&px, stride, p + ww / 2, p - 2);
        assert!(near > 0 && near <= ring, "near {near} ring {ring}");
        // monotonic falloff along the edge
        let mut last = 0u8;
        for d in 1..18 {
            let a = shadow_alpha(&px, stride, p + ww / 2, p - d);
            assert!(a <= last.max(ring), "d {d}: {a}");
            last = a;
        }
        // the field is symmetric: left/right and top/bottom
        for d in 1..18 {
            assert_eq!(
                shadow_alpha(&px, stride, p - d, p + ww / 2),
                shadow_alpha(&px, stride, p + ww - 1 + d, p + ww / 2),
                "side {d}"
            );
            assert_eq!(
                shadow_alpha(&px, stride, p + ww / 2, p - d),
                shadow_alpha(&px, stride, p + ww / 2, p + ww - 1 + d),
                "top/bottom {d}"
            );
        }
        // nothing beyond the cut
        assert_eq!(shadow_alpha(&px, stride, p + ww / 2, 0), 0);
        assert_eq!(shadow_alpha(&px, stride, 0, p + ww / 2), 0);
        // inside the rounded corner (outside the shape) is shadowed
        assert!(shadow_alpha(&px, stride, p + 2, p + 2) > 0);
    }

    /// The full, pre-V8 shadow loop: the reference the banded paint must
    /// match to the byte. At S = 1 its field is the one every
    /// version had; above, `shadow_opacity`'s, which
    /// `the_shadow_at_two_times_is_as_wide_as_rs_frames` pins.
    #[allow(clippy::too_many_arguments)]
    fn full_shadow(
        pixels: &mut [u8],
        width: u16,
        height: u16,
        stride: usize,
        active: bool,
        geom: FrameGeom,
        radius: f64,
        scale: u32,
    ) {
        let (bw, bh) = (width as usize, height as usize);
        let pad = f64::from(SHADOW_PAD * scale as i32);
        let l = f64::from(geom.left.max(0));
        let t = f64::from(geom.top.max(0));
        let r = f64::from(geom.right.max(0));
        let b = f64::from(geom.bottom.max(0));
        let (ww, wh) = (bw as f64 - 2.0 * pad - l - r, bh as f64 - 2.0 * pad - t - b);
        let radii = geom.corner_radii(radius);
        let spec = shadow_spec(active);
        let cut = match scale {
            1 => 4.0 * spec.sigma + 2.0,
            _ => pad,
        };
        pixels[..stride * bh].fill(0);
        for y in 0..bh {
            let row = y * stride;
            let py = y as f64 + 0.5 - pad - t;
            for x in 0..bw {
                let i = row + x * 4;
                let px = x as f64 + 0.5 - pad - l;
                let d = rounded_sdf_corners(px, py, ww, wh, radii);
                if d <= 0.0 || d > cut {
                    continue;
                }
                let ring = spec.ring * (1.5 - d).clamp(0.0, 1.0);
                let blur = if d >= 1.0 {
                    spec.alpha * 0.5 * erfc(d / (spec.sigma * std::f64::consts::SQRT_2))
                } else {
                    0.0
                };
                let a = match scale {
                    1 => 1.0 - (1.0 - ring) * (1.0 - blur),
                    _ => shadow_opacity(active, f64::from(scale), d),
                };
                let byte = (a * 255.0).round().clamp(0.0, 255.0) as u8;
                pixels[i] = 0;
                pixels[i + 1] = 0;
                pixels[i + 2] = 0;
                pixels[i + 3] = byte;
            }
        }
    }

    #[test]
    fn the_banded_shadow_equals_the_full_paint_at_one_and_two_times() {
        for (surface, scale) in [
            ((120u16, 140u16), 1u32),
            ((320, 240), 1),
            ((640, 480), 1),
            ((1280, 800), 1),
            ((120, 140), 2),
            ((320, 240), 2),
            ((640, 480), 2),
            ((1280, 800), 2),
        ] {
            let (bw, bh) = shadow_size(surface);
            let width = bw.saturating_mul(scale as u16);
            let height = bh.saturating_mul(scale as u16);
            let stride = usize::from(width) * 4;
            let geom = FrameGeom {
                header: HEADER_HEIGHT * scale as i32,
                left: RESIZE_MARGIN * scale as i32,
                right: RESIZE_MARGIN * scale as i32,
                top: RESIZE_MARGIN * scale as i32,
                bottom: RESIZE_MARGIN * scale as i32,
                ..FrameGeom::NONE
            };
            let radius = 12.0 * f64::from(scale);
            let mut banded = vec![0xa5u8; stride * usize::from(height)];
            let mut full = vec![0xa5u8; stride * usize::from(height)];
            if scale == 1 {
                paint_shadow(&mut banded, width, height, stride, true, geom, radius);
            } else {
                paint_shadow_scaled(
                    &mut banded,
                    width,
                    height,
                    stride,
                    true,
                    geom,
                    radius,
                    scale,
                );
            }
            full_shadow(&mut full, width, height, stride, true, geom, radius, scale);
            for (i, (a, b)) in banded.iter().zip(&full).enumerate() {
                assert_eq!(
                    a, b,
                    "surface {surface:?} at S {scale}: byte {i} and the full paint's"
                );
            }
        }
    }

    #[test]
    fn the_banded_shadow_evaluates_only_the_edge_band() {
        // V8: the full 1920x1080 shadow used an SDF + erfc on every pixel
        // (8.79 ms measured).  The band is the pad and edge cut on every side;
        // the interior is transparent and must not be evaluated.
        let (width, height) = (1920u16, 1080u16);
        let stride = usize::from(width) * 4;
        let mut pixels = vec![0u8; stride * usize::from(height)];
        let spec = shadow_spec(true);
        let cut = (4.0 * spec.sigma + 2.0) as usize;
        let evaluated = paint_shadow_at(
            &mut pixels,
            width,
            height,
            stride,
            true,
            FrameGeom::ADWAITA,
            12.0,
            1,
        );
        // top and bottom bands (two cuts each) plus the two side bands in
        // between: (4*cut*width + 2*cut*height), rounded generously up
        let band = 4 * cut * usize::from(width) + 2 * cut * usize::from(height) + 4 * cut * cut;
        assert!(
            evaluated <= band,
            "{evaluated} pixels evaluated, the band is at most {band}"
        );
        assert!(
            evaluated < usize::from(width) * usize::from(height) / 2,
            "{evaluated} pixels is not a band of a {}x{} buffer",
            width,
            height
        );
    }

    /// The shadow's opacity (0..255) per buffer pixel outward from the middle
    /// of each side of a framed window at scale `s`: one profile, as the
    /// field has no offset.
    fn shadow_profile(active: bool, s: u32) -> Vec<u8> {
        let (w, h) = shadow_size((300, 200));
        let (width, height) = (w * s as u16, h * s as u16);
        let stride = usize::from(width) * 4;
        let mut px = vec![0u8; stride * usize::from(height)];
        let geom = FrameGeom {
            header: HEADER_HEIGHT * s as i32,
            left: RESIZE_MARGIN * s as i32,
            right: RESIZE_MARGIN * s as i32,
            top: RESIZE_MARGIN * s as i32,
            bottom: RESIZE_MARGIN * s as i32,
            ..FrameGeom::NONE
        };
        let radius = 15.0 * f64::from(s);
        paint_shadow_scaled(&mut px, width, height, stride, active, geom, radius, s);
        let inset = ((SHADOW_PAD + RESIZE_MARGIN) * s as i32) as usize;
        let (w, h) = (usize::from(width), usize::from(height));
        let at = |x: usize, y: usize| px[y * stride + x * 4 + 3];
        let out = |f: &dyn Fn(usize) -> u8| (0..SHADOW_PAD as usize * s as usize).map(f).collect();
        let left: Vec<u8> = out(&|d| at(inset - 1 - d, h / 2));
        let right: Vec<u8> = out(&|d| at(w - inset + d, h / 2));
        let top: Vec<u8> = out(&|d| at(w / 2, inset - 1 - d));
        let bottom: Vec<u8> = out(&|d| at(w / 2, h - inset + d));
        assert_eq!((&left, &left, &left), (&right, &top, &bottom));
        left
    }

    #[test]
    fn the_shadow_at_two_times_is_as_wide_as_rs_frames() {
        // GNOME 50.1's own X11 frame at S = 2 (ux_pixels, S2-light `ref`: the
        // same on its four sides): the field reaches 38 px out, 19 logical
        // ones as at S = 1. The bridge painted S = 1's pixels (59, 40, 34,
        // 28, ... none from the 16th on): half as wide
        let r = [
            56, 54, 41, 39, 35, 32, 29, 27, 25, 23, 20, 18, 17, 15, 14, 13, 12, 11, 10, 9, 8, 8, 7,
            6, 5, 5, 4, 4, 3, 3, 2, 2, 2, 1, 1, 1, 1, 1,
        ];
        let b = shadow_profile(true, 2);
        for (d, a) in b.iter().enumerate() {
            let r: u8 = r.get(d).copied().unwrap_or(0);
            assert!(a.abs_diff(r) <= 1, "{d} px out: {a}, R has {r}: {b:?}");
        }
        // its unfocused one, read off a wallpaper that shows steps of 2
        let r = [
            28, 26, 17, 15, 13, 13, 13, 11, 11, 9, 9, 9, 8, 8, 6, 6, 6, 4, 4, 4, 4, 2, 2, 2, 2, 2,
            2, 2,
        ];
        let b = shadow_profile(false, 2);
        for (d, a) in b.iter().enumerate() {
            let r: u8 = r.get(d).copied().unwrap_or(0);
            assert!(a.abs_diff(r) <= 2, "{d} px out: {a}, R has {r}: {b:?}");
        }
    }

    #[test]
    fn the_shadow_at_one_times_is_the_one_it_was() {
        let none = |v: &[u8], n: usize| assert!(v[n..].iter().all(|a| *a == 0), "{v:?}");
        let b = shadow_profile(true, 1);
        let was = [59, 40, 34, 28, 23, 18, 14, 11, 8, 6, 4, 3, 2, 1, 1];
        assert_eq!(b[..15], was);
        none(&b, 15);
        let b = shadow_profile(false, 1);
        assert_eq!(b[..11], [46, 21, 16, 12, 9, 6, 4, 3, 2, 1, 1]);
        none(&b, 11);
    }

    #[test]
    fn the_header_painter_is_warm_when_it_loads() {
        // v_firstframe A4b: the first header of a bridge run paid for loading
        // fontconfig, pango, cairo and the face (5.7-7.4 ms at its map); a
        // painter paints one scratch header when it loads, before any window
        let Ok(p) = Painter::load(true, false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        assert_eq!(p.paints(), 1, "one header painted at load");
    }

    #[test]
    fn painted_header_is_opaque_to_the_right_edge() {
        let Ok(p) = Painter::load(true, false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        let (w, h, stride) = (720u16, 37u16, 720usize * 4);
        let mut px = vec![0u8; stride * usize::from(h)];
        p.paint(&mut px, w, h, stride, &HeaderState::default());
        for x in [0usize, 1, 700, 709, 710, 715, 719] {
            let a = px[23 * stride + x * 4 + 3];
            assert_eq!(a, 0xff, "alpha at x={x}");
        }
        // and the top-right corner is the only transparent part of the top row
        assert_eq!(px[719 * 4 + 3], 0, "rounded top-right corner");
        assert_eq!(
            px[23 * stride + 719 * 4 + 3],
            0xff,
            "right edge at mid height"
        );
    }

    #[test]
    fn scaled_header_is_painted_at_buffer_scale_and_centres_its_title() {
        let Ok(mut p) = Painter::load(true, false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        p.set_scale(2.0);
        let (w, h, stride) = (1440u16, 74u16, 1440usize * 4);
        let mut px = vec![0u8; stride * usize::from(h)];
        let st = HeaderState {
            title: "xterm".into(),
            ..HeaderState::default()
        };
        p.paint(&mut px, w, h, stride, &st);
        // the physical buffer is filled to its right/bottom edge
        assert_eq!(px[37 * stride + 1439 * 4 + 3], 0xff);
        assert_eq!(px[73 * stride + 719 * 4 + 3], 0xff);
        // the rounded top-right corner is in the physical buffer
        assert_eq!(px[1439 * 4 + 3], 0);
        // the title ink is in the centre band, as at 1x, not at the top
        let dark: Vec<usize> = (0..74)
            .filter(|y| (600..840).any(|x| px[y * stride + x * 4] < 150))
            .collect();
        assert!(!dark.is_empty(), "no title ink");
        assert!(dark[0] > 15, "title starts at row {}", dark[0]);
        assert!(
            *dark.last().unwrap() < 60,
            "title ends at row {}",
            dark.last().unwrap()
        );
    }

    /// Only a backdrop header composites its windowhandle (controls and
    /// title) through a cairo group at 0.5 (`filter: opacity(.5)`); an active
    /// one has no filter and draws it straight onto its background, with no
    /// intermediate surface (a paint on every focus change and map). The
    /// pixels are the palette test's (T12, both states).
    #[test]
    fn only_a_backdrop_header_paints_through_a_group() {
        let Ok(mut p) = Painter::load(true, false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        for active in [true, false, true] {
            let st = HeaderState {
                title: "xterm".into(),
                active,
                ..HeaderState::default()
            };
            let before = p.groups.get();
            paint_header(&mut p, 1, 400, &st);
            assert_eq!(
                p.groups.get() - before,
                u32::from(!active),
                "active {active}: groups pushed"
            );
        }
    }

    #[test]
    fn header_repaints_are_byte_identical() {
        let Ok(p) = Painter::load(true, false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        let (w, h, stride) = (720u16, 37u16, 720usize * 4);
        let mut px = vec![0u8; stride * usize::from(h)];
        let st = HeaderState {
            title: "xterm".into(),
            ..HeaderState::default()
        };
        p.paint(&mut px, w, h, stride, &st);
        let first = px.clone();
        // the header buffers are reused: a repaint of the same state must
        // not read the previous paint, or the SOURCE fill and the OVER
        // strokes, buttons and text blend with it and the partly covered
        // top corners drift toward opaque
        for n in 1..10 {
            p.paint(&mut px, w, h, stride, &st);
            assert_eq!(px, first, "repaint {n} differs from the first paint");
        }
    }

    /// The (r, g, b) of an opaque premultiplied ARGB32 pixel.
    fn rgb(px: &[u8], stride: usize, x: usize, y: usize) -> (u8, u8, u8) {
        let p = &px[y * stride + x * 4..][..4];
        (p[2], p[1], p[0])
    }

    /// Paints a `w` x 37 logical header at `scale` (S) with `st`.
    fn paint_header(p: &mut Painter, scale: u32, w: usize, st: &HeaderState) -> (Vec<u8>, usize) {
        p.set_scale(f64::from(scale));
        let s = scale as usize;
        let (pw, ph) = (w * s, usize::try_from(st.height).unwrap() * s);
        let stride = pw * 4;
        let mut px = vec![0u8; stride * ph];
        p.paint(&mut px, pw as u16, ph as u16, stride, st);
        (px, stride)
    }

    /// The F5 bitmap of a glyph in its 16 px icon box, rows of '#'/'.'.
    fn f5_mask(b: Button, maximized: bool) -> Vec<String> {
        let on = |r: usize, c: usize| match (b, maximized) {
            (Button::Minimize, _) => (10..=11).contains(&r) && (4..=11).contains(&c),
            (Button::Maximize, false) => {
                (4..=11).contains(&r)
                    && (4..=11).contains(&c)
                    && !((6..=9).contains(&r) && (6..=9).contains(&c))
            }
            (Button::Maximize, true) => {
                (5..=10).contains(&r)
                    && (5..=10).contains(&c)
                    && !((7..=8).contains(&r) && (7..=8).contains(&c))
            }
            (Button::Close, _) => {
                const X: [&str; 8] = [
                    "##....##", "###..###", ".######.", "..####..", "..####..", ".######.",
                    "###..###", "##....##",
                ];
                (4..=11).contains(&r) && (4..=11).contains(&c) && X[r - 4].as_bytes()[c - 4] == b'#'
            }
            _ => false,
        };
        (0..16)
            .map(|r| (0..16).map(|c| if on(r, c) { '#' } else { '.' }).collect())
            .collect()
    }

    /// R's close glyph mask at S = 2 (its 32 px icon box, px under 146 of the
    /// Yaru light active header): measured on GNOME 50.1's own Xwayland.
    fn close_mask_s2() -> Vec<String> {
        const MID: [&str; 20] = [
            "....................",
            "....................",
            "..###..........###..",
            "..####........####..",
            "..#####......#####..",
            "...#####....#####...",
            "....#####..#####....",
            ".....##########.....",
            "......########......",
            ".......######.......",
            ".......######.......",
            "......########......",
            ".....##########.....",
            "....#####..#####....",
            "...#####....#####...",
            "..#####......#####..",
            "..####........####..",
            "..###..........###..",
            "....................",
            "....................",
        ];
        (0..32)
            .map(|r| {
                if (6..26).contains(&r) {
                    format!("......{}......", MID[r - 6])
                } else {
                    ".".repeat(32)
                }
            })
            .collect()
    }

    /// v_ssdheader T9: a maximised header (every edge tiled) is square: its
    /// corner pixel is the opaque background; and the controls' glyphs are
    /// the masks of GNOME's own X11 frame (F5, measured on GNOME 50.1) at
    /// S = 1, exactly twice as large at S = 2 for minimise, maximise and
    /// restore (the restore glyph while maximised) and R's own S = 2 mask
    /// for close (R draws its X at twice the resolution: measured). Mutation
    /// M23: the close glyph as the S = 1 bitmap's pixels.
    #[test]
    fn a_maximised_header_draws_square_corners_and_the_restore_glyph() {
        let Ok(mut p) = Painter::load(true, false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        let m = Metrics::theme(true, false);
        let layout = Layout::parse(":minimize,maximize,close");
        for maximized in [false, true] {
            let st = HeaderState {
                yaru: true,
                layout: layout.clone(),
                tiles: if maximized { TILE_ALL } else { 0 },
                maximized,
                ..HeaderState::default()
            };
            for scale in [1u32, 2] {
                let (px, stride) = paint_header(&mut p, scale, 640, &st);
                let s = scale as usize;
                if maximized {
                    assert_eq!(px[3], 0xff, "S {scale}: the square corner is opaque");
                    assert_eq!(rgb(&px, stride, 0, 0), (250, 250, 250), "S {scale}");
                    assert_eq!(px[(640 * s - 1) * 4 + 3], 0xff, "S {scale}: top right");
                } else {
                    assert_eq!(px[3], 0, "S {scale}: the rounded corner");
                }
                for &(b, bx, by, ..) in &button_rects(&m, 640.0, HEADER_HEIGHT, &layout) {
                    let (ox, oy) = ((bx as usize + 7) * s, (by as usize + 7) * s);
                    // glyph (61) or circle (231)/background (250): split at 146
                    let mask: Vec<String> = (0..16 * s)
                        .map(|r| {
                            (0..16 * s)
                                .map(|c| {
                                    if rgb(&px, stride, ox + c, oy + r).0 < 146 {
                                        '#'
                                    } else {
                                        '.'
                                    }
                                })
                                .collect()
                        })
                        .collect();
                    let want: Vec<String> = if b == Button::Close && scale == 2 {
                        // R's own at S = 2 (shot l4_look_yaru_s2): the X drawn
                        // at twice the resolution, not the S = 1 bitmap doubled
                        close_mask_s2()
                    } else {
                        f5_mask(b, maximized)
                            .iter()
                            .flat_map(|row| {
                                let wide: String = row
                                    .chars()
                                    .flat_map(|ch| std::iter::repeat_n(ch, s))
                                    .collect();
                                std::iter::repeat_n(wide, s)
                            })
                            .collect()
                    };
                    assert_eq!(mask, want, "S {scale} {b:?} maximised {maximized}");
                }
            }
        }
    }

    /// v_ssdheader: a title that does not fit centred in a narrow header is
    /// moved aside into the band before the controls, as GtkHeaderBar does
    /// (measured on GNOME 50.1's own Xwayland at S = 2: a 240 px window's
    /// title ends 18 px before its minimise control), and one that does not
    /// fit the band either is ellipsized from the header's left edge on
    /// (a 150 px window's, whose right control group reaches past the
    /// middle); never over the controls: every control shows exactly its
    /// glyph. At S = 1 and 2. Mutation M22: the title always centred in the
    /// header.
    #[test]
    fn a_narrow_headers_title_moves_aside_of_its_controls() {
        let Ok(mut p) = Painter::load(true, false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        let m = Metrics::theme(true, false);
        let layout = Layout::parse(":minimize,maximize,close");
        for (w, title) in [(240usize, "ssdh3-B-a"), (150, "ssdh3-B-focus")] {
            let st = HeaderState {
                title: title.into(),
                yaru: true,
                layout: layout.clone(),
                ..HeaderState::default()
            };
            let rects = button_rects(&m, w as f64, HEADER_HEIGHT, &layout);
            let first = rects.iter().map(|r| r.1).fold(f64::MAX, f64::min);
            for scale in [1u32, 2] {
                let case = format!("{w} px, S {scale}");
                let (px, stride) = paint_header(&mut p, scale, w, &st);
                let s = scale as usize;
                // (an opaque dark px: the rounded corners are transparent)
                let dark = |x: usize, y: usize| {
                    px[y * stride + x * 4 + 3] == 0xff && rgb(&px, stride, x, y).0 < 146
                };
                // the title's ink, left of the controls, ends 15 px or more
                // before them
                let ink: Vec<usize> = (9 * s..28 * s)
                    .flat_map(|y| (0..(first as usize) * s).map(move |x| (x, y)))
                    .filter(|&(x, y)| dark(x, y))
                    .map(|(x, _)| x)
                    .collect();
                assert!(!ink.is_empty(), "{case}: a title");
                let right = *ink.iter().max().unwrap() as f64 / s as f64;
                assert!(
                    right <= first - 15.0,
                    "{case}: the title ends at {right}, the controls begin at {first}"
                );
                // each control: its glyph's mask and nothing else dark
                for &(b, bx, by, bw, bh) in &rects {
                    let (bx, by, bw, bh) = (bx as usize, by as usize, bw as usize, bh as usize);
                    let mask: Vec<String> = if b == Button::Close && scale == 2 {
                        close_mask_s2()
                    } else {
                        f5_mask(b, false)
                            .iter()
                            .flat_map(|row| {
                                let wide: String = row
                                    .chars()
                                    .flat_map(|ch| std::iter::repeat_n(ch, s))
                                    .collect();
                                std::iter::repeat_n(wide, s)
                            })
                            .collect()
                    };
                    for y in by * s..(by + bh) * s {
                        for x in bx * s..(bx + bw) * s {
                            let (ix, iy) = (
                                x as i64 - ((bx + 7) * s) as i64,
                                y as i64 - ((by + 7) * s) as i64,
                            );
                            let want = (0..16 * s as i64).contains(&ix)
                                && (0..16 * s as i64).contains(&iy)
                                && mask[iy as usize].as_bytes()[ix as usize] == b'#';
                            assert_eq!(dark(x, y), want, "{case}: {b:?} px ({x}, {y})");
                        }
                    }
                }
            }
        }
    }

    /// The circle of a control under the pointer and of a pressed one, as
    /// measured on GNOME 50.1's own X11 frame (header_buttons.py), Close like
    /// the other two.
    #[test]
    fn every_control_is_lit_and_pressed_in_the_same_grey() {
        type Rgb = (u8, u8, u8);
        let table: [(bool, bool, Rgb, Rgb); 3] = [
            (false, false, (225, 225, 225), (194, 194, 195)),
            (true, false, (222, 222, 222), (193, 193, 193)),
            (true, true, (86, 86, 86), (114, 114, 114)),
        ];
        for (yaru, dark, lit, held) in table {
            let Ok(mut p) = Painter::load(yaru, dark) else {
                return; // no cairo/pango on this machine; the VM covers it
            };
            let m = Metrics::theme(yaru, dark);
            let layout = Layout::parse(":minimize,maximize,close");
            for b in [Button::Minimize, Button::Maximize, Button::Close] {
                for (hover, pressed, want) in [(Some(b), None, lit), (None, Some(b), held)] {
                    let st = HeaderState {
                        yaru,
                        dark,
                        layout: layout.clone(),
                        hover,
                        pressed,
                        ..HeaderState::default()
                    };
                    let (px, stride) = paint_header(&mut p, 1, 640, &st);
                    let &(_, x, y, w, h) = button_rects(&m, 640.0, HEADER_HEIGHT, &layout)
                        .iter()
                        .find(|r| r.0 == b)
                        .unwrap();
                    // 8 px below the centre: in the circle, clear of the glyph
                    let at = ((x + w / 2.0) as usize, (y + h / 2.0) as usize + 8);
                    assert_eq!(
                        rgb(&px, stride, at.0, at.1),
                        want,
                        "{b:?} yaru {yaru} dark {dark} hover {hover:?} pressed {pressed:?}"
                    );
                }
            }
        }
    }

    /// v_ssdheader T12: the palette is the session's gtk-theme (Yaru*: Ubuntu's
    /// Yaru stylesheets; anything else upstream libadwaita) and colour
    /// scheme. Every pixel of the measured table (GNOME 50.1's own Xwayland,
    /// S = 1) within one level: background, title, a control's circle and
    /// glyph, the shade row and the 1 px edge, active and backdrop; the
    /// backdrop is the windowhandle at 50 % (a circle at 0.05 x fg).
    /// Mutations M17 (one palette for every theme) and M18 (the circle's
    /// alpha without the fg's).
    #[test]
    fn the_header_palette_follows_the_theme_and_scheme() {
        assert!(yaru_theme("Yaru") && yaru_theme("Yaru-dark"));
        assert!(!yaru_theme("Adwaita") && !yaru_theme("HighContrast"));
        assert_eq!(default_gtk_theme(Some("ubuntu:GNOME")), "Yaru");
        assert_eq!(default_gtk_theme(Some("GNOME")), "Adwaita");
        assert_eq!(default_gtk_theme(None), "Adwaita");
        let Ok(mut p) = Painter::load(true, false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        type Rgb = (u8, u8, u8);
        // (yaru, dark, active): bg, title, circle, glyph, shade, edge (top
        // row and left column), as measured
        let table: [(bool, bool, bool, [Rgb; 6]); 8] = [
            (
                true,
                false,
                true,
                [
                    (250, 250, 250),
                    (61, 61, 61),
                    (231, 231, 231),
                    (61, 61, 61),
                    (221, 221, 221),
                    (250, 250, 250),
                ],
            ),
            (
                true,
                false,
                false,
                [
                    (250, 250, 250),
                    (156, 156, 156),
                    (240, 240, 240),
                    (156, 156, 156),
                    (221, 221, 221),
                    (250, 250, 250),
                ],
            ),
            (
                true,
                true,
                true,
                [
                    (57, 57, 57),
                    (247, 247, 247),
                    (75, 75, 75),
                    (247, 247, 247),
                    (36, 36, 38),
                    (70, 70, 70),
                ],
            ),
            (
                true,
                true,
                false,
                [
                    (44, 44, 44),
                    (146, 146, 146),
                    (54, 54, 54),
                    (146, 146, 146),
                    (28, 28, 30),
                    (58, 58, 58),
                ],
            ),
            (
                false,
                false,
                true,
                [
                    (255, 255, 255),
                    (51, 51, 55),
                    (235, 235, 235),
                    (47, 47, 51),
                    (225, 225, 225),
                    (255, 255, 255),
                ],
            ),
            (
                false,
                false,
                false,
                [
                    (250, 250, 251),
                    // (blue: the fg rule, rgb(0 0 6) at 0.40 over 250,250,251; R, G measured 150)
                    (150, 150, 153),
                    (240, 240, 241),
                    (148, 148, 151),
                    (221, 221, 221),
                    (250, 250, 251),
                ],
            ),
            (
                false,
                true,
                true,
                [
                    (46, 46, 50),
                    (255, 255, 255),
                    (66, 66, 70),
                    (255, 255, 255),
                    (29, 29, 34),
                    (60, 60, 64),
                ],
            ),
            (
                false,
                true,
                false,
                [
                    (34, 34, 38),
                    (145, 145, 147),
                    (45, 45, 49),
                    (145, 145, 147),
                    (22, 22, 26),
                    (49, 49, 52),
                ],
            ),
        ];
        let near = |a: Rgb, b: Rgb| {
            let d = |x: u8, y: u8| (i32::from(x) - i32::from(y)).abs();
            d(a.0, b.0) <= 1 && d(a.1, b.1) <= 1 && d(a.2, b.2) <= 1
        };
        let m = Metrics::theme(true, false);
        let layout = Layout::parse(":minimize,maximize,close");
        let close = button_rects(&m, 640.0, HEADER_HEIGHT, &layout)
            .into_iter()
            .find(|r| r.0 == Button::Close)
            .unwrap();
        let (cx, cy) = (close.1 as usize, close.2 as usize);
        for (yaru, dark, active, want) in table {
            let case = format!("yaru {yaru} dark {dark} active {active}");
            let st = HeaderState {
                title: "HHHHHHHH".into(),
                active,
                dark,
                yaru,
                layout: layout.clone(),
                ..HeaderState::default()
            };
            let (px, stride) = paint_header(&mut p, 1, 640, &st);
            let at = |x: usize, y: usize| rgb(&px, stride, x, y);
            // the title's fully covered pixel: the one furthest from the
            // background in the title's band
            let bg = at(200, 2);
            let lum = |c: Rgb| i32::from(c.0) + i32::from(c.1) + i32::from(c.2);
            let title = (250..390)
                .flat_map(|x| (4..33).map(move |y| (x, y)))
                .map(|(x, y)| at(x, y))
                .max_by_key(|&c| (lum(c) - lum(bg)).abs())
                .unwrap();
            let got = [
                bg,
                title,
                // inside the circle, outside the icon box
                at(cx + 5, cy + 15),
                // the close glyph's first painted pixel (icon row 4, col 4)
                at(cx + 7 + 4, cy + 7 + 4),
                at(200, 36),
                at(200, 0),
            ];
            for (i, what) in ["bg", "title", "circle", "glyph", "shade", "edge"]
                .iter()
                .enumerate()
            {
                assert!(
                    near(got[i], want[i]),
                    "{case}: {what} {:?}, measured {:?}",
                    got[i],
                    want[i]
                );
            }
            // the edge's side column too (dark only; light has none)
            assert!(
                near(at(0, 20), want[5]),
                "{case}: left edge {:?}",
                at(0, 20)
            );
        }
    }

    /// v_ssdheader T13 (the drawing side): the controls are the frames
    /// client's rule for every measured row (GNOME 50.1's own Xwayland):
    /// window type, transiency and the Motif minimise/maximise bits change
    /// nothing; the Motif functions remove close; a fixed size (min == max on
    /// both axes) removes maximise; minimise always. Mutation M19: the old
    /// `Layout::allowed` (mutter's features) for drawing.
    #[test]
    fn the_controls_follow_the_frames_client_rule() {
        use Button::{Close, Maximize, Minimize};
        let l = Layout::parse("appmenu:minimize,maximize,close");
        let hints = |min: (u32, u32), max: (u32, u32)| {
            vec![
                (1 << 4) | (1 << 5),
                0,
                0,
                0,
                0,
                min.0,
                min.1,
                max.0,
                max.1,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ]
        };
        let fixed = hints((400, 240), (400, 240));
        let one_axis = hints((400, 100), (400, 900));
        let functions = |f: u32| vec![1, f, 0, 0, 0];
        let all3 = vec![Minimize, Maximize, Close];
        for (what, kind, motif, normal, want) in [
            ("plain", None, vec![], vec![], all3.clone()),
            ("DIALOG", Some("dialog"), vec![], vec![], all3.clone()),
            ("UTILITY", Some("utility"), vec![], vec![], all3.clone()),
            (
                "Motif without minimise",
                None,
                functions(MWM_FUNC_MOVE | MWM_FUNC_RESIZE | MWM_FUNC_MAXIMIZE | MWM_FUNC_CLOSE),
                vec![],
                all3.clone(),
            ),
            (
                "Motif without maximise",
                None,
                functions(MWM_FUNC_ALL | MWM_FUNC_MAXIMIZE),
                vec![],
                all3.clone(),
            ),
            (
                "Motif without close",
                None,
                functions(MWM_FUNC_ALL | MWM_FUNC_CLOSE),
                vec![],
                vec![Minimize, Maximize],
            ),
            (
                "Motif with only CLOSE",
                None,
                functions(MWM_FUNC_CLOSE),
                vec![],
                all3.clone(),
            ),
            (
                "fixed size",
                None,
                vec![],
                fixed.clone(),
                vec![Minimize, Close],
            ),
            (
                "fixed DIALOG",
                Some("dialog"),
                vec![],
                fixed.clone(),
                vec![Minimize, Close],
            ),
            (
                "one fixed axis",
                None,
                vec![],
                one_axis.clone(),
                all3.clone(),
            ),
        ] {
            let d = decide(kind, &motif, None, false, &normal);
            assert_eq!(l.shown(&d).right, want, "{what}: {d:?}");
            assert!(l.shown(&d).left.is_empty(), "{what}: appmenu draws nothing");
        }
    }

    /// Whether fontconfig gives DejaVu Sans for "DejaVu Sans" here (the
    /// fonts the header heights below were measured with on GNOME 50.1).
    fn dejavu_here() -> bool {
        match std::process::Command::new("fc-match")
            .args(["-f", "%{family}", "DejaVu Sans:bold"])
            .output()
        {
            Ok(o) => String::from_utf8_lossy(&o.stdout).contains("DejaVu Sans"),
            Err(_) => std::path::Path::new("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf")
                .exists(),
        }
    }

    /// v_ssdheader T5: the title bar is `max(37, max(30, L) + 7)` for the
    /// title line L of the system font at weight 700, 96 x text-scaling dpi,
    /// unhinted metrics, one line (GtkLabel's single-line mode): DejaVu Sans
    /// Bold L = 18/32/35/38/47 at 11/20/22/24/30 pt and 22/26/35 at
    /// 120/144/192 dpi for 11 pt, so H = 37/39/42/45/54 and 37/37/42 (R: 37
    /// at 11 pt, 45 at 24 pt for ASCII, newline, tab and long titles, 42 at
    /// 192 dpi). Mutations M7 (hint metrics left at cairo's default: 30 pt
    /// gives 48), M8 (dpi fixed at 96: 192 dpi gives 37) and M13 (no
    /// single-paragraph mode: the newline title is two lines).
    #[test]
    fn the_header_height_follows_the_title_line_height() {
        assert_eq!(header_height(18), 37);
        assert_eq!(header_height(29), 37);
        assert_eq!(header_height(31), 38);
        assert_eq!(header_height(38), 45);
        let Ok(p) = Painter::load(true, false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        if !dejavu_here() {
            eprintln!("skipped: fontconfig has no DejaVu Sans here");
            return;
        }
        for (pt, line, h) in [
            (11, 18, 37),
            (20, 32, 39),
            (22, 35, 42),
            (24, 38, 45),
            (30, 47, 54),
        ] {
            let desc = format!("DejaVu Sans {pt}");
            assert_eq!(p.title_line(&desc, 96.0, "xlogo"), line, "{pt} pt");
            assert_eq!(
                header_height(p.title_line(&desc, 96.0, "xlogo")),
                h,
                "{pt} pt"
            );
        }
        for (dpi, line, h) in [(120.0, 22, 37), (144.0, 26, 37), (192.0, 35, 42)] {
            let l = p.title_line("DejaVu Sans 11", dpi, "xlogo");
            assert_eq!(l, line, "{dpi} dpi");
            assert_eq!(header_height(l), h, "{dpi} dpi");
        }
        // the weight word of the description is replaced by 700
        assert_eq!(p.title_line("DejaVu Sans Light 24", 96.0, "xlogo"), 38);
        assert_eq!(
            p.title_line("DejaVu Sans 11", 96.0, ""),
            18,
            "an empty title"
        );
        let long = "x".repeat(440);
        for title in ["first\nsecond", "a\tb", long.as_str()] {
            assert_eq!(
                p.title_line("DejaVu Sans 24", 96.0, title),
                38,
                "{title:?}: one line"
            );
        }
    }

    #[test]
    fn backdrop_shadow_is_lighter_and_has_the_css_values() {
        let a = shadow_spec(true);
        let b = shadow_spec(false);
        assert!(b.alpha < a.alpha && b.ring < a.ring && b.blur < a.blur);
        assert!((a.blur - 9.0).abs() < f64::EPSILON);
        assert!((b.blur - 6.0).abs() < f64::EPSILON);
        // the pad covers the rendered field (4 sigma + the 1 px ring)
        assert!(f64::from(SHADOW_PAD) >= 4.0 * a.sigma + 1.0);
        // and the stylesheet's own, above S = 1: nothing is cut off at its end
        for active in [true, false] {
            let end = f64::from(SHADOW_PAD) * 2.0;
            assert!(shadow_opacity(active, 2.0, end) * 255.0 < 0.5);
        }
    }

    #[test]
    fn rounded_sdf_matches_the_window_shape() {
        assert!(rounded_sdf(50.0, 50.0, 100.0, 100.0, 15.0) < 0.0);
        assert!((rounded_sdf(50.0, 0.0, 100.0, 100.0, 15.0) - 0.0).abs() < 1e-9);
        assert!((rounded_sdf(50.0, -3.0, 100.0, 100.0, 15.0) - 3.0).abs() < 1e-9);
        // the corner is 15 px in from the square corner
        assert!(rounded_sdf(1.0, 1.0, 100.0, 100.0, 15.0) > 0.0);
        assert!(rounded_sdf(15.0, 15.0, 100.0, 100.0, 15.0) < 0.0);
    }

    #[test]
    fn content_rows_move_to_the_surface_stride() {
        // 3x2 content at (1,1) in a 5x4 surface, stride 20 bytes
        let mut buf = vec![0xeeu8; 5 * 4 * 4];
        let base = 6 * 4;
        // the X server wrote the content packed: row 0 = 1,2,3; row 1 = 4,5,6
        for (i, v) in [1u8, 2, 3, 4, 5, 6].iter().enumerate() {
            buf[base + i * 4] = *v;
        }
        arrange_content(&mut buf, base, 5, (3, 2), 1, true, None, (0.0, 0.0));
        for (row, vals) in [[1u8, 2, 3], [4, 5, 6]].iter().enumerate() {
            let start = (1 + row) * 5 * 4;
            // left margin transparent
            assert_eq!(&buf[start..start + 4], &[0, 0, 0, 0]);
            for (px, v) in vals.iter().enumerate() {
                let p = start + (1 + px) * 4;
                assert_eq!(buf[p], *v, "row {row} px {px}");
                assert_eq!(buf[p + 3], 0xff, "alpha row {row} px {px}");
            }
            // right margin transparent
            assert_eq!(&buf[start + 4 * 4..start + 5 * 4], &[0, 0, 0, 0]);
        }
    }

    #[test]
    fn the_bounding_mask_keeps_only_the_shape_inside_the_content_margins() {
        // A 4x3 content at the top of a framed buffer, with the left margin
        // in X pixels (1 at S = 1, 2 at S = 2): the mask is in content
        // coordinates, so the margin translation must not shift it.
        for m in [1usize, 2] {
            let (cw, ch) = (4usize, 3usize);
            let sw = cw + 2 * m;
            let buf_len = sw * ch * 4;
            let base = m * 4;
            let mut buf = vec![0xeeu8; buf_len];
            for i in 0..cw * ch {
                let px = [(i + 1) as u8, 0, 0, 0xff];
                buf[base + i * 4..base + i * 4 + 4].copy_from_slice(&px);
            }
            // row 0 keeps x=1..3, row 1 keeps x=0..2, row 2 keeps nothing
            let region = super::shape::Region::from_rects([
                super::shape::Rect::new(1, 0, 2, 1),
                super::shape::Rect::new(0, 1, 2, 1),
            ]);
            arrange_content(
                &mut buf,
                base,
                sw as u16,
                (cw as u16, ch as u16),
                m as u16,
                true,
                Some(&region),
                (0.0, 0.0),
            );
            let at = |x: usize, y: usize| -> [u8; 4] {
                buf[(y * sw + x) * 4..][..4].try_into().unwrap()
            };
            for y in 0..ch {
                assert_eq!(at(0, y), [0, 0, 0, 0], "left margin, row {y}");
                assert_eq!(at(sw - 1, y), [0, 0, 0, 0], "right margin, row {y}");
            }
            assert_eq!(at(m, 0), [0, 0, 0, 0]);
            assert_eq!(at(m + 1, 0), [2, 0, 0, 0xff]);
            assert_eq!(at(m + 2, 0), [3, 0, 0, 0xff]);
            assert_eq!(at(m + 3, 0), [0, 0, 0, 0]);
            assert_eq!(at(m, 1), [5, 0, 0, 0xff]);
            assert_eq!(at(m + 1, 1), [6, 0, 0, 0xff]);
            assert_eq!(at(m + 2, 1), [0, 0, 0, 0]);
            for x in 0..cw {
                assert_eq!(at(m + x, 2), [0, 0, 0, 0], "row 2 px {x}");
            }
        }
    }
}
