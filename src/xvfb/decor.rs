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

/// Adwaita header height in logical pixels (the GNOME 50 metric is measured
/// in M3; this is the design's value until then; R's frame header is 39,
/// README-margins.md).
pub const HEADER_HEIGHT: i32 = 46;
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
}

/// `xdg_toplevel_state` 5 (TILED_LEFT) as a [`FrameGeom::tiles`] bit.
pub const TILE_LEFT: u8 = 1;
/// `xdg_toplevel_state` 6 (TILED_RIGHT).
pub const TILE_RIGHT: u8 = 2;
/// `xdg_toplevel_state` 7 (TILED_TOP).
pub const TILE_TOP: u8 = 4;
/// `xdg_toplevel_state` 8 (TILED_BOTTOM).
pub const TILE_BOTTOM: u8 = 8;

impl FrameGeom {
    pub const NONE: FrameGeom = FrameGeom {
        header: 0,
        left: 0,
        right: 0,
        top: 0,
        bottom: 0,
        tiles: 0,
    };
    pub const ADWAITA: FrameGeom = FrameGeom {
        header: HEADER_HEIGHT,
        left: RESIZE_MARGIN,
        right: RESIZE_MARGIN,
        top: RESIZE_MARGIN,
        bottom: RESIZE_MARGIN,
        tiles: 0,
    };

    /// The Adwaita frame of a window tiled on `tiles`: the margin drops on
    /// the tiled edges (the content reaches the screen edge there) and the
    /// corners touching them are square; the header and the other margins
    /// stay.
    pub fn framed(tiles: u8) -> FrameGeom {
        let m = |edge: u8| if tiles & edge != 0 { 0 } else { RESIZE_MARGIN };
        FrameGeom {
            header: HEADER_HEIGHT,
            left: m(TILE_LEFT),
            right: m(TILE_RIGHT),
            top: m(TILE_TOP),
            bottom: m(TILE_BOTTOM),
            tiles,
        }
    }

    pub fn is_framed(self) -> bool {
        self.header > 0 || self.left > 0 || self.right > 0 || self.top > 0 || self.bottom > 0
    }

    /// The four corner radii of the visible window: top left, top right,
    /// bottom left, bottom right. 0 where the corner touches a tiled edge
    /// (a native tiled window's square flush corner), `radius` elsewhere.
    pub fn corner_radii(self, radius: f64) -> (f64, f64, f64, f64) {
        let square = |edges: u8| (self.tiles & edges != 0).then_some(0.0);
        (
            square(TILE_LEFT | TILE_TOP).unwrap_or(radius),
            square(TILE_RIGHT | TILE_TOP).unwrap_or(radius),
            square(TILE_LEFT | TILE_BOTTOM).unwrap_or(radius),
            square(TILE_RIGHT | TILE_BOTTOM).unwrap_or(radius),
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
    /// with the invisible resize margins outside it.
    pub fn window_size(self, content: (u16, u16)) -> (u16, u16) {
        let hh = self.header.max(0) as u32;
        (
            content.0,
            (u32::from(content.1) + hh).min(u32::from(u16::MAX)) as u16,
        )
    }

    /// The window rectangle around a content rectangle: the content's origin,
    /// moved up by the header; the resize margins lie outside it.
    pub fn window_rect(self, x: i32, y: i32, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let hh = self.header.max(0);
        (
            x,
            y.saturating_sub(hh),
            w.max(0),
            h.saturating_add(hh).max(0),
        )
    }

    /// The content rectangle inside a window rectangle (the inverse of
    /// [`Self::window_rect`]).
    pub fn window_content_rect(self, x: i32, y: i32, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let hh = self.header.max(0);
        (
            x,
            y.saturating_add(hh),
            w.max(0),
            h.saturating_sub(hh).max(0),
        )
    }

    /// Where the visible frame's outer corner (the header's top left, the
    /// xdg window geometry's origin) is inside the surface: the left and top
    /// margins.
    pub fn frame_origin(self) -> (i32, i32) {
        (self.left.max(0), self.top.max(0))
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
}

/// The window types that get a frame (section 5.1). The names are
/// `_NET_WM_WINDOW_TYPE` atom names without the prefix, lowercased; `None` is
/// an untyped window (framed, like `NORMAL`).
pub fn frame_type_ok(kind: Option<&str>) -> bool {
    match kind {
        None => true,
        Some("normal" | "dialog" | "utility" | "toolbar" | "untyped" | "unknown") => true,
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

/// What the frame may do, from `_MOTIF_WM_HINTS.functions` (absent = all).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Decision {
    pub framed: bool,
    pub why: Why,
    pub move_: bool,
    pub resize: bool,
    pub close: bool,
    pub minimize: bool,
    pub maximize: bool,
}

impl Decision {
    const NONE: Decision = Decision {
        framed: false,
        why: Why::WindowType,
        move_: false,
        resize: false,
        close: false,
        minimize: false,
        maximize: false,
    };

    /// Takes the buttons and drag handles from the window's features
    /// (`wmstate::features`, mutter's `recalc_features`), not from Motif
    /// alone: a fixed-size or minimise-less window loses the buttons its
    /// `_NET_WM_ALLOWED_ACTIONS` does not name, as GNOME's own frame does.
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

/// The section 5.1 decision table. `motif` is `_MOTIF_WM_HINTS` as 32-bit
/// values (empty: none), `gtk_extents` a present `_GTK_FRAME_EXTENTS`, and
/// `no_input` WM_HINTS `input == False` without `WM_TAKE_FOCUS`.
pub fn decide(
    kind: Option<&str>,
    motif: &[u32],
    gtk_extents: Option<[i32; 4]>,
    no_input: bool,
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
    let funcs = if flags & MWM_HINTS_FUNCTIONS != 0 && motif.len() >= 2 {
        motif[1]
    } else {
        u32::MAX
    };
    let all = funcs == u32::MAX || funcs & MWM_FUNC_ALL != 0;
    let may = |bit: u32| all || funcs & bit != 0;
    Decision {
        framed: true,
        why: Why::Normal,
        move_: may(MWM_FUNC_MOVE),
        resize: may(MWM_FUNC_RESIZE),
        close: may(MWM_FUNC_CLOSE),
        minimize: may(MWM_FUNC_MINIMIZE),
        maximize: may(MWM_FUNC_MAXIMIZE),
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

/// A header button. `Menu` is GNOME's window menu (`appmenu`/`menu` in
/// `button-layout`); `Spacer` takes room but draws nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Button {
    Close,
    Minimize,
    Maximize,
    Menu,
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
                    "appmenu" | "menu" | "icon" => Some(Button::Menu),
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

    /// The buttons the frame's hints allow, in layout order.
    pub fn allowed(&self, d: &Decision) -> Layout {
        let keep = |b: Button| match b {
            Button::Close => d.close,
            Button::Minimize => d.minimize,
            Button::Maximize => d.maximize,
            Button::Menu | Button::Spacer => true,
        };
        Layout {
            left: self.left.iter().copied().filter(|b| keep(*b)).collect(),
            right: self.right.iter().copied().filter(|b| keep(*b)).collect(),
        }
    }
}

/// The Adwaita header metrics of one GNOME version and colour scheme. The
/// GNOME 50 row is measured in M3 (design section 10 decision 4); these are
/// the design's starting values.
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    pub height: i32,
    /// The frame's invisible resize margin (settings/look, M3).
    #[allow(dead_code)]
    pub margin: i32,
    pub radius: f64,
    /// The visible window-control circle (Adwaita `> image`, 24 px).
    pub button: f64,
    /// The clickable control around it (24 px + 2*5 px padding, 34 px).
    pub control: f64,
    pub icon: f64,
    pub pad: f64,
    pub spacing: f64,
    pub title_pt: f64,
    pub title_weight: f64,
    pub bg_active: [f64; 4],
    pub bg_backdrop: [f64; 4],
    pub fg_active: [f64; 4],
    pub fg_backdrop: [f64; 4],
    pub border: [f64; 4],
    pub close_hover: [f64; 4],
    /// GNOME's accent colour (M3); kept in the table for the measured look.
    #[allow(dead_code)]
    pub accent: [f64; 4],
}

const fn rgba(r: u8, g: u8, b: u8, a: f64) -> [f64; 4] {
    [r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0, a]
}

impl Metrics {
    pub fn adwaita(_gnome_major: u32, dark: bool) -> Metrics {
        // Yaru's libadwaita 1.9.1 override (the theme of the GNOME 50.1
        // test session), `default-light.css`/`default-dark.css`:
        // light headerbar #fafafa active and backdrop, fg #3d3d3d;
        // dark active #393939, backdrop #2c2c2c, fg #f7f7f7.  Backdrop is
        // `headerbar:backdrop > windowhandle { filter: opacity(.5) }`, i.e.
        // the 50 % foreground below, not a second hand-picked colour.
        let (bg_active, bg_backdrop, fg, fg_back) = if dark {
            (
                rgba(0x2c, 0x2c, 0x2c, 1.0),
                rgba(0x2c, 0x2c, 0x2c, 1.0),
                rgba(0xf7, 0xf7, 0xf7, 1.0),
                rgba(0xf7, 0xf7, 0xf7, 0.50),
            )
        } else {
            (
                rgba(0xfa, 0xfa, 0xfa, 1.0),
                rgba(0xfa, 0xfa, 0xfa, 1.0),
                rgba(0x3d, 0x3d, 0x3d, 1.0),
                rgba(0x3d, 0x3d, 0x3d, 0.50),
            )
        };
        Metrics {
            height: HEADER_HEIGHT,
            margin: RESIZE_MARGIN,
            // libadwaita 1.9.1 `headerbar { min-height: 46px }`,
            // `windowcontrols > button { min-width: 24px; padding: 5px }`,
            // `windowcontrols { border-spacing: 3px }`,
            // `headerbar > windowhandle > box { padding: 6px 7px 7px 7px }`,
            // measured from the native Adw window's top row on GNOME 50.1:
            // the first opaque pixel is 14 px in at y=0, i.e. the CSS
            // `--window-radius: 15px` (the earlier "10" came from a crop
            // that was 14 px off); `.title { font-weight: bold }`
            radius: 15.0,
            button: 24.0,
            control: 34.0,
            icon: 16.0,
            pad: 7.0,
            spacing: 3.0,
            title_pt: 11.0,
            title_weight: 700.0,
            bg_active,
            bg_backdrop,
            fg_active: fg,
            fg_backdrop: fg_back,
            border: if dark {
                rgba(0xff, 0xff, 0xff, 0.10)
            } else {
                rgba(0x00, 0x00, 0x00, 0.08)
            },
            close_hover: rgba(0xc0, 0x1c, 0x28, 1.0),
            accent: rgba(0x35, 0x84, 0xe4, 1.0),
        }
    }
}

/// What the header shows.
#[derive(Clone, Debug)]
pub struct HeaderState {
    pub title: String,
    /// The window has the desktop's keyboard focus.
    pub active: bool,
    pub dark: bool,
    pub layout: Layout,
    /// The pointer is over this button (null when not on a button).
    pub hover: Option<Button>,
    /// This button is held down.
    pub pressed: Option<Button>,
    /// The titlebar font description from GNOME (`titlebar-font`), when the
    /// user's setting overrides the system font.
    pub font: Option<String>,
    /// The window's tiled states (`TILE_*`): a top corner touching a tiled
    /// edge is drawn square.
    pub tiles: u8,
}

impl Default for HeaderState {
    fn default() -> Self {
        HeaderState {
            title: String::new(),
            active: true,
            dark: false,
            layout: Layout::default(),
            hover: None,
            pressed: None,
            font: None,
            tiles: 0,
        }
    }
}

/// The rectangle of each drawn button in surface coordinates, left to right
/// order: (button, x, y, w, h).
pub fn button_rects(
    m: &Metrics,
    surface_w: f64,
    layout: &Layout,
) -> Vec<(Button, f64, f64, f64, f64)> {
    let mut out = Vec::with_capacity(layout.left.len() + layout.right.len());
    // `windowcontrols > button { min-width: 24px; padding: 5px }` makes the
    // clickable control 34 px and the visible circle 24 px; `border-spacing:
    // 3px` then gives the native 37 px pitch.  GTK snaps the circle to
    // half-pixels (native columns 685..708 at width 720), hence the +0.5.
    let y = ((f64::from(m.height) - m.control) / 2.0).round();
    let mut x = m.pad + 0.5;
    for &b in &layout.left {
        out.push((b, x, y, m.control, m.control));
        x += m.control + m.spacing;
    }
    let mut x = surface_w - m.pad - m.control + 0.5;
    for &b in layout.right.iter().rev() {
        out.push((b, x, y, m.control, m.control));
        x -= m.control + m.spacing;
    }
    out.sort_by(|a, b| a.1.total_cmp(&b.1));
    out
}

/// The button under a surface point, if any.
pub fn hit_button(m: &Metrics, surface_w: f64, layout: &Layout, p: (f64, f64)) -> Option<Button> {
    button_rects(m, surface_w, layout)
        .into_iter()
        .find(|&(_, x, y, w, h)| p.0 >= x && p.0 < x + w && p.1 >= y && p.1 < y + h)
        .map(|(b, ..)| b)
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

/// cairo + pango + gobject, opened by `dlopen` at start. Every symbol is
/// resolved once; a missing library or symbol is an error the caller logs and
/// turns into "frames without titles" (geometry and input still work).
pub struct Painter {
    metrics: Metrics,
    dark: bool,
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
    g_object_unref: unsafe extern "C" fn(*mut c_void),
    /// How many headers were painted (tests: the warm-up).
    #[cfg(test)]
    paints: std::cell::Cell<u32>,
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
    /// Loads cairo/pango and picks the Adwaita metrics.
    pub fn load(dark: bool) -> Result<Painter, String> {
        let painter = Self::open(dark)?;
        // fontconfig, pango, cairo and the default title face load at the
        // first paint (5.7-7.4 ms measured at a run's first map): done now,
        // before any map (v_firstframe A4b)
        painter.warm(None);
        Ok(painter)
    }

    /// Paints one header into a scratch buffer with the title font `font`
    /// (None: the default one), so the first header painted with it does not
    /// load it: 400 logical px wide at the painter's scale.
    pub fn warm(&self, font: Option<&str>) {
        let scale = self.scale.max(1.0);
        let width = (400.0 * scale).round() as u16;
        let height = (f64::from(HEADER_HEIGHT) * scale).round() as u16;
        let stride = usize::from(width) * 4;
        let mut scratch = vec![0u8; stride * usize::from(height)];
        let st = HeaderState {
            title: "xwlbridge".into(),
            font: font.map(str::to_owned),
            ..HeaderState::default()
        };
        self.paint(&mut scratch, width, height, stride, &st);
    }

    fn open(dark: bool) -> Result<Painter, String> {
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
                metrics: Metrics::adwaita(50, dark),
                dark,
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
                g_object_unref: symbol(&gobject, "g_object_unref")?,
                cairo,
                pango,
                gobject,
                #[cfg(test)]
                paints: std::cell::Cell::new(0),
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

    #[allow(dead_code)] // settings/look changes (M3)
    pub fn set_metrics(&mut self, m: Metrics) {
        self.metrics = m;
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
        let m = if st.dark == self.dark {
            self.metrics
        } else {
            Metrics::adwaita(50, st.dark)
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
            // against an edge there — and a square bottom (the header joins
            // the content); outside the radius is transparent.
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
            let (bg, fg) = if st.active {
                (m.bg_active, m.fg_active)
            } else {
                (m.bg_backdrop, m.fg_backdrop)
            };
            (self.set_operator)(cr, CAIRO_OPERATOR_SOURCE);
            (self.set_source_rgba)(cr, bg[0], bg[1], bg[2], bg[3]);
            (self.fill)(cr);
            // 1 px border while active
            if st.active {
                (self.set_operator)(cr, CAIRO_OPERATOR_OVER);
                (self.set_source_rgba)(cr, m.border[0], m.border[1], m.border[2], m.border[3]);
                (self.set_line_width)(cr, 1.0);
                (self.new_sub_path)(cr);
                (self.move_to)(cr, tl, 0.5);
                (self.line_to)(cr, w - tr, 0.5);
                (self.curve_to)(cr, w - tr + K * tr, 0.5, w - 0.5, tr - K * tr, w - 0.5, tr);
                (self.line_to)(cr, w - 0.5, h);
                (self.line_to)(cr, 0.5, h);
                (self.line_to)(cr, 0.5, tl);
                (self.curve_to)(cr, 0.5, tl - K * tl, tl - K * tl, 0.5, tl, 0.5);
                (self.stroke)(cr);
            }

            let layout = st.layout.allowed(&Decision {
                framed: true,
                why: Why::Normal,
                move_: true,
                resize: true,
                close: true,
                minimize: true,
                maximize: true,
            });
            let rects = button_rects(&m, w, &layout);
            for &(b, bx, by, bw, bh) in &rects {
                if matches!(b, Button::Spacer) {
                    continue;
                }
                let hovered = st.hover == Some(b);
                let pressed = st.pressed == Some(b);
                // libadwaita's windowcontrols draw a 24 px circle always
                // (`currentColor 10%`), 15% on hover and 30% when active;
                // close turns red on hover
                let color = if b == Button::Close && (hovered || pressed) {
                    m.close_hover
                } else if pressed {
                    [fg[0], fg[1], fg[2], 0.30]
                } else if hovered {
                    [fg[0], fg[1], fg[2], 0.15]
                } else {
                    [fg[0], fg[1], fg[2], 0.10]
                };
                (self.set_operator)(cr, CAIRO_OPERATOR_OVER);
                (self.set_source_rgba)(cr, color[0], color[1], color[2], color[3]);
                let (cx, cy) = (bx + bw / 2.0, by + bh / 2.0);
                (self.new_sub_path)(cr);
                (self.arc)(cr, cx, cy, m.button / 2.0, 0.0, 2.0 * std::f64::consts::PI);
                (self.fill)(cr);
                let glyph = if b == Button::Close && (hovered || pressed) {
                    [1.0, 1.0, 1.0, 1.0]
                } else {
                    fg
                };
                self.glyph(cr, b, cx, cy, m.icon, glyph);
            }
            // `headerbar { box-shadow: inset 0 -1px headerbar-shade }`
            (self.set_operator)(cr, CAIRO_OPERATOR_OVER);
            let shade = if st.dark {
                [0.0, 0.0, 0.0, 0.36]
            } else {
                [0.0, 0.0, 0.0, 0.12]
            };
            (self.set_source_rgba)(cr, shade[0], shade[1], shade[2], shade[3]);
            (self.rectangle)(cr, 0.0, h - 1.0, w, 1.0);
            (self.fill)(cr);

            // Title: GtkHeaderBar centres it in the *window*, so the
            // available band is between the left/right button groups (plus
            // the CSS 6 px box margin and 12 px title padding) but the text
            // is centred at `w / 2`, not at the band's centre (measured on
            // the native header: 'xterm' ink 330..389 in a 720 px window).
            let left_group = rects.iter().filter(|r| r.1 < w / 2.0).map(|r| r.1 + r.3);
            let right_group = rects.iter().filter(|r| r.1 >= w / 2.0).map(|r| r.1);
            let left_end = left_group.fold(0.0f64, f64::max) + 6.0 + 12.0;
            let right_start = right_group.fold(w, f64::min) - 6.0 - 12.0;
            let tw = (right_start - left_end).max(10.0);
            // The titlebar font from GNOME (`titlebar-font` /
            // `titlebar-uses-system-font` + `font-name`), already carrying
            // Bold; the design's Cantarell only when no setting arrived.
            let font = st.font.clone().unwrap_or_else(|| {
                if m.title_weight >= 600.0 {
                    format!("Cantarell Bold {}", m.title_pt)
                } else {
                    format!("Cantarell {}", m.title_pt)
                }
            });
            let font = CString::new(font).unwrap_or_default();
            let desc = (self.font_description_from_string)(font.as_ptr());
            let pl = (self.pango_create_layout)(cr);
            if !desc.is_null() && !pl.is_null() {
                (self.layout_set_font_description)(pl, desc);
                (self.layout_set_text)(
                    pl,
                    st.title.as_ptr().cast::<c_char>(),
                    st.title.len().min(i32::MAX as usize) as c_int,
                );
                (self.layout_set_ellipsize)(pl, PANGO_ELLIPSIZE_END);
                (self.layout_set_width)(pl, (tw * PANGO_SCALE as f64) as c_int);
                (self.layout_set_alignment)(pl, PANGO_ALIGN_CENTER);
                let mut ink = PangoRectangle::default();
                let mut logical = PangoRectangle::default();
                (self.layout_get_pixel_extents)(pl, &mut ink, &mut logical);
                let _ = ink;
                let ty = (h - f64::from(logical.height)) / 2.0;
                (self.set_operator)(cr, CAIRO_OPERATOR_OVER);
                (self.set_source_rgba)(cr, fg[0], fg[1], fg[2], fg[3]);
                (self.move_to)(cr, (w - tw) / 2.0, ty);
                (self.pango_show_layout)(cr, pl);
            }
            if !pl.is_null() {
                (self.g_object_unref)(pl.cast::<c_void>());
            }
            if !desc.is_null() {
                (self.font_description_free)(desc);
            }

            (self.surface_flush)(surface);
            (self.surface_mark_dirty)(surface);
            (self.destroy)(cr);
            (self.surface_destroy)(surface);
        }
    }

    /// One symbolic glyph, centred at `(cx, cy)` and `size` px across.
    ///
    /// The shapes are the Yaru (Ubuntu's Adwaita) 16 px symbolic icons the
    /// native header uses -- `window-close-symbolic` (a filled 10-point
    /// outline), `window-minimize-symbolic` (a filled 8x1 bar) and
    /// `window-maximize-symbolic` (an 8x8 outline, even-odd) -- mapped from
    /// the icon's 16 px viewBox, not hand-tuned strokes.  That is why the
    /// glyph ink now matches GTK's instead of being a thinner approximation.
    unsafe fn glyph(&self, cr: Cairo, b: Button, cx: f64, cy: f64, size: f64, color: [f64; 4]) {
        let s = size / 16.0;
        let ox = cx - size / 2.0;
        let oy = cy - size / 2.0;
        let x = |v: f64| ox + v * s;
        let y = |v: f64| oy + v * s;
        unsafe {
            (self.set_source_rgba)(cr, color[0], color[1], color[2], color[3]);
            match b {
                Button::Close => {
                    // Yaru `window-close-symbolic.svg` outline verbatim
                    let pts = [
                        (4.795, 3.912),
                        (3.912, 4.795),
                        (4.059, 4.941),
                        (7.117, 8.0),
                        (4.060, 11.059),
                        (3.913, 11.205),
                        (4.796, 12.088),
                        (4.942, 11.941),
                        (8.000, 8.883),
                        (11.059, 11.941),
                        (11.205, 12.088),
                        (12.088, 11.205),
                        (11.941, 11.059),
                        (8.883, 8.0),
                        (11.941, 4.941),
                        (12.088, 4.795),
                        (11.205, 3.912),
                        (11.059, 4.059),
                        (8.000, 7.117),
                        (4.941, 4.059),
                    ];
                    (self.set_fill_rule)(cr, 0); // CAIRO_FILL_RULE_WINDING
                    (self.new_sub_path)(cr);
                    (self.move_to)(cr, x(pts[0].0), y(pts[0].1));
                    for (px, py) in &pts[1..] {
                        (self.line_to)(cr, x(*px), y(*py));
                    }
                    (self.close_path)(cr);
                    (self.fill)(cr);
                }
                Button::Minimize => {
                    // Yaru `window-minimize-symbolic.svg`: `m4 10v1h8v-1z`,
                    // an 8x1 bar (the old 2 px rectangle was visibly thick).
                    (self.set_fill_rule)(cr, 0);
                    (self.new_sub_path)(cr);
                    (self.rectangle)(cr, x(4.0), y(10.0), x(12.0) - x(4.0), y(11.0) - y(10.0));
                    (self.fill)(cr);
                }
                Button::Maximize => {
                    (self.set_fill_rule)(cr, CAIRO_FILL_RULE_EVEN_ODD);
                    (self.new_sub_path)(cr);
                    (self.rectangle)(cr, x(4.0), y(4.0), x(12.0) - x(4.0), y(12.0) - y(4.0));
                    (self.rectangle)(cr, x(5.0), y(5.0), x(11.0) - x(5.0), y(11.0) - y(5.0));
                    (self.fill)(cr);
                }
                Button::Menu => {
                    // `open-menu-symbolic`: three 1 px bars, 8 px wide
                    (self.set_fill_rule)(cr, 0);
                    for i in -1..=1 {
                        let yy = 8.0 + f64::from(i) * 3.0;
                        (self.new_sub_path)(cr);
                        (self.rectangle)(cr, x(4.0), y(yy - 0.5), x(12.0) - x(4.0), s);
                    }
                    (self.fill)(cr);
                }
                Button::Spacer => {}
            }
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
    let _ = paint_shadow_at(
        pixels, width, height, stride, active, geom, radius, SHADOW_PAD,
    );
}

/// Paints the drop shadow in X pixels at scale `S`: the buffer is the logical
/// shadow box times S and `geom`/`radius` are in X pixels, so its ring is
/// crisp under a logical viewport destination (no 1x stretch).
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
    let _ = paint_shadow_at(
        pixels,
        width,
        height,
        stride,
        active,
        geom,
        radius,
        SHADOW_PAD.saturating_mul(scale.max(1) as i32),
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_shadow_at(
    pixels: &mut [u8],
    width: u16,
    height: u16,
    stride: usize,
    active: bool,
    geom: FrameGeom,
    radius: f64,
    pad: i32,
) -> usize {
    let (bw, bh) = (width as usize, height as usize);
    if bw == 0 || bh == 0 || stride < bw * 4 || pixels.len() < stride * bh {
        return 0;
    }
    let pad = f64::from(pad);
    let l = f64::from(geom.left.max(0));
    let t = f64::from(geom.top.max(0));
    let r = f64::from(geom.right.max(0));
    let b = f64::from(geom.bottom.max(0));
    let (ww, wh) = (bw as f64 - 2.0 * pad - l - r, bh as f64 - 2.0 * pad - t - b);
    if ww <= 1.0 || wh <= 1.0 {
        return 0;
    }
    let radii = geom.corner_radii(radius);
    let spec = shadow_spec(active);
    let cut = 4.0 * spec.sigma + 2.0;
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
    let left_end = ((x0 + rmax).ceil() as usize).min(bw);
    let right_start = ((x1 - rmax).floor().max(0.0) as usize).min(bw);
    let mut evaluated = 0;
    for y in ys..ye {
        let row = y * stride;
        let py = y as f64 + 0.5 - y0;
        let ranges = if py < 0.0 || py >= wh {
            [(xs, xe), (0, 0)]
        } else {
            [(xs, left_end.min(xe)), (right_start.max(left_end), xe)]
        };
        for (start, end) in ranges {
            for x in start..end {
                let i = row + x * 4;
                // the parent covers the window; only the outside is ours
                let px = x as f64 + 0.5 - x0;
                evaluated += 1;
                let d = rounded_sdf_corners(px, py, ww, wh, radii);
                if d <= 0.0 || d > cut {
                    continue;
                }
                // a crisp 1 px band just outside the shape (the CSS
                // `0 0 0 1px` ring): full at the first outside pixel, gone by
                // the second
                let ring = spec.ring * (1.5 - d).clamp(0.0, 1.0);
                // the measured blurred field starts just outside that ring
                let blur = if d >= 1.0 {
                    spec.alpha * 0.5 * erfc(d / (spec.sigma * std::f64::consts::SQRT_2))
                } else {
                    0.0
                };
                let a = 1.0 - (1.0 - ring) * (1.0 - blur);
                let byte = (a * 255.0).round().clamp(0.0, 255.0) as u8;
                pixels[i] = 0;
                pixels[i + 1] = 0;
                pixels[i + 2] = 0;
                pixels[i + 3] = byte;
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
                FrameGeom::framed(TILE_LEFT),
                FrameGeom::framed(TILE_RIGHT),
                FrameGeom::framed(TILE_TOP),
                FrameGeom::framed(TILE_BOTTOM),
                FrameGeom::framed(TILE_LEFT | TILE_TOP | TILE_BOTTOM),
                FrameGeom::framed(TILE_LEFT | TILE_RIGHT | TILE_TOP | TILE_BOTTOM),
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

    #[test]
    fn tiling_drops_the_margin_and_squares_the_tiled_corners() {
        let m = Metrics::adwaita(50, false).radius;
        let g = FrameGeom::framed(TILE_LEFT | TILE_BOTTOM);
        // the tiled edges have no margin, the others keep the Adwaita one
        assert_eq!(g.left, 0);
        assert_eq!(g.bottom, 0);
        assert_eq!(g.right, RESIZE_MARGIN);
        assert_eq!(g.top, RESIZE_MARGIN);
        assert_eq!(g.header, HEADER_HEIGHT);
        // the corners touching a tiled edge are square: top left and bottom
        // left touch the left edge, bottom left and bottom right the floor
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
        let t = FrameGeom::framed(TILE_TOP);
        assert_eq!((t.top, t.frame_origin()), (0, (RESIZE_MARGIN, 0)));
        assert_eq!(t.content_origin(), (RESIZE_MARGIN, HEADER_HEIGHT));
        assert_eq!(
            t.hit((60.5, 0.5), (100, 100)),
            Hit::Border,
            "the header's dead top row"
        );
        assert_eq!(t.hit((60.5, 10.5), (100, 100)), Hit::Title);
        // the untiled frame keeps its rounded corners and margins
        let u = FrameGeom::ADWAITA;
        assert_eq!(u.corner_radii(m), (m, m, m, m));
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
    /// is 320 wide and a 46 px header plus 220 tall here (R's header is 39;
    /// the points are relative to the frame's edges, the header's points to
    /// the header's top and left edge).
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
        let m = Metrics::adwaita(50, false);
        let l = Layout::parse("appmenu:minimize,maximize,close");
        let rects = button_rects(&m, 400.0, &l);
        assert_eq!(rects.len(), 4);
        let close = rects.iter().find(|r| r.0 == Button::Close).unwrap();
        let p = (close.1 + 1.0, close.2 + 1.0);
        assert_eq!(hit_button(&m, 400.0, &l, p), Some(Button::Close));
        assert_eq!(hit_button(&m, 400.0, &l, (200.0, 10.0)), None);
    }

    #[test]
    fn buttons_match_libadwaita_geometry() {
        // Native GNOME 50.1 at width 720: circles at x 685..708, 648..671,
        // 611..634 (37 px pitch) -> centres 696.5/659.5/622.5, visible
        // diameter 24, clickable control 34 (`min-width 24` + `padding 5`),
        // right edge 720 - 7 (`headerbar` padding) = 713.
        let m = Metrics::adwaita(50, false);
        let l = Layout::parse(":minimize,maximize,close");
        let rects = button_rects(&m, 720.0, &l);
        let close = rects.iter().find(|r| r.0 == Button::Close).unwrap();
        assert_eq!(close.1, 679.0 + 0.5);
        assert_eq!(close.1 + close.3, 713.0 + 0.5);
        assert_eq!(close.2 + close.3 / 2.0, 23.0); // circle centre row (11..34)
        let max = rects.iter().find(|r| r.0 == Button::Maximize).unwrap();
        let min = rects.iter().find(|r| r.0 == Button::Minimize).unwrap();
        assert_eq!(max.1 - min.1, 37.0); // control 34 + border-spacing 3
        // the visible circle is inset 5 px in the control
        assert_eq!(min.1 + 5.0 + m.button, min.1 + m.control - 5.0);
        // and the left side mirrors it
        let left = button_rects(&m, 720.0, &Layout::parse("appmenu:minimize,close"));
        let menu = left.iter().find(|r| r.0 == Button::Menu).unwrap();
        assert_eq!(menu.1, 7.0 + 0.5);
        assert_eq!(menu.1 + 5.0, 12.0 + 0.5);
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
            let d = decide(kind, &[], None, false);
            assert_eq!(d.framed, framed, "{kind:?}");
            if framed {
                assert!(d.close && d.minimize && d.maximize && d.move_ && d.resize);
            }
        }
    }

    #[test]
    fn decision_motif_and_csd_and_input() {
        // decorations 0 (flags: functions|decorations, funcs all, decor 0)
        let d = decide(Some("normal"), &[3, 1, 0, 0, 0], None, false);
        assert!(!d.framed);
        assert_eq!(d.why, Why::MotifNoDecorations);
        // decorations 1, functions without close/maximize
        let funcs = MWM_FUNC_MOVE | MWM_FUNC_RESIZE | MWM_FUNC_MINIMIZE;
        let d = decide(Some("normal"), &[3, funcs, 1, 0, 0], None, false);
        assert!(d.framed && d.move_ && d.resize && d.minimize);
        assert!(!d.close && !d.maximize);
        // functions absent: everything
        let d = decide(Some("normal"), &[2, 0, 1, 0, 0], None, false);
        assert!(d.framed && d.close && d.maximize && d.move_);
        // client-side decorations win over the type
        let d = decide(Some("normal"), &[], Some([0, 0, 40, 0]), false);
        assert!(!d.framed);
        assert_eq!(d.why, Why::ClientSideDecorations);
        // WM_HINTS input false alone still gets a frame (xclock), as an X WM
        let d = decide(Some("normal"), &[], None, true);
        assert!(d.framed);
        // a frameless dialog whose parent is frameless (GIMP docks) inherits
        let d = decide(Some("dialog"), &[3, 1, 0, 0, 0], None, false);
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
        let l = Layout::parse("appmenu:minimize,maximize,close");
        assert_eq!(l.left, vec![Button::Menu]);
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
        let d = decide(
            Some("normal"),
            &[3, MWM_FUNC_MOVE | MWM_FUNC_RESIZE | MWM_FUNC_CLOSE, 1, 0, 0],
            None,
            false,
        );
        let a = l.allowed(&d);
        assert_eq!(a.right, vec![Button::Close]);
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
        let radius = Metrics::adwaita(50, false).radius;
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
    /// match within one level per channel.
    #[allow(clippy::too_many_arguments)]
    fn full_shadow(
        pixels: &mut [u8],
        width: u16,
        height: u16,
        stride: usize,
        active: bool,
        geom: FrameGeom,
        radius: f64,
        pad: i32,
    ) {
        let (bw, bh) = (width as usize, height as usize);
        let pad = f64::from(pad);
        let l = f64::from(geom.left.max(0));
        let t = f64::from(geom.top.max(0));
        let r = f64::from(geom.right.max(0));
        let b = f64::from(geom.bottom.max(0));
        let (ww, wh) = (bw as f64 - 2.0 * pad - l - r, bh as f64 - 2.0 * pad - t - b);
        let radii = geom.corner_radii(radius);
        let spec = shadow_spec(active);
        let cut = 4.0 * spec.sigma + 2.0;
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
                let a = 1.0 - (1.0 - ring) * (1.0 - blur);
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
            let pad = SHADOW_PAD * scale as i32;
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
                tiles: 0,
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
            full_shadow(&mut full, width, height, stride, true, geom, radius, pad);
            for (i, (a, b)) in banded.iter().zip(&full).enumerate() {
                assert!(
                    (i16::from(*a) - i16::from(*b)).abs() <= 1,
                    "surface {surface:?} at S {scale}: byte {i} is {a}, full paint has {b}"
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
            SHADOW_PAD,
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

    #[test]
    fn the_header_painter_is_warm_when_it_loads() {
        // v_firstframe A4b: the first header of a bridge run paid for loading
        // fontconfig, pango, cairo and the face (5.7-7.4 ms at its map); a
        // painter paints one scratch header when it loads, before any window
        let Ok(p) = Painter::load(false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        assert_eq!(p.paints(), 1, "one header painted at load");
    }

    #[test]
    fn painted_header_is_opaque_to_the_right_edge() {
        let Ok(p) = Painter::load(false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        let (w, h, stride) = (720u16, 46u16, 720usize * 4);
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
        let Ok(mut p) = Painter::load(false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        p.set_scale(2.0);
        let (w, h, stride) = (1440u16, 92u16, 1440usize * 4);
        let mut px = vec![0u8; stride * usize::from(h)];
        let st = HeaderState {
            title: "xterm".into(),
            ..HeaderState::default()
        };
        p.paint(&mut px, w, h, stride, &st);
        // the physical buffer is filled to its right/bottom edge
        assert_eq!(px[46 * stride + 1439 * 4 + 3], 0xff);
        assert_eq!(px[91 * stride + 719 * 4 + 3], 0xff);
        // the rounded top-right corner is in the physical buffer
        assert_eq!(px[1439 * 4 + 3], 0);
        // the title ink is in the centre band, as at 1x, not at the top
        let dark: Vec<usize> = (0..92)
            .filter(|y| (600..840).any(|x| px[y * stride + x * 4] < 150))
            .collect();
        assert!(!dark.is_empty(), "no title ink");
        assert!(dark[0] > 15, "title starts at row {}", dark[0]);
        assert!(
            *dark.last().unwrap() < 78,
            "title ends at row {}",
            dark.last().unwrap()
        );
    }

    #[test]
    fn header_repaints_are_byte_identical() {
        let Ok(p) = Painter::load(false) else {
            return; // no cairo/pango on this machine; the VM covers it
        };
        let (w, h, stride) = (720u16, 46u16, 720usize * 4);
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

    #[test]
    fn backdrop_shadow_is_lighter_and_has_the_css_values() {
        let a = shadow_spec(true);
        let b = shadow_spec(false);
        assert!(b.alpha < a.alpha && b.ring < a.ring && b.blur < a.blur);
        assert!((a.blur - 9.0).abs() < f64::EPSILON);
        assert!((b.blur - 6.0).abs() < f64::EPSILON);
        // the pad covers the rendered field (4 sigma + the 1 px ring)
        assert!(f64::from(SHADOW_PAD) >= 4.0 * a.sigma + 1.0);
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
