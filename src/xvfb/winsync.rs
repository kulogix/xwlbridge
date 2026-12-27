//! `-showwindows` window sync with the desktop: the bridge side of the
//! bundled GNOME Shell extension `xwlbridge-windows@xwlbridge`, which serves
//! `org.xwlbridge.Windows1` on the session bus (docs/extension.md).
//!
//! A Wayland client cannot place its own toplevel, so a shown X window's
//! position reaches the desktop only through the extension, which finds the
//! window by its xdg_toplevel_tag_v1 tag (`tag`):
//! `xwlbridge:<display>:0x<xid>:<show>`, where the show number is new for
//! every toplevel the bridge makes, so two shows of one X window id never
//! share a tag. This module holds:
//! - the decisions, pure and unit-tested: the tag, the per-window geometry
//!   sync (`Geometry`: coalescing, echo suppression, authority, clamping) and
//!   raise gating (`RaiseGate`);
//! - with `--features gnome`, the D-Bus client (`Client`): its own threads, so
//!   a request never blocks the reverse thread, and an eventfd plus a
//!   non-blocking drain for what comes back.
//!
//! The reverse thread is the only user: it feeds X events and the client's
//! events into `Geometry` and does what comes out (a MoveResize to send, or
//! an X ConfigureWindow plus the synthetic ConfigureNotify of ICCCM 4.1.5).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// An X window id.
pub type Xid = u32;

/// What every tag of ours starts with; the extension serves nothing else.
pub const TAG_PREFIX: &str = "xwlbridge:";

/// One show of an X window: the bridge numbers each toplevel it makes (from
/// 1; 0 is no show), so a window shown again, or another client's window that
/// got the XID of one that has just gone, gets a number (and so a tag) no
/// earlier window had. Every request names its window's current show and every
/// report names the show it is about, so a desktop window that is still
/// closing never takes what is meant for the next show of its XID.
pub type Show = u32;

/// The tag of show `show` of window `xid` of display `:display`:
/// `xwlbridge:<display>:0x<xid in lowercase hex>:<show>`. The display number
/// keeps several bridges' windows apart, the show number one window's shows.
pub fn tag(display: u32, xid: Xid, show: Show) -> String {
    format!("{TAG_PREFIX}{display}:{xid:#x}:{show}")
}

/// A tag's display, window and show, for tags exactly as `tag` writes them
/// (three fields; no leading zeros, lowercase, a non-zero window, a decimal
/// show up to `u32::MAX`), so a tag has one spelling and nothing else parses
/// (the two-field form of earlier bridges neither).
#[cfg_attr(not(feature = "gnome"), allow(dead_code))] // the D-Bus client's
pub fn parse_tag(s: &str) -> Option<(u32, Xid, Show)> {
    let (display, rest) = s.strip_prefix(TAG_PREFIX)?.split_once(':')?;
    let (xid, show) = rest.split_once(':')?;
    let canonical_show = !show.is_empty()
        && show.bytes().all(|b| b.is_ascii_digit())
        && (show == "0" || !show.starts_with('0'));
    let canonical_decimal = !display.is_empty()
        && display.bytes().all(|b| b.is_ascii_digit())
        && (display == "0" || !display.starts_with('0'));
    let hex = xid.strip_prefix("0x")?;
    let canonical_hex = !hex.is_empty()
        && hex.len() <= 8
        && !hex.starts_with('0')
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !canonical_decimal || !canonical_hex || !canonical_show {
        return None;
    }
    Some((
        display.parse().ok()?,
        Xid::from_str_radix(hex, 16).ok()?,
        show.parse().ok()?,
    ))
}

/// The window and show of `s` if it is a tag of display `display`.
#[cfg_attr(not(feature = "gnome"), allow(dead_code))] // the D-Bus client's
pub fn tag_window(s: &str, display: u32) -> Option<(Xid, Show)> {
    parse_tag(s).filter(|t| t.0 == display).map(|t| (t.1, t.2))
}

/// A window rectangle. Two coordinate spaces are in play: the desktop's
/// logical layout (what the GNOME Shell extension reports) and the X screen,
/// which is logical x S ([`Space`]). Rectangles from the extension are
/// logical; rectangles from X are X pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
}

/// The X space's scale: X pixels = logical pixels x `scale` (Xwayland's
/// native-scaling model, design section 4). S = the largest monitor scale,
/// rounded up; 1 without HiDPI.
///
/// This is the **one** place the extension/window sync converts between the
/// two spaces. Every rectangle that crosses the bridge is converted here
/// exactly once; geometry state keeps X rectangles and the extension keeps
/// logical ones (or the other way round, per API), never a mix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    pub scale: u32,
}

impl Default for Space {
    fn default() -> Self {
        Space { scale: 1 }
    }
}

impl Space {
    pub fn new(scale: u32) -> Space {
        Space {
            scale: scale.max(1),
        }
    }

    /// The X-space rectangle of a desktop (logical) rectangle.
    pub fn to_x(self, r: Rect) -> Rect {
        let s = self.scale as i32;
        Rect::new(
            r.x.saturating_mul(s),
            r.y.saturating_mul(s),
            r.w.saturating_mul(s),
            r.h.saturating_mul(s),
        )
    }

    /// The desktop (logical) rectangle of an X-space rectangle, rounding once.
    pub fn to_desk(self, r: Rect) -> Rect {
        let s = self.scale as f64;
        let round = |v: i32| (f64::from(v) / s).round() as i32;
        Rect::new(round(r.x), round(r.y), round(r.w), round(r.h))
    }

    /// The X size of an xdg-toplevel configure size. The protocol's
    /// `width`/`height` are surface-local, i.e. logical pixels; 0 means "no
    /// preference" and stays 0.
    pub fn configure_size(self, w: i32, h: i32) -> (i32, i32) {
        let s = self.scale as i32;
        (w.max(0).saturating_mul(s), h.max(0).saturating_mul(s))
    }
}

/// S from the desktop's monitors: the largest scale, rounded up (at least 1).
pub fn hidpi_scale(monitors: &[MonitorInfo]) -> u32 {
    monitors
        .iter()
        .map(|m| m.scale.max(1.0).ceil() as u32)
        .max()
        .unwrap_or(1)
        .max(1)
}

/// `MoveResize` flags.
pub mod mr {
    /// Keep the window inside the work area of the monitor it is (mostly) on.
    pub const CLAMP: u32 = 1 << 0;
    /// A user's action (mutter's `user_op`): set while a button is held on
    /// the window (the X client's own drag loop), or when re-asserting a
    /// user's change.
    pub const USER: u32 = 1 << 1;
}

/// Window state bits (`Changed`'s flags, `GetState`'s `flags`).
#[allow(dead_code)] // the extension's full set; the sync reads USER
pub mod st {
    /// The user is moving or resizing the window on the desktop (a mutter
    /// grab op is active on it).
    pub const USER: u32 = 1 << 0;
    pub const MINIMIZED: u32 = 1 << 1;
    pub const MAXIMIZED: u32 = 1 << 2;
    pub const FULLSCREEN: u32 = 1 << 3;
    pub const ABOVE: u32 = 1 << 4;
    pub const FOCUSED: u32 = 1 << 5;
    /// The window is not showing on its workspace: minimised, on another
    /// workspace or hidden by the desktop (`Meta.Window.showing_on_its_workspace`).
    pub const HIDDEN: u32 = 1 << 6;
    /// The window is showing on the active workspace: showing on its own
    /// workspace and located on the active one (mutter's `iconic` is its
    /// negation).
    pub const VISIBLE: u32 = 1 << 7;
    /// The window is maximised horizontally
    /// (`Meta.Window.maximized_horizontally`; E10, `maximize-axes`). Not set
    /// by GNOME's left/right half tile, which maximises vertically only
    /// (window.c `meta_window_tile_internal`).
    pub const MAX_HORZ: u32 = 1 << 8;
    /// The window is maximised vertically, also when GNOME tiles it to the
    /// left or right half (`Meta.Window.maximized_vertically`; E10).
    pub const MAX_VERT: u32 = 1 << 9;
    /// The window is on all workspaces by request (`on_all_workspaces_requested`;
    /// mutter's `_NET_WM_STATE_STICKY`), not because a secondary monitor is
    /// always on all workspaces while workspaces are only on the primary.
    pub const STICKY: u32 = 1 << 10;
}

/// `Meta.MaximizeFlags.HORIZONTAL`.
pub const MAXIMIZE_HORIZONTAL: u32 = 1;
/// `Meta.MaximizeFlags.VERTICAL`.
pub const MAXIMIZE_VERTICAL: u32 = 2;
/// `Meta.MaximizeFlags.BOTH`.
pub const MAXIMIZE_BOTH: u32 = MAXIMIZE_HORIZONTAL | MAXIMIZE_VERTICAL;

/// `_NET_WM_STATE_MAXIMIZED_{HORZ,VERT}`'s axes as `SetMaximized` and
/// `SetInitialState`'s `maximize_axes` take them: `Meta.MaximizeFlags`
/// (HORIZONTAL 1, VERTICAL 2, BOTH 3).
pub fn maximize_axes(horz: bool, vert: bool) -> u32 {
    (if horz { MAXIMIZE_HORIZONTAL } else { 0 }) | (if vert { MAXIMIZE_VERTICAL } else { 0 })
}

/// What a state report's showing bits say about the window: whether it is
/// iconic (`WM_STATE` Iconic: not `VISIBLE`, mutter's `iconic`) and whether
/// it is hidden (`_NET_WM_STATE_HIDDEN`: the `HIDDEN` bit, mutter's
/// `!showing_on_its_workspace`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Showing {
    pub iconic: bool,
    pub hidden: bool,
}

/// Reduces `Changed`'s state bits to what the window manager publishes.
pub fn showing(flags: u32) -> Showing {
    Showing {
        iconic: flags & st::VISIBLE == 0,
        hidden: flags & st::HIDDEN != 0,
    }
}

/// `Changed`'s and `GetState`'s workspace of a window on every workspace.
pub const ALL_WORKSPACES: i32 = -1;

/// The workspace's mirror of the desktop's workspaces (`GetWorkspaces`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspaces {
    /// The active workspace's index.
    pub active: i32,
    /// Whether the active workspace shows the desktop (the root's
    /// `_NET_SHOWING_DESKTOP`); `None` from an extension without the
    /// `showing-desktop` feature, whose reply does not carry it.
    pub showing_desktop: Option<bool>,
    /// One per workspace, in index order.
    pub list: Vec<WorkspaceInfo>,
}

/// A workspace as `GetWorkspaces` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceInfo {
    /// The desktop's name for it (mutter's `Meta.prefs_get_workspace_name`;
    /// may be empty when the extension says so).
    pub name: String,
    /// Its work area across every monitor.
    pub area: Rect,
    /// Its work area on each monitor, in monitor order.
    pub monitors: Vec<Rect>,
}

/// Whether desktop serial `a` is later than `b` (the extension's counter is
/// a u32 that may wrap).
pub fn serial_newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// The managed shown toplevels in management order: appended when a window
/// is shown, removed when it is hidden or destroyed. A window shown again is
/// managed afresh and goes to the end, as mutter lists it (`_NET_CLIENT_LIST`
/// in management order).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientList {
    windows: Vec<Xid>,
}

impl ClientList {
    pub fn new() -> ClientList {
        ClientList::default()
    }

    /// `xid` is shown and managed: it goes to the end if it is not in the
    /// list already.
    pub fn shown(&mut self, xid: Xid) {
        if !self.windows.contains(&xid) {
            self.windows.push(xid);
        }
    }

    /// `xid` is no longer shown (hidden, withdrawn or destroyed).
    pub fn gone(&mut self, xid: Xid) -> bool {
        let before = self.windows.len();
        self.windows.retain(|w| *w != xid);
        before != self.windows.len()
    }

    #[allow(dead_code)] // the list's maintenance is tested on its own too
    pub fn contains(&self, xid: Xid) -> bool {
        self.windows.contains(&xid)
    }

    /// The windows in management order.
    pub fn as_slice(&self) -> &[Xid] {
        &self.windows
    }

    #[allow(dead_code)] // the list's maintenance is tested on its own too
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }
}

/// How long after a user-initiated desktop change the desktop stays
/// authoritative over the X client's own moves of that window (as it is for
/// the whole of the user's grab): an X move then is put back rather than
/// fought over. Covers the end of a grab racing a client's move.
pub const DESKTOP_GRACE: Duration = Duration::from_millis(300);

/// How long after a maximise/restore (or fullscreen) state change the desktop
/// may still report the geometry of the state it is leaving. The compositor's
/// configure already gave X the new size; a report at the position the
/// desktop already had in this window is that stale surface, not a move (an
/// unmaximise's first `Changed` still carries the maximised surface, and the
/// frame change alone makes it look like a new content rectangle).
pub const SETTLE: Duration = Duration::from_millis(500);

/// A MoveResize to send for a window: at most one per window is in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MoveResize {
    pub rect: Rect,
    pub flags: u32,
}

/// How many times in a row a client's own move is put back while the
/// desktop is busy with the window (`DESKTOP_GRACE`, a grab): a client that
/// re-asserts its position on every ConfigureNotify then gives up the fight
/// after this many rounds per desktop report instead of bouncing at X speed.
pub const PUT_BACKS: u8 = 3;

/// One shown toplevel's sync state.
#[derive(Debug, Default)]
struct Win {
    /// The X window's rectangle as we know it (its last ConfigureNotify, or
    /// what we configured it to).
    x: Rect,
    /// The desktop's rectangle as last reported (a MoveResize reply, a
    /// Changed, a resync); `None` until the desktop has said.
    desk: Option<Rect>,
    /// The order stamp of the newest desktop report taken into `desk` (the
    /// extension's message serial: replies and signals come from one
    /// connection, so their serials are the order the desktop sent them in,
    /// whatever order the client's threads deliver them in). Older reports
    /// are stale.
    serial: Option<u32>,
    /// X -> desktop: X's latest rectangle not sent yet (latest wins).
    pending: Option<Rect>,
    /// Extra MoveResize flags for `pending`.
    pending_flags: u32,
    /// The MoveResize sent and not answered yet (its requested rectangle).
    in_flight: Option<Rect>,
    /// A MoveResize that timed out: the desktop may still carry it out, and
    /// its late report is ours, not a desktop move.
    late: Option<Rect>,
    /// A ConfigureWindow we sent the X window: (its request's sequence
    /// number, the rectangle). The first ConfigureNotify generated at or
    /// after it settles it.
    x_echo: Option<(u64, Rect)>,
    /// A button is held on the window: X is authoritative for it.
    held: bool,
    /// The client moved its window itself since a button went down on it
    /// last (its own drag loop), or since the desktop changed the window's
    /// state. A place it only asks for again, the one it had then, is no
    /// move of its (GTK 4 gives it with its size when it is restored).
    dragged: bool,
    /// An override-redirect toplevel: mutter never constrains it to the work
    /// area, so its X -> desktop moves carry no clamp.
    free: bool,
    /// When the last user-initiated desktop change came.
    user_at: Option<Instant>,
    /// The user has a grab on it on the desktop (`st::USER` in its latest
    /// state).
    grab: bool,
    /// A maximise/restore state change: the X rectangle the compositor just
    /// configured, and until when the desktop may still report the old one.
    settle: Option<(Rect, Instant)>,
    /// The desktop restored the window, or tiled it: the place X had then,
    /// and until when its client may still take that for the window's place
    /// (the new one comes with a later report, `settle`).
    left: Option<((i32, i32), Instant)>,
    /// The client changed its shadow, and the bridge moved X around the
    /// window: the places it may ask for again with its size, in the flush
    /// of that shadow, and until when (`Geometry::shadow_moved`).
    again: Option<([(i32, i32); 2], Instant)>,
    /// A user-initiated desktop change that came while a MoveResize was in
    /// flight.
    overridden: Option<Rect>,
    /// The client's own moves put back since the desktop's last report
    /// (at most `PUT_BACKS`).
    put_backs: u8,
}

/// The geometry sync of every shown toplevel (design section 2's loop and
/// race rules):
/// 1. echoes are dropped on both sides: a desktop report of the position
///    the desktop already had while X's own move waits to go (ours landing,
///    or a state change), and an X ConfigureNotify of what we configured
///    from the desktop (by its request's sequence number); stale reports
///    (older order stamps, X events generated before our ConfigureWindow)
///    too;
/// 2. while a button is held on a window, X is authoritative for it (the
///    client's own drag loop), but not for the place of a new state that the
///    desktop gives it meanwhile; otherwise the desktop is;
/// 3. a user-initiated desktop change cancels a pending X -> desktop move,
///    and the client's own moves while the user has the window are put back
///    (position only, at most `PUT_BACKS` per desktop report);
/// 4. X -> desktop moves are coalesced: the latest wins, at most one in
///    flight per window, sent from the window's frame callback (`frame`);
/// 5. a clamped move (applied != requested) moves the X window back, with
///    the synthetic ConfigureNotify an X window manager sends at an edge.
///
/// Every method that returns `Some(rect)` means: ConfigureWindow the X
/// window to `rect`, send it the synthetic ConfigureNotify, and report the
/// request with `x_sent`.
#[derive(Debug, Default)]
pub struct Geometry {
    wins: HashMap<Xid, Win>,
    /// The X <-> logical conversion (section 4).
    space: Space,
}

/// Whether a report stamped `stamp` is newer than what `w` has (no stamp:
/// newer).
fn fresh(w: &Win, stamp: Option<u32>) -> bool {
    match (stamp, w.serial) {
        (Some(s), Some(cur)) => serial_newer(s, cur),
        _ => true,
    }
}

/// Whether the desktop has restored `w` and not said yet where to, and its
/// client has not moved it since: a size the client gives it says nothing
/// about its place, and goes with its next frame. A request with X's place
/// took the window back to the place it had before.
fn place_awaited(w: &Win, now: Instant) -> bool {
    !w.dragged && w.settle.is_some() && w.left.is_some_and(|(_, until)| now < until)
}

/// `desk`'s position with `x`'s size.
fn at_desk(desk: Rect, x: Rect) -> Rect {
    Rect {
        w: x.w,
        h: x.h,
        ..desk
    }
}

/// Where X goes for desktop rectangle `desk` (logical): its position in X
/// space; its size is X's own `x` when `desk` carries X's size in logical
/// pixels (as `desktop_position` reports every desktop rectangle), since
/// converting that back would round an odd X size at S = 2 (299 -> 150 ->
/// 300): 0.3.0 resized such a window by a pixel on every desktop report,
/// and the ConfigureWindow carrying that size undid a resize the client had
/// just made itself (GTK's, when XSETTINGS' scale changes).
fn follow(space: Space, desk: Rect, x: Rect) -> Rect {
    let xd = space.to_desk(x);
    if (desk.w, desk.h) == (xd.w, xd.h) {
        at_desk(space.to_x(desk), x)
    } else {
        space.to_x(desk)
    }
}

impl Geometry {
    pub fn new() -> Geometry {
        Geometry::default()
    }

    /// The X <-> logical conversion in force.
    pub fn space(&self) -> Space {
        self.space
    }

    /// A new S (a monitor was scaled, added or removed): the screen is
    /// reconfigured, so the desktop's rectangles are unknown until the next
    /// resync. Each X window keeps the rectangle the X server has: an S
    /// change resizes no X window (Xwayland's model: the X size is the
    /// client's, and its surface is shown at X / S at once; a toolkit that
    /// follows the new XSETTINGS resizes itself). The resync then puts it
    /// where the desktop has it, in the new space: position only, as for
    /// any desktop report (`desktop_position`).
    ///
    /// (0.3.0 re-expressed it as the desktop's rectangle times the new S
    /// here without configuring X, so the resync found X "already there":
    /// at 1 -> 2 the window kept its old logical size until the next
    /// desktop change, and at 2 -> 1 it stayed where the old S put it.)
    pub fn set_scale(&mut self, scale: u32) {
        let space = Space::new(scale);
        if space == self.space {
            return;
        }
        self.space = space;
        for w in self.wins.values_mut() {
            w.pending = None;
            w.in_flight = None;
            w.late = None;
            w.x_echo = None;
            w.desk = None;
            w.serial = None;
            w.settle = None;
            w.left = None;
            w.again = None;
            w.overridden = None;
        }
    }

    /// A toplevel is shown, at X rectangle `x`.
    pub fn track(&mut self, xid: Xid, x: Rect) {
        self.wins.entry(xid).or_default().x = x;
    }

    /// The toplevel is an override-redirect window, which mutter never
    /// constrains to the work area: its moves go out unclamped.
    pub fn set_free(&mut self, xid: Xid, free: bool) {
        if let Some(w) = self.wins.get_mut(&xid) {
            w.free = free;
        }
    }

    /// The toplevel is gone (unmapped, destroyed, or the desktop's
    /// WindowGone).
    pub fn forget(&mut self, xid: Xid) {
        self.wins.remove(&xid);
    }

    #[allow(dead_code)] // tests
    pub fn is_tracked(&self, xid: Xid) -> bool {
        self.wins.contains_key(&xid)
    }

    /// Whether a MoveResize for `xid` is waiting for its reply.
    #[allow(dead_code)] // tests
    pub fn in_flight(&self, xid: Xid) -> bool {
        self.wins.get(&xid).is_some_and(|w| w.in_flight.is_some())
    }

    /// Whether an X move of `xid` waits to be sent (by `frame`).
    pub fn pending(&self, xid: Xid) -> bool {
        self.wins.get(&xid).is_some_and(|w| w.pending.is_some())
    }

    /// Whether the user moves or resizes `xid` on the desktop.
    pub fn grabbed(&self, xid: Xid) -> bool {
        self.wins.get(&xid).is_some_and(|w| w.grab)
    }

    /// The desktop's rectangle of `xid` as last reported (None: not yet).
    pub fn desk(&self, xid: Xid) -> Option<Rect> {
        self.wins.get(&xid)?.desk
    }

    /// The bridge changed the window's frame (the header detached for
    /// fullscreen or back when it ends, the margins of tiled edges, or a
    /// title bar height change, `reheader`): `desk` is still the same desktop
    /// surface, but its content rectangle is now `content` (reverse converted
    /// it through the old and the new frame). Nothing moves.
    pub fn reframe_desk(&mut self, xid: Xid, content: Rect) {
        if let Some(w) = self.wins.get_mut(&xid) {
            w.desk = Some(content);
        }
    }

    /// [`Self::reframe_desk`] for the rectangle the desktop was asked for and
    /// has not answered: its answer comes through the new frame, and would not
    /// be taken for the request's (which then stayed in flight, and X followed
    /// the desktop no more). `content`: an X content rectangle of the old
    /// frame as the new one's.
    pub fn reframe_asked(&mut self, xid: Xid, content: impl Fn(Rect) -> Rect) {
        if let Some(w) = self.wins.get_mut(&xid) {
            w.in_flight = w.in_flight.map(&content);
            w.late = w.late.map(&content);
        }
    }

    /// The client resized its X window, and the bridge has moved it since
    /// (`x_sent`), so the ConfigureNotify that says so is stale: the desktop
    /// is told of the rectangle X has now, as of any resize of a client's.
    pub fn resized_by_client(&mut self, xid: Xid, now: Instant) {
        if let Some(w) = self.wins.get_mut(&xid)
            && !place_awaited(w, now)
        {
            w.pending = Some(w.x);
        }
    }

    /// Whether `at` is the place X had when the desktop restored the window a
    /// moment ago, and not one its client has moved it to. GTK 4 asks for its
    /// size again when it is restored, with its shadow and at the place it
    /// knows, which can be that one: it moves nothing.
    pub fn left_place(&self, xid: Xid, at: (i32, i32), now: Instant) -> bool {
        self.wins.get(&xid).is_some_and(|w| {
            !w.dragged
                && w.left
                    .is_some_and(|(left, until)| at == left && now < until)
        })
    }

    /// The client changed its shadow, and the bridge moves X around the
    /// window, away from `from`. GTK 4 can ask for the same size itself in
    /// the flush of that shadow, at the place it knows: `from`, or the one X
    /// had before a restore. That is no move of the window.
    pub fn shadow_moved(&mut self, xid: Xid, from: (i32, i32), now: Instant) {
        if let Some(w) = self.wins.get_mut(&xid) {
            let left = w.left.filter(|(_, until)| now < *until);
            w.again = Some(([from, left.map_or(from, |(at, _)| at)], now + SETTLE));
        }
    }

    /// A maximise/restore (or fullscreen) state change: the compositor has
    /// just configured the X window to `expected`, and for [`SETTLE`] a
    /// desktop report at the position it already had is the surface of the
    /// state it is leaving, not a move. A report at another position (the
    /// restored place) ends it. `restored`: the window can be moved in its
    /// new state (it is not maximised or fullscreen).
    pub fn settle(&mut self, xid: Xid, expected: Rect, restored: bool, now: Instant) {
        if let Some(w) = self.wins.get_mut(&xid) {
            w.settle = Some((expected, now + SETTLE));
            w.left = restored.then_some(((expected.x, expected.y), now + SETTLE));
            // (what the client did with its window before counts no more, but
            // for a drag of its that is on, and a move that is on its way)
            w.dragged &= w.held || w.pending.is_some() || w.in_flight.is_some();
        }
    }

    /// The X window's rectangle as last known.
    pub fn x_rect(&self, xid: Xid) -> Option<Rect> {
        self.wins.get(&xid).map(|w| w.x)
    }

    /// The bridge configured the X window to `rect` with the request of
    /// sequence number `seq` (for any desktop-originated reason: a `Some`
    /// from this type, or the toplevel's own configure): the ConfigureNotify
    /// it generates is not a move of the client's, and nothing generated
    /// before it is current.
    pub fn x_sent(&mut self, xid: Xid, rect: Rect, seq: u64) {
        if let Some(w) = self.wins.get_mut(&xid) {
            w.x = rect;
            w.x_echo = Some((seq, rect));
            w.pending = None;
            w.pending_flags = 0;
        }
    }

    /// Whether the bridge has configured the X window since `seq`, the
    /// sequence number a ConfigureNotify came with (`x_sent`).
    pub fn x_overtaken(&self, xid: Xid, seq: u64) -> bool {
        (self.wins.get(&xid).and_then(|w| w.x_echo)).is_some_and(|(sent, _)| seq < sent)
    }

    /// A ConfigureNotify for the X window (`seq`: the sequence number it
    /// came with, as x11rb's `poll_for_event_with_sequence` gives it).
    pub fn x_configured(&mut self, xid: Xid, rect: Rect, seq: u64, now: Instant) -> Option<Rect> {
        let space = self.space;
        let w = self.wins.get_mut(&xid)?;
        if let Some((sent, ours)) = w.x_echo {
            if seq < sent {
                return None; // generated before our ConfigureWindow overrode it
            }
            w.x_echo = None;
            if rect == ours {
                return None; // our own
            }
        }
        if rect == w.x {
            return None; // no geometry change (a restack, a border width)
        }
        let at = (rect.x, rect.y);
        let moved = at != (w.x.x, w.x.y);
        if !w.dragged
            && (rect.w, rect.h) == (w.x.w, w.x.h)
            && w.again
                .is_some_and(|(places, until)| now < until && places.contains(&at))
            && w.put_backs < PUT_BACKS
        {
            // the size X has, asked for again with the shadow that it is for,
            // at an old place (`shadow_moved`): X keeps its place
            w.put_backs += 1;
            return Some(std::mem::replace(&mut w.x, rect));
        }
        w.dragged |= moved && w.settle.is_none_or(|(had, _)| at != (had.x, had.y));
        w.x = rect;
        if w.in_flight.is_none() && w.desk.map(|d| space.to_x(d)) == Some(rect) {
            w.pending = None; // the desktop is there already
            return None;
        }
        let desktop_busy = w.grab
            || w.user_at
                .is_some_and(|t| now.saturating_duration_since(t) < DESKTOP_GRACE);
        if !w.held && desktop_busy {
            // the user is moving it on the desktop: X goes back, to the
            // desktop's position (its size is the client's: a resize of its
            // own reaches the desktop with its next frame), a few times per
            // desktop report at most
            w.pending = None;
            w.pending_flags = 0;
            let desk = space.to_x(w.desk?);
            if (desk.x, desk.y) == (rect.x, rect.y) {
                return None;
            }
            if w.put_backs < PUT_BACKS {
                w.put_backs += 1;
                return Some(at_desk(desk, rect));
            }
            if !w.grab {
                // the grab is over and the client insists: it wins
                w.pending = Some(rect);
            }
            // during the grab, its end (a report) settles it
            return None;
        }
        let old_place = !moved || w.left.is_some_and(|(left, _)| at == left);
        if old_place && place_awaited(w, now) {
            w.pending = None; // (one from before the restore has it too)
            return None;
        }
        w.pending = Some(rect);
        None
    }

    /// Whether a button is held on the window (any button of the desktop's
    /// pointer, touch or tablet on its surface).
    pub fn button(&mut self, xid: Xid, held: bool) -> Option<Rect> {
        let space = self.space;
        let w = self.wins.get_mut(&xid)?;
        let was = std::mem::replace(&mut w.held, held);
        if held && !was {
            w.dragged = false;
        }
        if held || !was || w.pending.is_some() || w.in_flight.is_some() {
            return None;
        }
        if w.free {
            return None; // never moved by the desktop
        }
        // released with X's last move landed: the desktop is authoritative
        // again, and a place it gave the window meanwhile stands. Only the
        // place: the size in `desk` is the one X had at the last report
        // (`desktop_position`), and the compositor may have configured
        // another one since (a window maximised or restored by the press of
        // a double click went back to its old size here)
        w.desk
            .map(|d| at_desk(space.to_x(d), w.x))
            .filter(|d| *d != w.x)
    }

    /// The window's frame callback: the coalesced X -> desktop move to send
    /// now, if any (then it is in flight until `applied` or `failed`).
    pub fn frame(&mut self, xid: Xid) -> Option<MoveResize> {
        let space = self.space;
        let w = self.wins.get_mut(&xid)?;
        if w.in_flight.is_some() {
            return None;
        }
        let rect = w.pending.take()?;
        let extra = std::mem::take(&mut w.pending_flags);
        let desk = space.to_desk(rect);
        if w.desk == Some(desk) {
            return None;
        }
        w.in_flight = Some(rect);
        w.late = None;
        // a held-button move is the client's own drag: mutter's user-move
        // constraints apply (it may cross monitors); an override-redirect
        // toplevel is never constrained at all: a user move is the one mutter
        // does not keep out of the top bar (V35 measured 0,0 stays 0,0), as
        // mutter never constrains an override-redirect window; anything else
        // stays in the work area of the monitor it goes to
        let flags = if w.held || w.free {
            mr::USER
        } else {
            mr::CLAMP
        };
        Some(MoveResize {
            rect: desk,
            flags: flags | extra,
        })
    }

    /// The reply to the window's MoveResize of `requested`: the desktop
    /// applied `applied` (after clamping; for a new size, the size asked for
    /// until the client has drawn it, which a later `Changed` reports).
    /// `stamp`: the reply's order stamp (see `Win::serial`); a reply older
    /// than a report already taken settles the request and nothing else.
    pub fn applied(
        &mut self,
        xid: Xid,
        requested: Rect,
        applied: Rect,
        stamp: Option<u32>,
    ) -> Option<Rect> {
        let space = self.space;
        let w = self.wins.get_mut(&xid)?;
        // Compare in logical desktop pixels: an odd X coordinate at S = 2
        // rounds to the nearest logical one and back (405 -> 203 -> 406), so
        // an exact X comparison rejects our own reply and leaves the request
        // in flight forever (a self-drag then followed only its first step).
        if w.in_flight.map(|r| space.to_desk(r)) != Some(requested) {
            return None; // not the request in flight (a reset dropped it)
        }
        w.in_flight = None;
        let user = w.overridden.take();
        if !fresh(w, stamp) {
            // the desktop reported a newer state before this reply came in
            // (the client's threads do not keep the desktop's order): that
            // state stands, and X follows it unless it moved on itself
            if w.pending.is_some() || w.held || w.free {
                return None;
            }
            let desk = at_desk(space.to_x(w.desk?), w.x);
            return (desk != w.x).then_some(desk);
        }
        if stamp.is_some() {
            w.serial = stamp;
        }
        w.desk = Some(applied);
        if let Some(user) = user {
            // the user changed it while ours was in flight, and ours landed
            // on top: X follows the user already, so put the user's result
            // back on the desktop
            if applied != user {
                w.pending = Some(user);
                w.pending_flags = mr::USER;
            }
            return None;
        }
        if w.pending.is_some() {
            return None; // X moved on: the next request settles it
        }
        if w.free {
            return None; // its X position is the client's, whatever the desktop did
        }
        // clamped at an edge or a size limit: X goes back, as under an X WM
        let applied_x = space.to_x(applied);
        (applied != requested && applied_x != w.x).then_some(applied_x)
    }

    /// The window's MoveResize failed. `answered`: the desktop answered
    /// with an error (the move did nothing): forget it, X's next move tries
    /// again. Otherwise (a timeout, the connection went) the desktop may
    /// still carry it out: its late report is taken as ours, and X's
    /// position goes again with the next request.
    pub fn failed(&mut self, xid: Xid, answered: bool) {
        if let Some(w) = self.wins.get_mut(&xid) {
            let req = w.in_flight.take();
            w.overridden = None;
            if answered {
                w.pending = None;
                w.pending_flags = 0;
            } else {
                w.late = req;
                w.pending = Some(w.pending.unwrap_or(w.x));
            }
        }
    }

    /// The desktop's `Changed` for the window (`serial`: its order stamp).
    pub fn changed(
        &mut self,
        xid: Xid,
        rect: Rect,
        flags: u32,
        serial: u32,
        now: Instant,
    ) -> Option<Rect> {
        let space = self.space;
        let w = self.wins.get_mut(&xid)?;
        if !fresh(w, Some(serial)) {
            return None; // stale, or a duplicate
        }
        w.serial = Some(serial);
        let prev = w.desk.replace(rect);
        w.grab = flags & st::USER != 0;
        w.put_backs = 0;
        if w.free {
            return None; // its position is the client's X position, not the desktop's
        }
        // X is authoritative while a button is held, for the client's own
        // drag loop. The new place of a window whose state the desktop
        // changed meanwhile (GTK maximises and restores at the press of a
        // double click) is the desktop's: left for the release, a resize of
        // the client's own took the old place back to the desktop.
        let placed = prev.is_some_and(|p| (p.x, p.y) != (rect.x, rect.y));
        if w.held && (w.dragged || !placed || w.settle.is_none()) {
            return None;
        }
        if w.grab {
            w.user_at = Some(now);
            w.pending = None; // a user's change beats a pending X move
            w.pending_flags = 0;
            w.late = None;
            if w.in_flight.is_some() {
                w.overridden = Some(rect);
            }
            // `rect` is the desktop's content rectangle in logical pixels
            // while `w.x` is X pixels: compare and return in X space, once.
            // (At S = 2 comparing them directly made every report during a
            // header grab half the X window: 366 -> 183 -> 92 ...)
            let rect_x = follow(space, rect, w.x);
            return (rect_x != w.x).then_some(rect_x);
        }
        if w.in_flight.is_some() {
            return None; // ours landing, or overtaken by it: the reply settles it
        }
        if w.late.map(|r| space.to_x(r)) == Some(space.to_x(rect)) {
            // a request of ours that timed out, carried out late
            w.late = None;
            if w.pending.is_some() {
                return None;
            }
        }
        if let Some((_expected, until)) = w.settle {
            if now >= until {
                w.settle = None;
            } else if prev.is_some_and(|p| (p.x, p.y) == (rect.x, rect.y)) {
                // The desktop reports the position it already had: the
                // surface of the state it is leaving (see `settle`; its
                // reported size is X's own anyway), not a move. Keep the
                // geometry we had, X keeps the configure.
                w.desk = prev;
                return None;
            } else {
                w.settle = None; // the desktop moved it to the restored place
            }
        }
        if w.pending.is_some() && prev.is_some_and(|p| (p.x, p.y) == (rect.x, rect.y)) {
            // the desktop did not move it (a state change, the echo of a
            // move of ours): X's own move goes next
            return None;
        }
        let rect_x = follow(space, rect, w.x);
        if rect_x == w.x {
            w.pending = None;
            return None;
        }
        // the desktop moved it on its own (a monitor went, mutter's
        // constraints, unmaximise, untile): the desktop is authoritative
        w.pending = None;
        w.pending_flags = 0;
        Some(rect_x)
    }

    /// A full resync from `GetState` (the extension came or came back, or
    /// the monitors changed): the desktop's rectangle, state bits and order
    /// stamp for the window. A window reported newer since is left alone,
    /// and a request in flight is settled by its reply.
    pub fn resync(&mut self, xid: Xid, rect: Rect, flags: u32, serial: u32) -> Option<Rect> {
        let space = self.space;
        let w = self.wins.get_mut(&xid)?;
        if !fresh(w, Some(serial)) {
            return None; // a newer report came in first
        }
        w.serial = Some(serial);
        w.desk = Some(rect);
        w.grab = flags & st::USER != 0;
        w.put_backs = 0;
        w.late = None;
        if w.free {
            return None; // its position is the client's X position, not the desktop's
        }
        if w.held {
            // X rules while held: push X's rectangle instead
            if follow(space, rect, w.x) != w.x {
                w.pending = Some(w.x);
            }
            return None;
        }
        if w.in_flight.is_some() {
            return None;
        }
        w.pending = None;
        w.pending_flags = 0;
        let rect_x = follow(space, rect, w.x);
        (rect_x != w.x).then_some(rect_x)
    }

    /// The extension went away: nothing is in flight any more, and the
    /// desktop's state is unknown until the next resync.
    pub fn reset(&mut self) {
        for w in self.wins.values_mut() {
            let x = w.x;
            *w = Win {
                x,
                held: w.held,
                free: w.free,
                ..Win::default()
            };
        }
    }
}

/// A refused raise or activation request of a window is forwarded (as
/// demands-attention) at most once per this long: no raise loop can flicker
/// or nag. The activation decision itself follows mutter's rule
/// (`activation.rs`); this is only the loop guard.
pub const UNGATED_INTERVAL: Duration = Duration::from_secs(3);

/// The loop guard: when a window's last refused request was forwarded.
#[derive(Debug, Default)]
pub struct RaiseGate {
    ungated: HashMap<Xid, Instant>,
}

impl RaiseGate {
    pub fn new() -> RaiseGate {
        RaiseGate::default()
    }

    /// Window `xid`'s request was refused: whether it may be forwarded as
    /// demands-attention now (one per window per `UNGATED_INTERVAL`).
    pub fn refuse(&mut self, xid: Xid, now: Instant) -> bool {
        match self.ungated.get(&xid) {
            Some(t) if now.saturating_duration_since(*t) < UNGATED_INTERVAL => false,
            _ => {
                self.ungated.insert(xid, now);
                true
            }
        }
    }

    pub fn forget_window(&mut self, xid: Xid) {
        self.ungated.remove(&xid);
    }
}

// ---- the integration's decisions (src/xvfb/reverse.rs carries them out) ----

/// A shown window's rectangle in the shared space from X's geometry: the
/// outer corner and the size including the border (the shown surface is the
/// named pixmap, border included, and has no other window geometry).
pub fn outer_rect(x: i16, y: i16, width: u16, height: u16, border: u16) -> Rect {
    Rect::new(
        i32::from(x),
        i32::from(y),
        i32::from(width) + 2 * i32::from(border),
        i32::from(height) + 2 * i32::from(border),
    )
}

/// The X window size (inside the border) of shared-space size `w`x`h`; at
/// least 1x1.
pub fn inner_size(w: i32, h: i32, border: u16) -> (u32, u32) {
    let b = 2 * i32::from(border);
    ((w - b).max(1) as u32, (h - b).max(1) as u32)
}

/// What the X window should be told of the desktop's rectangle `desk`: its
/// position, with X's own size `x` **in the desktop's space**. A shown
/// window's size on the desktop is the size of the buffer the bridge
/// committed last, so a desktop report can only lag X's size, never lead it:
/// the desktop's own resizes (the user's, tiling, maximise) come as the
/// toplevel's configure, which resizes the X window, and a clamped size comes
/// back in the MoveResize reply. Taking the reported size would shrink a
/// window that just grew itself back to the size of its last frame.
///
/// `desk` is logical and `x` is X pixels: the size is converted through
/// `space` here, once, or a desktop report at S != 1 would make the X window
/// S times too big (the size was already X pixels, and `Geometry` multiplies
/// the whole rectangle by S again).
pub fn desktop_position(desk: Rect, x: Rect, space: Space) -> Rect {
    let xd = space.to_desk(x);
    Rect {
        w: xd.w,
        h: xd.h,
        ..desk
    }
}

/// WM_NORMAL_HINTS flags.
const US_POSITION: u32 = 1 << 0;
const P_POSITION: u32 = 1 << 2;

/// Where a new toplevel at X position `(x, y)` asks to open on the desktop,
/// from its WM_NORMAL_HINTS (32-bit values): the user's position
/// (USPosition: -geometry, session restore) always; the program's
/// (PPosition: a saved layout) unless it is 0,0, which toolkits report for a
/// window nobody placed. None: the desktop places it (and X follows).
pub fn initial_position(normal_hints: &[u32], x: i32, y: i32) -> Option<(i32, i32)> {
    let flags = normal_hints.first().copied().unwrap_or(0);
    let user = flags & US_POSITION != 0;
    let program = flags & P_POSITION != 0 && (x, y) != (0, 0);
    (user || program).then_some((x, y))
}

/// WM_NORMAL_HINTS' win_gravity: index 17, `NorthWestGravity` when it gives
/// none (or `ForgetGravity`, which mutter treats as the default).
pub fn win_gravity(normal_hints: &[u32]) -> u32 {
    normal_hints
        .get(17)
        .copied()
        .filter(|&g| g != 0)
        .unwrap_or(1)
}

/// Where a frame goes when the client asks to open at `(x, y)` with X
/// `win_gravity`, as mutter's `adjust_for_gravity`: the client's point is
/// the reference point of the gravity, so it is moved by the *visible*
/// frame's borders, `(left, right, top, bottom)` (the 6 px invisible resize
/// margins are outside the frame and so never part of it). `NorthWest` (the
/// default) is the frame's top-left; `Static` makes the point the content's
/// top-left, below the header; `Center` the middle of the frame.
pub fn adjust_for_gravity(
    gravity: u32,
    x: i32,
    y: i32,
    borders: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (left, right, top, bottom) = borders;
    let x = match gravity {
        2 | 5 | 8 => x.saturating_sub((left + right) / 2),
        3 | 6 | 9 => x.saturating_sub(left + right),
        10 => x.saturating_sub(left),
        _ => x,
    };
    let y = match gravity {
        4..=6 => y.saturating_sub((top + bottom) / 2),
        7..=9 => y.saturating_sub(top + bottom),
        10 => y.saturating_sub(top),
        _ => y,
    };
    (x, y)
}

/// WM_HINTS (32-bit values) has UrgencyHint set.
pub fn urgent(wm_hints: &[u32]) -> bool {
    wm_hints.first().is_some_and(|f| f & (1 << 8) != 0)
}

/// Where pointer positions on a shown toplevel's surface map from (root =
/// origin + surface-local): with the sync, where the desktop has the window
/// (`desk`, as last reported) - the surface's true position, also while the
/// X client's own drag loop moves the X window ahead of it, so the X pointer
/// stays where the desktop's is and the drag neither doubles nor stalls;
/// before the desktop has reported, and without the sync, X's position
/// (`x`; 0.1.2 holds it during a held-button self-drag).
pub fn pointer_origin(desk: Option<Rect>, x: (i16, i16)) -> (i16, i16) {
    match desk {
        Some(d) => (
            d.x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            d.y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
        ),
        None => x,
    }
}

/// The least time between two MoveResize requests of a window that is not
/// painting (no frame callback to pace them): one per 60 Hz frame.
pub const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// A frame callback later than this (a hidden or minimised window's) does
/// not hold a MoveResize back.
pub const STALE_FRAME: Duration = Duration::from_millis(100);

/// When a window's coalesced MoveResize may go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    /// Now.
    Now,
    /// At the frame callback of the commit in flight.
    Frame,
    /// At this time (the window does not paint: paced by `FRAME_INTERVAL`).
    At(Instant),
}

/// One MoveResize per frame callback at most: while a commit (made at
/// `frame_wait`) waits for its frame callback the request goes with it;
/// otherwise at once, unless the last one went less than `FRAME_INTERVAL`
/// ago (a window moving itself without repainting has no frame callbacks).
pub fn send_due(frame_wait: Option<Instant>, last: Option<Instant>, now: Instant) -> Due {
    if frame_wait.is_some_and(|t| now.saturating_duration_since(t) < STALE_FRAME) {
        return Due::Frame;
    }
    match last {
        Some(t) if now.saturating_duration_since(t) < FRAME_INTERVAL => Due::At(t + FRAME_INTERVAL),
        _ => Due::Now,
    }
}

/// A restack: put a window directly above or below another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stack {
    Above(Xid),
    Below(Xid),
}

/// How to restack X so the shown toplevels are in the desktop's order (the
/// desktop is the only stacking authority: design_x_capability_gaps.md A1).
/// `desktop` and `x` are bottom to top; windows in only one of them are
/// left out. The longest run of windows already in the desktop's order stays
/// put and each other window is restacked once, in order (`(w, Stack)`: put
/// `w` there); empty when X agrees.
pub fn restack_plan(desktop: &[Xid], x: &[Xid]) -> Vec<(Xid, Stack)> {
    let mut desk: Vec<Xid> = Vec::new();
    for w in desktop {
        if x.contains(w) && !desk.contains(w) {
            desk.push(*w);
        }
    }
    let n = desk.len();
    // X's positions of the desktop's windows; the longest increasing run of
    // them is what is in the desktop's order already
    let at: Vec<usize> = desk
        .iter()
        .map(|w| x.iter().position(|u| u == w).expect("in both"))
        .collect();
    let (mut len, mut prev) = (vec![1usize; n], vec![usize::MAX; n]);
    for i in 0..n {
        for j in 0..i {
            if at[j] < at[i] && len[j] + 1 > len[i] {
                len[i] = len[j] + 1;
                prev[i] = j;
            }
        }
    }
    let mut keep = vec![false; n];
    let mut i = (0..n).max_by_key(|&i| (len[i], std::cmp::Reverse(i)));
    while let Some(k) = i {
        keep[k] = true;
        i = (prev[k] != usize::MAX).then_some(prev[k]);
    }
    let mut ops = Vec::new();
    for i in 0..n {
        if keep[i] {
            continue;
        }
        if i > 0 {
            // its desktop neighbour below is in place (kept, or put there)
            ops.push((desk[i], Stack::Above(desk[i - 1])));
        } else if let Some(k) = (0..n).find(|&k| keep[k]) {
            // the desktop's bottom one goes below the lowest kept window
            ops.push((desk[i], Stack::Below(desk[k])));
        }
    }
    ops
}

/// Whether a ConfigureNotify of a shown window may be a restack: its
/// geometry is the one it had (`(position, width, height, sibling below)`
/// before and after; a move or resize is not, and a configure of ours that
/// moved it is not either), or the sibling below it changed. The stacking
/// itself is then checked against the desktop's (`raised_over_desktop`).
pub fn restack_event(
    before: ((i16, i16), u16, u16, Option<Xid>),
    after: ((i16, i16), u16, u16, Xid),
) -> bool {
    let same_geometry = (before.0, before.1, before.2) == (after.0, after.1, after.2);
    same_geometry || before.3.is_some_and(|b| b != after.3)
}

/// Whether X's order `x` (after a client restacked `xid`) has `xid` above a
/// window the desktop has above it (`desktop`, bottom to top): the client
/// raised it (XRaiseWindow, a restack to Above or TopIf), which is a request
/// for the raise gating, not a fact. `at_desktop_top` then says whether the
/// raise reached the top of the shown windows (a sibling-relative raise in
/// the middle is X-internal).
pub fn raised_over_desktop(xid: Xid, desktop: &[Xid], x: &[Xid]) -> bool {
    let (Some(d), Some(xi)) = (
        desktop.iter().position(|&w| w == xid),
        x.iter().position(|&w| w == xid),
    ) else {
        return false;
    };
    desktop[d + 1..]
        .iter()
        .any(|v| x.iter().position(|u| u == v).is_some_and(|p| p < xi))
}

/// Whether X's order `x` (after a client restacked `xid`) has `xid` below
/// every window the desktop has below it (`desktop`, bottom to top): the
/// client lowered it (XLowerWindow, a restack to Below or BottomIf), which
/// is a request for the desktop. `at_desktop_bottom` then says whether the lower
/// reached the bottom of the shown windows (a sibling-relative lower in the
/// middle is X-internal).
pub fn lowered_below_desktop(xid: Xid, desktop: &[Xid], x: &[Xid]) -> bool {
    let (Some(d), Some(xi)) = (
        desktop.iter().position(|&w| w == xid),
        x.iter().position(|&w| w == xid),
    ) else {
        return false;
    };
    let below = &desktop[..d];
    !below.is_empty()
        && below
            .iter()
            .all(|v| x.iter().position(|u| u == v).is_some_and(|p| p > xi))
}

/// Whether `xid` is the topmost of the desktop's shown windows in X's order
/// `x` (the desktop's windows not in X are left out).
pub fn at_desktop_top(xid: Xid, desktop: &[Xid], x: &[Xid]) -> bool {
    let Some(xi) = x.iter().position(|&w| w == xid) else {
        return false;
    };
    desktop
        .iter()
        .filter(|&&d| d != xid)
        .all(|d| x.iter().position(|u| u == d).is_none_or(|p| p < xi))
}

/// Whether `xid` is the bottommost of the desktop's shown windows in X's
/// order `x` (the desktop's windows not in X are left out).
pub fn at_desktop_bottom(xid: Xid, desktop: &[Xid], x: &[Xid]) -> bool {
    let Some(xi) = x.iter().position(|&w| w == xid) else {
        return false;
    };
    desktop
        .iter()
        .filter(|&&d| d != xid)
        .all(|d| x.iter().position(|u| u == d).is_none_or(|p| p > xi))
}

/// Keep-above of the shown toplevels (design_x_capability_gaps.md A3, A4):
/// a window is above when it asks (its window-manager state's keep-above:
/// `_NET_WM_STATE_ABOVE`, or the desktop's Always on Top), or when its
/// transient parent is (a dialog of an above window must not open behind
/// it: no invisible modal); and what the desktop was last told.
#[derive(Debug, Default)]
pub struct Layers {
    own: HashMap<Xid, bool>,
    parent: HashMap<Xid, Xid>,
    told: HashMap<Xid, bool>,
    /// Told above before the desktop side went away: told again at the
    /// next `changes`, above or not (`retell`).
    again: HashSet<Xid>,
}

impl Layers {
    pub fn new() -> Layers {
        Layers::default()
    }

    /// Window `xid` asks to be above (`own`); `parent`: its shown transient
    /// parent.
    pub fn set(&mut self, xid: Xid, own: bool, parent: Option<Xid>) {
        self.own.insert(xid, own);
        match parent {
            Some(p) if p != xid => self.parent.insert(xid, p),
            _ => self.parent.remove(&xid),
        };
    }

    pub fn forget(&mut self, xid: Xid) {
        self.own.remove(&xid);
        self.parent.remove(&xid);
        self.told.remove(&xid);
        self.again.remove(&xid);
    }

    /// Whether `xid` is above: its own wish or its parent chain's (a cycle
    /// of transients ends the walk).
    pub fn above(&self, xid: Xid) -> bool {
        let mut w = xid;
        for _ in 0..32 {
            if self.own.get(&w).copied().unwrap_or(false) {
                return true;
            }
            match self.parent.get(&w) {
                Some(&p) if p != xid => w = p,
                _ => return false,
            }
        }
        false
    }

    /// What to tell the desktop (SetAbove), by window: every known window
    /// whose state differs from what it was told (untold = not above), and
    /// every one `retell` marked.
    pub fn changes(&mut self) -> Vec<(Xid, bool)> {
        let mut xids: Vec<Xid> = self.own.keys().copied().collect();
        xids.sort_unstable();
        let mut out = Vec::new();
        for w in xids {
            let on = self.above(w);
            let again = self.again.remove(&w);
            if again || self.told.get(&w).copied().unwrap_or(false) != on {
                self.told.insert(w, on);
                out.push((w, on));
            }
        }
        out
    }

    /// The desktop side came back: tell it again (the next `changes`). A
    /// window told above before is told either way: above again, or not
    /// above when it no longer is (its client asked while the desktop side
    /// was away, and the desktop kept what it was told).
    pub fn retell(&mut self) {
        self.again = self
            .told
            .iter()
            .filter(|(_, on)| **on)
            .map(|(w, _)| *w)
            .collect();
        self.told.clear();
    }

    /// Whether the desktop was last told that `xid` is above.
    pub fn told_above(&self, xid: Xid) -> bool {
        self.told.get(&xid).copied().unwrap_or(false)
    }

    /// The desktop was told `xid`'s layer with the initial state at map
    /// (before `changes` would send it again).
    pub fn mark_told(&mut self, xid: Xid, on: bool) {
        self.told.insert(xid, on);
        self.again.remove(&xid);
    }

    /// Forget what the desktop was told about `xid`: the next `changes`
    /// tells it again (a `NoSuchWindow` answer: the call did not reach it).
    pub fn forget_told(&mut self, xid: Xid) {
        self.told.remove(&xid);
        self.again.remove(&xid);
    }

    /// The desktop's first report of `xid` since it is shown (`on`: above
    /// there; `StateStamps::seen`). It is never the user's change, since the
    /// user has not seen the window yet, so it does not become the window's
    /// wish. When it contradicts what the desktop was told, the telling did
    /// not reach it (a call can overtake the window's tag, before the
    /// desktop knows the window: winstate audit C2): true, and the next
    /// `changes` tells it again.
    pub fn first_report(&mut self, xid: Xid, on: bool) -> bool {
        if self.told_above(xid) && !on {
            self.told.remove(&xid);
            return true;
        }
        false
    }

    /// The desktop reports `xid` above (`on`) or not. When that is not what
    /// it was told, the user changed it there (Always on Top): it becomes
    /// the window's own wish, so a retell repeats it. True: X's
    /// `_NET_WM_STATE` is to follow.
    pub fn desktop(&mut self, xid: Xid, on: bool) -> bool {
        if !self.own.contains_key(&xid) || self.told.get(&xid).copied().unwrap_or(false) == on {
            return false;
        }
        self.told.insert(xid, on);
        self.own.insert(xid, on);
        true
    }
}

/// Keep-below of the shown toplevels (`_NET_WM_STATE_BELOW`): a window
/// asks to stay under every normal window, even while focused. Unlike
/// keep-above there is no transient inheritance: BELOW is the window's own
/// request. `below` is what the client asked, `told` what the desktop was
/// last told (a reconnecting extension gets it again).
#[derive(Debug, Default)]
pub struct Below {
    own: HashMap<Xid, bool>,
    told: HashMap<Xid, bool>,
    again: HashSet<Xid>,
}

impl Below {
    pub fn new() -> Below {
        Below::default()
    }

    /// Window `xid` asks to stay below (`own`).
    pub fn set(&mut self, xid: Xid, own: bool) {
        self.own.insert(xid, own);
    }

    pub fn forget(&mut self, xid: Xid) {
        self.own.remove(&xid);
        self.told.remove(&xid);
        self.again.remove(&xid);
    }

    /// Whether `xid` asks to stay below.
    pub fn below(&self, xid: Xid) -> bool {
        self.own.get(&xid).copied().unwrap_or(false)
    }

    /// What to tell the desktop (SetBelow), by window: every known window
    /// whose state differs from what it was told (untold = not below), and
    /// every one `retell` marked.
    pub fn changes(&mut self) -> Vec<(Xid, bool)> {
        let mut xids: Vec<Xid> = self.own.keys().copied().collect();
        xids.sort_unstable();
        let mut out = Vec::new();
        for w in xids {
            let on = self.below(w);
            let again = self.again.remove(&w);
            if again || self.told.get(&w).copied().unwrap_or(false) != on {
                self.told.insert(w, on);
                out.push((w, on));
            }
        }
        out
    }

    /// The desktop side came back: tell it again (the next `changes`).
    pub fn retell(&mut self) {
        self.again = self
            .told
            .iter()
            .filter(|(_, on)| **on)
            .map(|(w, _)| *w)
            .collect();
        self.told.clear();
    }

    /// Whether the desktop was last told that `xid` stays below.
    pub fn told_below(&self, xid: Xid) -> bool {
        self.told.get(&xid).copied().unwrap_or(false)
    }

    /// Forget what the desktop was told about `xid`: the next `changes`
    /// tells it again (a `NoSuchWindow` answer: the call did not reach it).
    pub fn forget_told(&mut self, xid: Xid) {
        self.told.remove(&xid);
        self.again.remove(&xid);
    }
}

/// What the window sync carries out (winstate audit C1). Window state
/// (keep-above, attention, activation, which window has the keyboard) is
/// told by window tag and needs no coordinates: it syncs
/// whenever the extension is there and compatible. Geometry (positions and
/// sizes both ways, the initial position, X's stacking order, the work
/// area) puts X windows where the desktop has them, so it also needs the
/// desktop's monitors to fit the X screen ([`layout_fits`]). Before, both
/// waited for the layout: with HiDPI off on a scaled desktop, or an X
/// screen smaller than the monitors, keep-above and attention did nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    /// Window state syncs (`State::state_synced`).
    pub state: bool,
    /// Geometry syncs too (`State::synced`).
    pub geometry: bool,
}

/// Which parts of a desktop event the sync takes ([`Reach::takes`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parts {
    pub state: bool,
    pub geometry: bool,
}

impl Reach {
    /// `available`: the extension is there and compatible; `layout`: the
    /// desktop's monitors fit the X screen. Geometry never syncs without
    /// the extension.
    pub fn new(available: bool, layout: bool) -> Reach {
        Reach {
            state: available,
            geometry: available && layout,
        }
    }

    /// The parts of the desktop's event `e` that mean something at this
    /// reach. `Changed` and `GetState`'s snapshot (`State`) have both: their
    /// state bits (window state: the snapshot is the desktop's first report
    /// of a window it had not reported, `StateStamps::snapshot`) and their
    /// rectangles (geometry: a resync). A MoveResize's reply (`Applied`) is
    /// geometry. The stacking order (`Restacked`, `Stacking`) is always
    /// taken: `_NET_CLIENT_LIST_STACKING` follows the desktop even while X
    /// positions do not (only X's own restacking waits for the layout). The
    /// rest (the extension coming and going, monitors, the work area, a
    /// failed request, a window gone) decides the reach itself, or is
    /// handled on its own terms: always taken.
    pub fn takes(self, e: &Event) -> Parts {
        match e {
            Event::Changed { .. } | Event::State(..) => Parts {
                state: self.state,
                geometry: self.geometry,
            },
            Event::Applied { .. } => Parts {
                state: false,
                geometry: self.geometry,
            },
            Event::Available { .. }
            | Event::Unavailable
            | Event::Failed { .. }
            | Event::Maximized { .. }
            | Event::MonitorsChanged(_)
            | Event::AppsChanged(_)
            | Event::MonitorsFailed
            | Event::ShortcutsGrant { .. }
            | Event::WindowGone(..)
            | Event::Monitors(_)
            | Event::WorkArea(_)
            | Event::WorkspaceSwitched
            | Event::WorkspacesChanged(_)
            | Event::Workspaces(_)
            | Event::Restacked(..)
            | Event::Stacking(..)
            | Event::CloseDialogResponse { .. } => Parts {
                state: true,
                geometry: true,
            },
        }
    }
}

/// The newest desktop report of each window's state taken so far (the
/// order stamp of its `Changed`): an older or repeated one is stale. State
/// reports are ordered among themselves, not with geometry's (`Geometry`
/// keeps its own stamps, which only advance while geometry syncs): a
/// MoveResize reply carries no state, so a `Changed` it overtook still has
/// the newest state bits.
#[derive(Debug, Default)]
pub struct StateStamps {
    newest: HashMap<Xid, u32>,
    /// The windows the desktop has reported since they are shown, by this
    /// extension or one before it (`seen`).
    reported: HashSet<Xid>,
}

impl StateStamps {
    pub fn new() -> StateStamps {
        StateStamps::default()
    }

    /// A state report about `xid` stamped `stamp`: true (and it is the
    /// newest now) when it is newer than every one taken for `xid`.
    pub fn take(&mut self, xid: Xid, stamp: u32) -> bool {
        match self.newest.get(&xid) {
            Some(&cur) if !serial_newer(stamp, cur) => false,
            _ => {
                self.newest.insert(xid, stamp);
                self.reported.insert(xid);
                true
            }
        }
    }

    /// Whether a state report about `xid` was taken since it is shown,
    /// whichever extension sent it: when not, the next one is the desktop's
    /// first report of the window (`Layers::first_report`). The extension's
    /// return does not make the next report a first one: the extension that
    /// comes finds every shown window at once (it tags them when it is
    /// enabled), so nothing told after that can overtake a tag, and its
    /// first report of a window it already had is often the user's own
    /// change (its reports of what did not change since went out before the
    /// bridge was subscribed). A window shown while it was away gets its
    /// first report from the snapshot asked for when window state syncs
    /// again (`snapshot`), for the same reason.
    pub fn seen(&self, xid: Xid) -> bool {
        self.reported.contains(&xid)
    }

    /// `GetState`'s report of `xid` (`serial`: the window's `serial` there,
    /// that of the extension's last `Changed` of it, 0 for none yet;
    /// `stamp`: the reply's order stamp): true, and taken, when it is the
    /// desktop's first report of the window. The extension reports each
    /// window once when it gets it (when it is enabled, or the window's tag
    /// arrives, once the desktop shows it) and then only what changes, and
    /// a caller hears its reports only from its first call (other than
    /// `Version` and `Features`) on. A window shown while the extension was
    /// away (the lock screen), or before the bridge's first call at its
    /// start, had that first report go to nobody, so its next `Changed` is a
    /// change (the user's Always on Top, often), not a first report; the
    /// snapshot asked for once window state syncs is the desktop's report
    /// of it, and every `Changed` after it is newer.
    ///
    /// Taken only for what the extension declares: a window it reported
    /// (`serial` not 0) whose report this bridge has not taken (not
    /// `seen`). With `serial` 0 its first `Changed` is still to come (its
    /// tag has just arrived, or the desktop has not shown it yet), and that
    /// one reaches this caller and is the first report: the telling it may
    /// miss (the tag after the call: winstate audit C2) is still told again
    /// then, where a snapshot taken first would have it told again before
    /// that `Changed` and the `Changed` taken as the user's change. A
    /// window reported already is left to its `Changed`: a snapshot can be
    /// older than a telling queued while it was asked for (a telling counts
    /// as told when it is queued), and taken as a report it would undo that
    /// telling as the user's change.
    pub fn snapshot(&mut self, xid: Xid, serial: u32, stamp: u32) -> bool {
        serial != 0 && !self.seen(xid) && self.take(xid, stamp)
    }

    /// The window is no longer shown.
    pub fn forget(&mut self, xid: Xid) {
        self.newest.remove(&xid);
        self.reported.remove(&xid);
    }

    /// The extension went away: a new one numbers its messages afresh. The
    /// windows it reported stay reported (`seen`).
    pub fn reset(&mut self) {
        self.newest.clear();
    }
}

/// At most this many desktop reports wait for a layout ([`LayoutGate`]);
/// past it the oldest go (the resync after the answer has newer ones).
pub const MAX_HELD: usize = 1024;

/// Desktop geometry reports and the layout they are in. A desktop rectangle
/// is logical, and X = logical x S, where S comes with the layout: the
/// extension sends `MonitorsChanged` before the reports of the windows a
/// layout change moved (one main-loop turn's signals, in that order), and
/// `GetMonitors`' answer tells the new S. A report stamped after a
/// `MonitorsChanged` (its order stamp is newer) is in that new layout, so it
/// waits for the answer and is then taken at the S it brings; a report
/// stamped before it is in the layout the bridge has, and is taken at once.
/// (0.3.0 took them all at once: at 2 -> 1 the desktop's move of a window
/// was applied at the old S and put the X window off the X screen.)
#[derive(Debug)]
pub struct LayoutGate<T> {
    /// The stamp of the oldest `MonitorsChanged` whose answer is not taken:
    /// every report after it is in a layout not answered yet.
    pending: Option<u32>,
    /// A `MonitorsChanged` came while a `GetMonitors` was already on its way:
    /// that answer may predate the change, so the next one decides.
    again: bool,
    /// A `GetMonitors` failed since the last answer, and was asked again.
    retried: bool,
    held: std::collections::VecDeque<T>,
}

impl<T> Default for LayoutGate<T> {
    fn default() -> Self {
        LayoutGate {
            pending: None,
            again: false,
            retried: false,
            held: std::collections::VecDeque::new(),
        }
    }
}

/// What a `GetMonitors` answer does to the reports waiting for it.
#[derive(Debug, PartialEq, Eq)]
pub enum Answered<T> {
    /// They are in this layout: take them, in order, at its S.
    Release(Vec<T>),
    /// The answer may predate the newest change: ask again, they wait on.
    AskAgain,
}

impl<T> LayoutGate<T> {
    pub fn new() -> LayoutGate<T> {
        LayoutGate::default()
    }

    /// A `MonitorsChanged` stamped `stamp`; `asked`: a `GetMonitors` was
    /// already on its way (the caller asks only once at a time).
    pub fn changed(&mut self, stamp: u32, asked: bool) {
        if asked {
            self.again = true;
        }
        if self.pending.is_none() {
            self.pending = Some(stamp);
        }
    }

    /// Whether a desktop report stamped `stamp` waits for the layout.
    pub fn holds(&self, stamp: u32) -> bool {
        self.pending.is_some_and(|p| serial_newer(stamp, p))
    }

    /// A report that waits (`holds` said so).
    pub fn hold(&mut self, report: T) {
        if self.held.len() >= MAX_HELD {
            self.held.pop_front();
        }
        self.held.push_back(report);
    }

    /// `GetMonitors` answered and the answer is taken (S is the layout's).
    pub fn answered(&mut self) -> Answered<T> {
        self.retried = false;
        if self.pending.is_some() && std::mem::take(&mut self.again) {
            return Answered::AskAgain;
        }
        self.pending = None;
        self.again = false;
        Answered::Release(self.held.drain(..).collect())
    }

    /// `GetMonitors` failed (no answer is coming for it). The first failure
    /// since the last answer says to ask once more (`true`), and what waits
    /// waits on for that answer: the windows a layout change moved get their
    /// place in it. A second one drops what waited (`false`, as `reset`): the
    /// next monitor change asks again, and its answer's resync carries the
    /// desktop's state. (0.3.0 never asked again after a failure.)
    pub fn failed(&mut self) -> bool {
        if self.retried {
            self.reset();
            false
        } else {
            self.retried = true;
            true
        }
    }

    /// The extension came or went, or `GetMonitors` failed twice: what
    /// waited is dropped (the next answer and its resync carry the
    /// desktop's state).
    pub fn reset(&mut self) {
        self.pending = None;
        self.again = false;
        self.retried = false;
        self.held.clear();
    }

    /// How many reports wait for the new layout.
    #[cfg(test)]
    pub fn waiting(&self) -> usize {
        self.held.len()
    }
}

/// Whether the desktop's monitors fit the X screen of size `screen` one to
/// one **in X space**: every monitor's logical rectangle times `scale` lies
/// on the X screen and the screen is exactly their bounds, which the window
/// geometry sync needs (it puts X windows where the desktop has them, and
/// pointer input reaches only the X screen). `scale` is S from
/// [`hidpi_scale`]; 1 is the old behaviour (a scaled monitor keeps the
/// geometry sync off, because X and the desktop would be in different
/// spaces; window state needs no coordinates, see [`Reach`]). Otherwise why
/// not.
pub fn layout_fits(monitors: &[MonitorInfo], screen: (u16, u16), scale: u32) -> Result<(), String> {
    let scale = scale.max(1);
    if monitors.is_empty() {
        return Err("the desktop reports no monitors".into());
    }
    let (sw, sh) = (i32::from(screen.0), i32::from(screen.1));
    if scale == 1 {
        // HiDPI off: the old rule, unchanged - an unscaled layout inside a
        // larger fixed-size X screen (Xvfb) still syncs; a scaled monitor
        // cannot, because X and the desktop would be in different spaces.
        for m in monitors {
            if (m.scale - 1.0).abs() > 1e-6 {
                return Err(format!(
                    "monitor {} is scaled {}x: the geometry sync needs unscaled monitors with HiDPI off",
                    m.index, m.scale
                ));
            }
            let r = m.rect;
            if r.x < 0 || r.y < 0 || r.x + r.w > sw || r.y + r.h > sh {
                return Err(format!(
                    "monitor {} at {}x{}+{}+{} lies outside the {sw}x{sh} X screen",
                    m.index, r.w, r.h, r.x, r.y
                ));
            }
        }
        return Ok(());
    }
    let space = Space::new(scale);
    let mut bounds: Option<Rect> = None;
    for m in monitors {
        let r = space.to_x(m.rect);
        if r.x < 0 || r.y < 0 || r.x + r.w > sw || r.y + r.h > sh {
            return Err(format!(
                "monitor {} at {}x{}+{}+{} lies outside the {sw}x{sh} X screen (S = {scale})",
                m.index, r.w, r.h, r.x, r.y
            ));
        }
        bounds = Some(match bounds {
            None => r,
            Some(b) => {
                let x = b.x.min(r.x);
                let y = b.y.min(r.y);
                let right = (b.x + b.w).max(r.x + r.w);
                let bottom = (b.y + b.h).max(r.y + r.h);
                Rect::new(x, y, right - x, bottom - y)
            }
        });
    }
    if let Some(b) = bounds
        && (b.x, b.y, b.w, b.h) != (0, 0, sw, sh)
    {
        return Err(format!(
            "the scaled layout is {}x{}+{}+{} but the X screen is {sw}x{sh} (S = {scale})",
            b.w, b.h, b.x, b.y
        ));
    }
    Ok(())
}

/// Demands-attention of the shown toplevels from their hints (WM_HINTS
/// UrgencyHint, _NET_WM_STATE_DEMANDS_ATTENTION: design_x_capability_gaps.md
/// B), and what the desktop was told.
#[derive(Debug, Default)]
pub struct Attention {
    told: HashMap<Xid, bool>,
    /// Asked to demand attention since the last `hint` (`ask`).
    asked: HashSet<Xid>,
}

impl Attention {
    pub fn new() -> Attention {
        Attention::default()
    }

    /// The window's hints ask for attention or not: what to tell the
    /// desktop (SetDemandsAttention), if anything (untold = no attention):
    /// a change, or attention again after `ask`.
    pub fn hint(&mut self, xid: Xid, on: bool) -> Option<bool> {
        let asked = self.asked.remove(&xid);
        let was = self.told.insert(xid, on).unwrap_or(false);
        (was != on || (asked && on)).then_some(on)
    }

    /// The window manager is asked to make `xid` demand attention (an
    /// activation the raise gating refused, or the client's
    /// `_NET_WM_STATE` request): the next `hint` with attention tells the
    /// desktop again even when it was told so already. mutter decides at
    /// each request (`meta_window_set_demands_attention`, core/window.c,
    /// sets its flag only for a window that is covered, minimised or on
    /// another workspace: "If the window's in full view, there's no point
    /// setting the flag"), so a window refused in full view and refused
    /// again once covered demands attention then.
    pub fn ask(&mut self, xid: Xid) {
        self.asked.insert(xid);
    }

    pub fn forget(&mut self, xid: Xid) {
        self.told.remove(&xid);
        self.asked.remove(&xid);
    }

    /// Whether the desktop was last told that `xid` demands attention.
    pub fn told(&self, xid: Xid) -> bool {
        self.told.get(&xid).copied().unwrap_or(false)
    }

    /// The desktop was told `xid`'s attention with the initial state at map
    /// (before `hint` would send it again).
    pub fn mark_told(&mut self, xid: Xid, on: bool) {
        self.told.insert(xid, on);
        self.asked.remove(&xid);
    }

    /// Forget what the desktop was told about `xid`'s attention: the next
    /// `hint` tells it again (a `NoSuchWindow` answer: the call did not
    /// reach it).
    pub fn forget_told(&mut self, xid: Xid) {
        self.told.remove(&xid);
    }

    /// The desktop side came back: the windows to tell again.
    pub fn retell(&self) -> Vec<Xid> {
        let mut v: Vec<Xid> = self
            .told
            .iter()
            .filter(|(_, on)| **on)
            .map(|(w, _)| *w)
            .collect();
        v.sort_unstable();
        v
    }
}

/// The extension's requests and events (pure data; the client is `bus`).
/// A request to the extension, about window `xid` of our display.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // the extension's full API; this phase uses part of it
pub enum Request {
    MoveResize {
        xid: Xid,
        rect: Rect,
        flags: u32,
    },
    SetInitialPosition {
        xid: Xid,
        x: i32,
        y: i32,
    },
    /// Like `SetInitialPosition`, but as a user move: mutter does not keep
    /// the first frame out of the work area (an override-redirect window
    /// inside GNOME's top bar stays at its X position), when the extension
    /// has `or-unconstrained`.
    SetInitialPositionUnconstrained {
        xid: Xid,
        x: i32,
        y: i32,
    },
    SetInitialState {
        xid: Xid,
        above: bool,
        attention: bool,
        /// The declared X type the desktop is to apply before the first
        /// show: 1 UTILITY, 2 TOOLBAR, 3 SPLASHSCREEN; 0 no key.
        type_: u32,
        /// Skip-taskbar at map, when the extension has the feature.
        skip_taskbar: Option<bool>,
        /// The window's `_NET_WM_USER_TIME` in compositor time (0: an
        /// explicit zero), when the extension has `map-focus`.
        user_time: Option<u32>,
        /// WM_HINTS input false and no WM_TAKE_FOCUS, when the extension
        /// has `map-focus`.
        no_input: Option<bool>,
        /// The window's own requested rectangle in desktop (logical) space:
        /// where the desktop places it before it maximises it, so the first
        /// unmaximise restores there (V26), when the extension has
        /// `initial-restore`.
        restore_rect: Option<Rect>,
        /// Minimise before the window's first frame (V26), when the
        /// extension has `initial-minimized`.
        minimized: Option<bool>,
        /// The workspace the window opens on (`_NET_WM_DESKTOP`, read once
        /// at manage): an index, or -1 for all workspaces (sticky), when the
        /// extension has `workspace-requests` or `sticky`.
        workspace: Option<i32>,
        /// Maximise axes before the window's first frame (E10), when the
        /// extension has `maximize-axes`: `Meta.MaximizeFlags`, as the
        /// client's pre-map `_NET_WM_STATE` asked.
        maximize_axes: Option<u32>,
    },
    /// Maximise or restore one axis (or both) after map (E10), when the
    /// extension has `maximize-axes`: `axes` is `Meta.MaximizeFlags`.
    SetMaximized {
        xid: Xid,
        axes: u32,
        on: bool,
    },
    /// The window's `_NET_WM_WINDOW_OPACITY` as mutter's 8-bit value
    /// (`wmstate::opacity_u8`), 255 opaque, when the extension has
    /// `opacity`. Sent before the first commit at map and after that at
    /// most once per frame.
    SetOpacity {
        xid: Xid,
        opacity: u8,
    },
    /// Whether the window is never focusable on the desktop (an on-screen keyboard, or an
    /// override-redirect toplevel): a click may raise it but leaves the keyboard where it was.
    SetNoFocus {
        xid: Xid,
        on: bool,
    },
    /// Whether a granted keyboard grab of the window may inhibit the
    /// desktop's shortcuts silently (`shortcuts-inhibit`): the window's own
    /// process granted its tagged window, so GNOME's dialog is skipped where
    /// its own Xwayland shows none. The extension applies it before it
    /// replies, so a request sent after the reply is handled after the grant.
    SetShortcutsInhibitGrant {
        xid: Xid,
        granted: bool,
    },
    /// Whether showing the desktop hides the window on GNOME's own Xwayland
    /// (`wmstate::show_desktop_hides`; an override-redirect window never), so
    /// the desktop hides it too although its skip-taskbar keeps mutter from
    /// doing so, when the extension has `show-desktop-hides` (E9b). Told at
    /// map, on a change, and again when the extension comes back.
    SetShowDesktopHides {
        xid: Xid,
        hides: bool,
    },
    Activate {
        xid: Xid,
        timestamp: u32,
    },
    Focus {
        xid: Xid,
        timestamp: u32,
    },
    Raise {
        xid: Xid,
    },
    /// A raise by GNOME's rule, when the extension has `restack`: raise only
    /// while the keyboard is on the requesting process, or when `timestamp`
    /// (the window's user time in compositor time) is not older than the
    /// focused window's.
    RaiseIf {
        xid: Xid,
        timestamp: u32,
    },
    Lower {
        xid: Xid,
    },
    SetAbove {
        xid: Xid,
        on: bool,
    },
    SetBelow {
        xid: Xid,
        on: bool,
    },
    SetSkipTaskbar {
        xid: Xid,
        on: bool,
    },
    SetDemandsAttention {
        xid: Xid,
        on: bool,
    },
    Stick {
        xid: Xid,
        on: bool,
    },
    SetWorkspace {
        xid: Xid,
        index: i32,
    },
    /// Activate workspace `index`, as mutter's `_NET_CURRENT_DESKTOP`
    /// client message does. `timestamp` is the X message's time as mutter
    /// takes it (0: the current time).
    ActivateWorkspace {
        index: i32,
        timestamp: u32,
    },
    /// Set the workspace count preference, as mutter's
    /// `_NET_NUMBER_OF_DESKTOPS` client message does.
    SetNumWorkspaces {
        count: i32,
    },
    /// Set the workspace names preference, as mutter's write of
    /// `_NET_DESKTOP_NAMES` does.
    SetWorkspaceNames {
        names: Vec<String>,
    },
    /// Show or unshow the desktop, as mutter's `_NET_SHOWING_DESKTOP`
    /// client message does (an unshow also focuses the default window), at
    /// the desktop's current time: mutter ignores the message's data past
    /// the flag. Only to an extension with `show-desktop` (none yet: mutter
    /// 50.1 exports no way to show the desktop).
    ShowDesktop {
        on: bool,
    },
    Minimize {
        xid: Xid,
        on: bool,
    },
    /// Show (`false`) or hide (`true`) the shell's "not responding" dialog
    /// for the window (the extension's `not-responding` feature).
    SetAlive {
        xid: Xid,
        alive: bool,
    },
    GetState,
    GetMonitors,
    GetWorkArea,
    GetWorkspaces,
}

/// What is to be done about a request once the extension went and came back,
/// as at every lock of the screen ([`Request::after_return`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterReturn {
    /// The extension keeps it, and forgets it when it goes: told again as it
    /// is then (`State::state_turn`; the grants where the extension comes).
    ToldAgain,
    /// mutter keeps it with the window: told once is enough. Asked while the
    /// extension is away, it waits (`Sync::tell`).
    Waits,
    /// Only for a window that opens: one that opened while the extension was
    /// away stays as mutter made it (docs/extension.md).
    AtMap,
    /// A question, an act of its moment, or geometry, which follows the
    /// desktop's answer to `GetState`.
    Nothing,
}

#[cfg_attr(not(feature = "gnome"), allow(dead_code))] // the D-Bus client's
impl Request {
    /// No `_` here: whoever adds a request says what a return makes of it, and
    /// `everything_the_extension_forgets_is_told_again` checks that it is so.
    pub fn after_return(&self) -> AfterReturn {
        match self {
            Request::SetOpacity { .. }
            | Request::SetNoFocus { .. }
            | Request::SetShortcutsInhibitGrant { .. }
            | Request::SetShowDesktopHides { .. }
            | Request::SetAbove { .. }
            | Request::SetBelow { .. }
            | Request::SetSkipTaskbar { .. }
            | Request::SetDemandsAttention { .. }
            | Request::SetAlive { .. } => AfterReturn::ToldAgain,
            Request::Stick { .. } | Request::SetWorkspace { .. } => AfterReturn::Waits,
            Request::SetInitialPosition { .. }
            | Request::SetInitialPositionUnconstrained { .. }
            | Request::SetInitialState { .. } => AfterReturn::AtMap,
            // (while the extension is away xdg-shell maximises)
            Request::SetMaximized { .. }
            | Request::MoveResize { .. }
            | Request::Activate { .. }
            | Request::Focus { .. }
            | Request::Raise { .. }
            | Request::RaiseIf { .. }
            | Request::Lower { .. }
            | Request::ActivateWorkspace { .. }
            | Request::SetNumWorkspaces { .. }
            | Request::SetWorkspaceNames { .. }
            | Request::ShowDesktop { .. }
            | Request::Minimize { .. }
            | Request::GetState
            | Request::GetMonitors
            | Request::GetWorkArea
            | Request::GetWorkspaces => AfterReturn::Nothing,
        }
    }

    pub fn method(&self) -> &'static str {
        match self {
            Request::MoveResize { .. } => "MoveResize",
            Request::SetInitialPosition { .. } => "SetInitialPosition",
            Request::SetInitialPositionUnconstrained { .. } => "SetInitialPositionUnconstrained",
            Request::SetInitialState { .. } => "SetInitialState",
            Request::SetMaximized { .. } => "SetMaximized",
            Request::SetOpacity { .. } => "SetOpacity",
            Request::SetNoFocus { .. } => "SetNoFocus",
            Request::SetShortcutsInhibitGrant { .. } => "SetShortcutsInhibitGrant",
            Request::SetShowDesktopHides { .. } => "SetShowDesktopHides",
            Request::Activate { .. } => "Activate",
            Request::Focus { .. } => "Focus",
            Request::Raise { .. } => "Raise",
            Request::RaiseIf { .. } => "RaiseIf",
            Request::Lower { .. } => "Lower",
            Request::SetAbove { .. } => "SetAbove",
            Request::SetBelow { .. } => "SetBelow",
            Request::SetSkipTaskbar { .. } => "SetSkipTaskbar",
            Request::SetDemandsAttention { .. } => "SetDemandsAttention",
            Request::Stick { .. } => "Stick",
            Request::SetWorkspace { .. } => "SetWorkspace",
            Request::ActivateWorkspace { .. } => "ActivateWorkspace",
            Request::SetNumWorkspaces { .. } => "SetNumWorkspaces",
            Request::SetWorkspaceNames { .. } => "SetWorkspaceNames",
            Request::ShowDesktop { .. } => "ShowDesktop",
            Request::Minimize { .. } => "Minimize",
            Request::SetAlive { .. } => "SetAlive",
            Request::GetState => "GetState",
            Request::GetMonitors => "GetMonitors",
            Request::GetWorkArea => "GetWorkArea",
            Request::GetWorkspaces => "GetWorkspaces",
        }
    }

    pub fn xid(&self) -> Option<Xid> {
        match *self {
            Request::MoveResize { xid, .. }
            | Request::SetInitialPosition { xid, .. }
            | Request::SetInitialPositionUnconstrained { xid, .. }
            | Request::SetInitialState { xid, .. }
            | Request::SetMaximized { xid, .. }
            | Request::SetOpacity { xid, .. }
            | Request::SetNoFocus { xid, .. }
            | Request::SetShortcutsInhibitGrant { xid, .. }
            | Request::SetShowDesktopHides { xid, .. }
            | Request::Activate { xid, .. }
            | Request::Focus { xid, .. }
            | Request::Raise { xid }
            | Request::RaiseIf { xid, .. }
            | Request::Lower { xid }
            | Request::SetAbove { xid, .. }
            | Request::SetBelow { xid, .. }
            | Request::SetSkipTaskbar { xid, .. }
            | Request::SetDemandsAttention { xid, .. }
            | Request::Stick { xid, .. }
            | Request::SetWorkspace { xid, .. }
            | Request::Minimize { xid, .. }
            | Request::SetAlive { xid, .. } => Some(xid),
            Request::GetState
            | Request::GetMonitors
            | Request::GetWorkArea
            | Request::GetWorkspaces
            | Request::ActivateWorkspace { .. }
            | Request::SetNumWorkspaces { .. }
            | Request::SetWorkspaceNames { .. }
            | Request::ShowDesktop { .. } => None,
        }
    }
}

/// A window as `GetState` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowState {
    pub xid: Xid,
    /// The show its tag names.
    pub show: Show,
    pub rect: Rect,
    pub monitor: i32,
    /// `ALL_WORKSPACES` when on all.
    pub workspace: i32,
    /// `st` bits.
    pub flags: u32,
    /// The serial of its last `Changed` (0: none yet).
    pub serial: u32,
    /// Mapped on the desktop yet.
    pub shown: bool,
}

/// A monitor as `GetMonitors` reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct MonitorInfo {
    pub index: i32,
    pub rect: Rect,
    pub work_area: Rect,
    pub scale: f64,
    pub primary: bool,
}

/// What comes back from the extension.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(not(feature = "gnome"), allow(dead_code))] // the D-Bus client's
pub enum Event {
    /// The extension is there and compatible (at start, or it came
    /// back): resync with `GetState`.
    Available {
        version: u32,
        features: Vec<String>,
    },
    /// It went away (or the session bus did): fall back.
    Unavailable,
    /// The reply to a MoveResize.
    Applied {
        xid: Xid,
        show: Show,
        requested: Rect,
        applied: Rect,
        /// The reply's order stamp (`Stamp`).
        wire: u32,
    },
    /// The reply to a SetMaximized: the extension carried it out (or kept
    /// it as the window's waiting initial state) before it answered, and
    /// mutter sent the window's configures for it then
    /// (meta_window_wayland_configure), so they are ahead of anything the
    /// bridge sends the compositor after this (E10's first-frame fence).
    Maximized {
        xid: Xid,
        show: Show,
    },
    /// A request about `xid` failed. Every MoveResize ends in exactly
    /// one `Applied` or `Failed`, every SetMaximized in one `Maximized` or
    /// `Failed`. `answered`: the extension answered with
    /// an error (the request did nothing); otherwise it timed out or the
    /// connection went, and the desktop may still carry it out.
    Failed {
        xid: Xid,
        show: Show,
        method: &'static str,
        error: String,
        answered: bool,
    },
    Changed {
        xid: Xid,
        show: Show,
        rect: Rect,
        monitor: i32,
        workspace: i32,
        flags: u32,
        serial: u32,
        /// The signal's order stamp (`Stamp`).
        wire: u32,
    },
    /// Our display's windows (and shows), bottom to top, and the order stamp.
    Restacked(Vec<(Xid, Show)>, u32),
    /// Our display's windows in the desktop's true stacking order (hidden
    /// windows at their real position, not first), and the order stamp.
    Stacking(Vec<(Xid, Show)>, u32),
    /// The monitors or work areas changed (and the order stamp: the reports
    /// after it are in the new layout, `LayoutGate`).
    MonitorsChanged(u32),
    /// The shell rescanned its application directories (a generated desktop
    /// entry was picked up), and the order stamp.
    AppsChanged(u32),
    /// `GetMonitors` failed (no answer is coming for it).
    MonitorsFailed,
    /// The extension applied `SetShortcutsInhibitGrant` for `xid`.
    ShortcutsGrant {
        xid: Xid,
        show: Show,
        granted: bool,
    },
    WindowGone(Xid, Show),
    /// Our display's windows, bottom to top, and the reply's order stamp.
    State(Vec<WindowState>, u32),
    Monitors(Vec<MonitorInfo>),
    /// The active workspace's work area across every monitor (`GetWorkArea`).
    WorkArea(Rect),
    /// Another workspace became active (the first switch is when mutter
    /// publishes `_NET_CURRENT_DESKTOP`).
    WorkspaceSwitched,
    /// The desktop's workspaces changed (and the order stamp): ask
    /// `GetWorkspaces`.
    WorkspacesChanged(u32),
    /// The desktop's workspaces (`GetWorkspaces`' reply).
    Workspaces(Workspaces),
    /// The shell's "not responding" dialog answered: WAIT = 0,
    /// FORCE_CLOSE = 1 (mutter's `Meta.CloseDialogResponse`).
    CloseDialogResponse {
        xid: Xid,
        show: Show,
        response: u32,
    },
}

/// An order stamp: the extension's D-Bus message serial. Its replies and
/// signals all leave gnome-shell on one connection, so their serials are
/// the order the desktop sent them in; the client's threads deliver
/// replies (the worker) and signals (the signal thread) in either order,
/// so the reverse thread drops what is older than what it has already
/// taken (`serial_newer`).
#[allow(dead_code)] // documentation of the `wire` fields
pub type Stamp = u32;

/// Without `--features gnome` there is no D-Bus client: no window sync, the
/// 0.1.2 behaviour (`Client::spawn` says so).
#[cfg(not(feature = "gnome"))]
pub mod bus {
    pub use super::{Event, Request};

    /// Never made: `spawn` fails.
    pub enum Client {}

    impl Client {
        pub fn spawn(_display: u32) -> std::io::Result<Client> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "this bridge was built without D-Bus (--features gnome)",
            ))
        }

        pub fn send(&self, _: Request, _: super::Show) {
            match *self {}
        }

        pub fn fd(&self) -> std::os::fd::RawFd {
            match *self {}
        }

        pub fn events(&self) -> std::iter::Empty<Event> {
            match *self {}
        }
    }
}

/// The D-Bus client of the extension.
///
/// Wire contract, as contrib/gnome-shell/xwlbridge-windows@xwlbridge
/// serves it: bus name `BUS_NAME`, object `PATH`, interface `IFACE`.
/// - `Version() -> u` (at least `MIN_VERSION`), `Features() -> as` (empty
///   when mutter has no window tags; `move-resize` is required);
/// - `MoveResize(s tag, i x, i y, i w, i h, u flags) -> (iiii)`: the
///   rectangle applied (after clamping; a new size is the one asked for
///   until the client has drawn it);
/// - `SetInitialPosition(s tag, i x, i y)`,
///   `SetInitialPositionUnconstrained(s tag, i x, i y)` (a user move, so
///   mutter keeps it out of the work area's constraint),
///   `SetInitialState(s tag, a{sv} state)` (keys `above`, `attention`,
///   `type`, `skip_taskbar`, `user_time`, `no_input`, `restore_rect`,
///   `minimized`, `workspace` i: -1 for all workspaces, `maximize_axes`),
///   `SetMaximized(s tag, u axes, b on)` (`axes` is `Meta.MaximizeFlags`:
///   1 horizontal, 2 vertical, 3 both),
///   `SetNoFocus(s tag, b on)`, `SetShowDesktopHides(s tag, b hides)`,
///   `Activate(s tag, u timestamp)`, `Focus(s tag, u timestamp)`,
///   `Raise(s tag)`, `RaiseIf(s tag, u timestamp)`, `Lower(s tag)`,
///   `SetAbove(s tag, b)`, `SetBelow(s tag, b)`, `SetDemandsAttention(s tag, b)`,
///   `Stick(s tag, b)`, `SetWorkspace(s tag, i index)`,
///   `ActivateWorkspace(i index, u timestamp)`,
///   `SetNumWorkspaces(i count)`, `SetWorkspaceNames(as names)`,
///   `Minimize(s tag, b)`, `SetAlive(s tag, b alive)` (the shell's
///   "not responding" dialog: `false` shows it, `true` hides it);
/// - `GetState() -> a(sa{sv})`: the caller's windows bottom to top, each
///   with `rect` (iiii), `monitor` i, `workspace` i, `flags` u (`st` bits),
///   `serial` u (of its last `Changed`), `shown` b, `stack` u;
/// - `GetMonitors() -> a(i(iiii)(iiii)db)`: index, geometry, work area,
///   scale, primary;
/// - signals, sent only to the bus names of the process owning the window
///   (a caller becomes a recipient with its first call of anything but
///   `Version` and `Features`: here the first call after `Available`):
///   `Changed(s tag, (iiii) rect, i monitor, i workspace, u flags,
///   u serial)` (coalesced, one per window per main-loop turn, only when
///   something differs; the serial is one counter for all), `Restacked(as
///   tags)` (bottom to top), `Stacking(as tags)` (the true order, hidden
///   windows at their real position), `MonitorsChanged()`,
///   `WorkspacesChanged()` (call `GetWorkspaces`), `AppsChanged()` (the
///   shell rescanned its application directories, coalesced to at most one
///   per 500 ms), `WindowGone(s tag)`, `CloseDialogResponse(s tag,
///   u response)` (WAIT = 0, FORCE_CLOSE = 1; unicast to the owner);
/// - errors: `org.xwlbridge.Windows1.Error.NoSuchWindow` for a tag that is
///   not a window of the caller's process.
#[cfg(feature = "gnome")]
pub mod bus {
    use std::collections::HashMap;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use zbus::blocking::{Connection, MessageIterator, Proxy};
    use zbus::message::Type as MsgType;
    use zbus::proxy::CacheProperties;
    use zbus::zvariant::OwnedValue;

    use super::{Rect, Show, WorkspaceInfo, Workspaces, Xid, tag, tag_window};

    pub const BUS_NAME: &str = "org.xwlbridge.Windows";
    pub const PATH: &str = "/org/xwlbridge/Windows";
    pub const IFACE: &str = "org.xwlbridge.Windows1";
    /// The oldest interface revision this client works with; later ones only
    /// add (their additions are announced in `Features`).
    pub const MIN_VERSION: u32 = 1;
    /// The feature the window sync cannot do without.
    pub const REQUIRED_FEATURE: &str = "move-resize";

    /// Longest wait for a reply: gnome-shell answers in milliseconds, and a
    /// MoveResize stuck longer must not keep its window from syncing.
    const CALL_TIMEOUT: Duration = Duration::from_secs(2);

    pub use super::{Event, MonitorInfo, Request, WindowState};

    pub(super) type Quad = (i32, i32, i32, i32);
    pub(super) type ChangedBody = (String, Quad, i32, i32, u32, u32);
    pub(super) type StateBody = Vec<(String, HashMap<String, OwnedValue>)>;
    pub(super) type MonitorBody = (i32, Quad, Quad, f64, bool);
    pub(super) type WorkspaceBody = (String, Quad, Vec<Quad>);
    /// `GetWorkspaces`' reply from an extension with `showing-desktop`.
    pub(super) type WorkspacesBody = (i32, Vec<WorkspaceBody>, bool);
    /// `GetWorkspaces`' reply from one without it (E7).
    pub(super) type WorkspacesBodyE7 = (i32, Vec<WorkspaceBody>);

    fn rect(q: Quad) -> Rect {
        Rect::new(q.0, q.1, q.2, q.3)
    }

    /// `Changed` (of order stamp `wire`) as an event, if it is about a
    /// window of `display`.
    pub(super) fn changed_event(display: u32, b: ChangedBody, wire: u32) -> Option<Event> {
        let (t, r, monitor, workspace, flags, serial) = b;
        let (xid, show) = tag_window(&t, display)?;
        Some(Event::Changed {
            xid,
            show,
            rect: rect(r),
            monitor,
            workspace,
            flags,
            serial,
            wire,
        })
    }

    /// `CloseDialogResponse` (WAIT=0, FORCE_CLOSE=1) as an event, if it is
    /// about a window of `display`.
    pub(super) fn close_dialog_event(display: u32, b: (String, u32)) -> Option<Event> {
        let (xid, show) = tag_window(&b.0, display)?;
        Some(Event::CloseDialogResponse {
            xid,
            show,
            response: b.1,
        })
    }

    /// `GetState`'s reply as an event: our display's windows only (one
    /// without a `rect` is dropped; other missing keys read as 0/false).
    pub(super) fn state_event(display: u32, b: StateBody, wire: u32) -> Event {
        Event::State(
            b.into_iter()
                .filter_map(|(t, props)| {
                    let get = |k: &str| props.get(k).and_then(|v| v.try_clone().ok());
                    let int = |k: &str| get(k).and_then(|v| i32::try_from(v).ok()).unwrap_or(0);
                    let uint = |k: &str| get(k).and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
                    let (xid, show) = tag_window(&t, display)?;
                    Some(WindowState {
                        xid,
                        show,
                        rect: rect(get("rect").and_then(|v| Quad::try_from(v).ok())?),
                        monitor: int("monitor"),
                        workspace: int("workspace"),
                        flags: uint("flags"),
                        serial: uint("serial"),
                        shown: get("shown")
                            .and_then(|v| bool::try_from(v).ok())
                            .unwrap_or(false),
                    })
                })
                .collect(),
            wire,
        )
    }

    pub(super) fn monitors_event(b: Vec<MonitorBody>) -> Event {
        Event::Monitors(
            b.into_iter()
                .map(|(index, r, wa, scale, primary)| MonitorInfo {
                    index,
                    rect: rect(r),
                    work_area: rect(wa),
                    scale,
                    primary,
                })
                .collect(),
        )
    }

    pub(super) fn workspaces_event(
        (active, list, showing_desktop): (i32, Vec<WorkspaceBody>, Option<bool>),
    ) -> Event {
        Event::Workspaces(Workspaces {
            active,
            showing_desktop,
            list: list
                .into_iter()
                .map(|(name, area, monitors)| WorkspaceInfo {
                    name,
                    area: rect(area),
                    monitors: monitors.into_iter().map(rect).collect(),
                })
                .collect(),
        })
    }

    pub(super) fn restacked_event(display: u32, tags: Vec<String>, wire: u32) -> Event {
        Event::Restacked(
            tags.iter().filter_map(|t| tag_window(t, display)).collect(),
            wire,
        )
    }

    /// A message's order stamp (`super::Stamp`).
    fn wire(msg: &zbus::Message) -> u32 {
        msg.primary_header().serial_num().get()
    }

    /// An eventfd: readable while events wait.
    struct Wake(OwnedFd);

    impl Wake {
        fn new() -> std::io::Result<Wake> {
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Wake(unsafe { OwnedFd::from_raw_fd(fd) }))
        }

        fn wake(&self) {
            let one: u64 = 1;
            unsafe { libc::write(self.0.as_raw_fd(), (&one as *const u64).cast(), 8) };
        }

        fn clear(&self) {
            let mut v: u64 = 0;
            unsafe { libc::read(self.0.as_raw_fd(), (&mut v as *mut u64).cast(), 8) };
        }
    }

    /// The client's threads' inputs.
    enum Cmd {
        /// A request, and the show its window's tag names (0: none).
        Req(Request, Show),
        /// The bus name's owner changed (its new unique name, if any).
        Owner(Option<String>),
        /// The signal stream ended: the session bus is gone.
        BusLost,
        /// The client was dropped: close the connection (which ends the
        /// signal threads) and stop.
        Quit,
    }

    /// What the threads share.
    struct Shared {
        events: Sender<Event>,
        wake: Wake,
        available: AtomicBool,
        /// The extension's unique name while it is available: signals from
        /// anyone else are dropped (anyone may emit on our path).
        owner: Mutex<Option<String>>,
    }

    impl Shared {
        fn emit(&self, e: Event) {
            if self.events.send(e).is_ok() {
                self.wake.wake();
            }
        }
    }

    /// The client: `send` never blocks; events are drained with `events`
    /// when `fd` is readable (or at any time). Every request about a window
    /// names it by the tag of its current show,
    /// `xwlbridge:<display>:0x<xid>:<show>` (`super::tag`), and every reply
    /// and signal about a window carries the show its tag names, so the
    /// reverse thread can drop what is about an earlier show of the XID.
    pub struct Client {
        cmds: Sender<Cmd>,
        events: Receiver<Event>,
        shared: Arc<Shared>,
    }

    impl Client {
        /// Starts the client for display `:display` on the session bus. The
        /// connection is made on the client's thread, so this never waits for
        /// the bus.
        pub fn spawn(display: u32) -> std::io::Result<Client> {
            Client::spawn_at(display, None)
        }

        /// The same on the bus at `address` (tests: a private bus).
        pub fn spawn_at(display: u32, address: Option<String>) -> std::io::Result<Client> {
            let (cmds, cmd_rx) = channel();
            let (ev_tx, events) = channel();
            let shared = Arc::new(Shared {
                events: ev_tx,
                wake: Wake::new()?,
                available: AtomicBool::new(false),
                owner: Mutex::new(None),
            });
            let (s, tx) = (shared.clone(), cmds.clone());
            std::thread::Builder::new()
                .name("winsync".into())
                .spawn(move || {
                    Worker {
                        display,
                        shared: s,
                        conn: None,
                        proxy: None,
                        logged: Vec::new(),
                        announced: false,
                    }
                    .run(address, tx, cmd_rx)
                })?;
            Ok(Client {
                cmds,
                events,
                shared,
            })
        }

        /// Queues a request about show `show` of its window (0 for a request
        /// about no window): dropped, or for a MoveResize or a SetMaximized
        /// answered with `Failed`, while the extension is unavailable.
        pub fn send(&self, r: Request, show: Show) {
            let _ = self.cmds.send(Cmd::Req(r, show));
        }

        /// Whether the extension is there and compatible right now.
        #[allow(dead_code)] // the reverse thread follows Available/Unavailable
        pub fn available(&self) -> bool {
            self.shared.available.load(Ordering::Relaxed)
        }

        /// Readable while events wait (for the caller's poll).
        pub fn fd(&self) -> RawFd {
            self.shared.wake.0.as_raw_fd()
        }

        /// Every event waiting; never blocks.
        pub fn events(&self) -> impl Iterator<Item = Event> + '_ {
            self.shared.wake.clear();
            self.events.try_iter()
        }
    }

    impl Drop for Client {
        fn drop(&mut self) {
            let _ = self.cmds.send(Cmd::Quit);
        }
    }

    struct Worker {
        display: u32,
        shared: Arc<Shared>,
        conn: Option<Connection>,
        /// A proxy on the extension's unique name, while it is available.
        proxy: Option<Proxy<'static>>,
        /// Every reason it was unavailable that was logged: each is logged
        /// once (the extension goes and comes back with every screen lock),
        /// later ones only verbosely.
        logged: Vec<String>,
        /// Whether its being available was logged.
        announced: bool,
    }

    impl Worker {
        fn run(mut self, address: Option<String>, tx: Sender<Cmd>, rx: Receiver<Cmd>) {
            match connect(address.as_deref()) {
                Ok(conn) => {
                    // subscribe before asking, so an owner change can't
                    // fall between the answer and the subscription
                    match self.subscribe(&conn, tx) {
                        Ok(()) => {
                            let owner = name_owner(&conn);
                            self.conn = Some(conn);
                            self.owner_changed(owner);
                        }
                        Err(e) => self.unavailable(&format!("can't subscribe: {e}")),
                    }
                }
                Err(e) => self.unavailable(&format!("no session bus: {e}")),
            }
            for cmd in rx {
                match cmd {
                    Cmd::Req(r, show) => self.request(r, show),
                    Cmd::Owner(o) => self.owner_changed(o),
                    Cmd::BusLost => {
                        self.conn = None;
                        self.unavailable("lost the session bus");
                    }
                    Cmd::Quit => break,
                }
            }
            self.proxy = None;
            if let Some(conn) = self.conn.take() {
                let _ = conn.close();
            }
        }

        fn subscribe(&self, conn: &Connection, tx: Sender<Cmd>) -> zbus::Result<()> {
            let owners = zbus::MatchRule::builder()
                .msg_type(MsgType::Signal)
                .sender("org.freedesktop.DBus")?
                .interface("org.freedesktop.DBus")?
                .member("NameOwnerChanged")?
                .arg(0, BUS_NAME)?
                .build();
            let owners = MessageIterator::for_match_rule(owners, conn, Some(16))?;
            // the extension sends its signals to us alone; the rule also
            // takes broadcast ones (checked against the owner below)
            let signals = zbus::MatchRule::builder()
                .msg_type(MsgType::Signal)
                .path(PATH)?
                .interface(IFACE)?
                .build();
            let signals = MessageIterator::for_match_rule(signals, conn, Some(256))?;
            let tx2 = tx.clone();
            std::thread::Builder::new()
                .name("winsync-owner".into())
                .spawn(move || {
                    for msg in owners {
                        let Ok(msg) = msg else { continue };
                        let Ok((name, _old, new)) =
                            msg.body().deserialize::<(String, String, String)>()
                        else {
                            continue;
                        };
                        let new = (!new.is_empty()).then_some(new);
                        if name == BUS_NAME && tx2.send(Cmd::Owner(new)).is_err() {
                            return;
                        }
                    }
                })
                .map_err(|e| zbus::Error::Failure(e.to_string()))?;
            let (shared, display) = (self.shared.clone(), self.display);
            std::thread::Builder::new()
                .name("winsync-signals".into())
                .spawn(move || {
                    for msg in signals {
                        let Ok(msg) = msg else { continue };
                        if let Some(e) = signal_event(&shared, display, &msg) {
                            shared.emit(e);
                        }
                    }
                    let _ = tx.send(Cmd::BusLost);
                })
                .map_err(|e| zbus::Error::Failure(e.to_string()))?;
            Ok(())
        }

        /// The extension's name has a new owner (or none): negotiate.
        fn owner_changed(&mut self, owner: Option<String>) {
            if self.shared.available.swap(false, Ordering::Relaxed) {
                self.shared.emit(Event::Unavailable);
            }
            *self.shared.owner.lock().unwrap() = None;
            self.proxy = None;
            let (Some(conn), Some(owner)) = (self.conn.as_ref(), owner) else {
                self.unavailable(
                    "the GNOME Shell extension xwlbridge-windows@xwlbridge is not running",
                );
                return;
            };
            // the name is free while the screen is locked (the extension is
            // disabled there), so any process may take it: only gnome-shell
            // itself is the extension
            match owner_is_the_shell(conn, &owner) {
                Ok(()) => {}
                Err(why) => return self.unavailable(&why),
            }
            let proxy = match zbus::blocking::proxy::Builder::<Proxy>::new(conn)
                .destination(owner.clone())
                .and_then(|b| b.path(PATH))
                .and_then(|b| b.interface(IFACE))
                .map(|b| b.cache_properties(CacheProperties::No))
                .and_then(|b| b.build())
            {
                Ok(p) => p,
                Err(e) => return self.unavailable(&format!("can't reach the extension: {e}")),
            };
            // (Version and Features do not make us a recipient of its
            // signals: the GetMonitors and GetState after Available do)
            let version = match proxy.call::<_, _, u32>("Version", &()) {
                Ok(v) => v,
                Err(e) => return self.unavailable(&format!("can't read its Version: {e}")),
            };
            if version < MIN_VERSION {
                return self.unavailable(&format!(
                    "the extension is version {version}, this bridge needs {MIN_VERSION} or later"
                ));
            }
            let features = match proxy.call::<_, _, Vec<String>>("Features", &()) {
                Ok(f) => f,
                Err(e) => return self.unavailable(&format!("can't read its Features: {e}")),
            };
            if !features.iter().any(|f| f == REQUIRED_FEATURE) {
                return self.unavailable(&format!(
                    "the extension can't move windows here: its features are {}, mutter has no window tags?",
                    if features.is_empty() {
                        "none".to_string()
                    } else {
                        features.join(",")
                    }
                ));
            }
            let msg = format!(
                "-showwindows: window sync with the desktop: extension version {version}, features {}",
                features.join(",")
            );
            if std::mem::replace(&mut self.announced, true) {
                crate::vlog!("{msg}");
            } else {
                crate::log!("{msg}");
            }
            self.proxy = Some(proxy);
            self.shared.available.store(true, Ordering::Relaxed);
            // Available goes out before its signals are let through, so none
            // of them precedes it; what changes in between is in the
            // GetState the caller asks for on Available (this thread
            // answers it after this returns)
            self.shared.emit(Event::Available { version, features });
            *self.shared.owner.lock().unwrap() = Some(owner);
        }

        /// Not available (each reason logged once).
        fn unavailable(&mut self, why: &str) {
            if self.shared.available.swap(false, Ordering::Relaxed) {
                self.shared.emit(Event::Unavailable);
            }
            self.proxy = None;
            *self.shared.owner.lock().unwrap() = None;
            if !self.logged.iter().any(|l| l == why) {
                crate::log!(
                    "-showwindows: no window sync with the desktop ({why}): windows keep the 0.1.2 behaviour"
                );
                self.logged.push(why.to_string());
            } else {
                crate::vlog!("-showwindows: window sync still unavailable: {why}");
            }
        }

        fn request(&mut self, r: Request, show: Show) {
            let method = r.method();
            let Some(proxy) = self.proxy.as_ref() else {
                if let Request::MoveResize { xid, .. } | Request::SetMaximized { xid, .. } = r {
                    self.shared.emit(Event::Failed {
                        xid,
                        show,
                        method,
                        error: "the extension is not available".into(),
                        answered: true,
                    });
                }
                return;
            };
            let d = self.display;
            let t = |xid: Xid| tag(d, xid, show);
            let none = |_: ()| None;
            let result: zbus::Result<Option<Event>> = match r {
                Request::MoveResize {
                    xid,
                    rect: req,
                    flags,
                } => proxy
                    .call_method(method, &(t(xid), req.x, req.y, req.w, req.h, flags))
                    .and_then(|m| {
                        let q: Quad = m.body().deserialize()?;
                        Ok(Some(Event::Applied {
                            xid,
                            show,
                            requested: req,
                            applied: rect(q),
                            wire: wire(&m),
                        }))
                    }),
                Request::SetInitialPosition { xid, x, y }
                | Request::SetInitialPositionUnconstrained { xid, x, y } => {
                    proxy.call(method, &(t(xid), x, y)).map(none)
                }
                Request::SetInitialState {
                    xid,
                    above,
                    attention,
                    type_,
                    skip_taskbar,
                    user_time,
                    no_input,
                    restore_rect,
                    minimized,
                    workspace,
                    maximize_axes,
                } => {
                    let mut state = HashMap::new();
                    state.insert("above", zbus::zvariant::Value::from(above));
                    state.insert("attention", zbus::zvariant::Value::from(attention));
                    // absent from an old extension's side (unknown keys are
                    // ignored) and not sent when there is nothing to say
                    if type_ != 0 {
                        state.insert("type", zbus::zvariant::Value::from(type_));
                    }
                    if let Some(on) = skip_taskbar {
                        state.insert("skip_taskbar", zbus::zvariant::Value::from(on));
                    }
                    if let Some(time) = user_time {
                        state.insert("user_time", zbus::zvariant::Value::from(time));
                    }
                    if let Some(no_input) = no_input {
                        state.insert("no_input", zbus::zvariant::Value::from(no_input));
                    }
                    if let Some(rect) = restore_rect {
                        state.insert(
                            "restore_rect",
                            zbus::zvariant::Value::from((rect.x, rect.y, rect.w, rect.h)),
                        );
                    }
                    if let Some(minimized) = minimized {
                        state.insert("minimized", zbus::zvariant::Value::from(minimized));
                    }
                    if let Some(workspace) = workspace {
                        state.insert("workspace", zbus::zvariant::Value::from(workspace));
                    }
                    if let Some(axes) = maximize_axes {
                        state.insert("maximize_axes", zbus::zvariant::Value::from(axes));
                    }
                    proxy.call(method, &(t(xid), state)).map(none)
                }
                Request::Activate { xid, timestamp } | Request::Focus { xid, timestamp } => {
                    proxy.call(method, &(t(xid), timestamp)).map(none)
                }
                Request::SetOpacity { xid, opacity } => {
                    proxy.call(method, &(t(xid), opacity)).map(none)
                }
                Request::SetNoFocus { xid, on } => proxy.call(method, &(t(xid), on)).map(none),
                Request::SetShortcutsInhibitGrant { xid, granted } => proxy
                    .call(method, &(t(xid), granted))
                    .map(|_: ()| Some(Event::ShortcutsGrant { xid, show, granted })),
                Request::SetShowDesktopHides { xid, hides } => {
                    proxy.call(method, &(t(xid), hides)).map(none)
                }
                Request::Raise { xid } | Request::Lower { xid } => {
                    proxy.call(method, &(t(xid),)).map(none)
                }
                Request::RaiseIf { xid, timestamp } => {
                    proxy.call(method, &(t(xid), timestamp)).map(none)
                }
                Request::SetAbove { xid, on }
                | Request::SetBelow { xid, on }
                | Request::SetSkipTaskbar { xid, on }
                | Request::SetDemandsAttention { xid, on }
                | Request::Stick { xid, on }
                | Request::Minimize { xid, on } => proxy.call(method, &(t(xid), on)).map(none),
                Request::SetAlive { xid, alive } => proxy.call(method, &(t(xid), alive)).map(none),
                Request::SetMaximized { xid, axes, on } => proxy
                    .call(method, &(t(xid), axes, on))
                    .map(|()| Some(Event::Maximized { xid, show })),
                Request::SetWorkspace { xid, index } => {
                    proxy.call(method, &(t(xid), index)).map(none)
                }
                Request::ActivateWorkspace { index, timestamp } => {
                    proxy.call(method, &(index, timestamp)).map(none)
                }
                Request::SetNumWorkspaces { count } => proxy.call(method, &(count)).map(none),
                Request::SetWorkspaceNames { ref names } => proxy.call(method, &(names)).map(none),
                Request::ShowDesktop { on } => proxy.call(method, &(on, 0u32)).map(none),
                Request::GetState => proxy.call_method(method, &()).and_then(|m| {
                    let b: StateBody = m.body().deserialize()?;
                    Ok(Some(state_event(d, b, wire(&m))))
                }),
                Request::GetMonitors => proxy
                    .call::<_, _, Vec<MonitorBody>>(method, &())
                    .map(|b| Some(monitors_event(b))),
                Request::GetWorkArea => proxy
                    .call::<_, _, (i32, i32, i32, i32)>(method, &())
                    .map(|r| Some(Event::WorkArea(rect(r)))),
                Request::GetWorkspaces => proxy.call_method(method, &()).and_then(|m| {
                    let body = m.body();
                    let b = match body.deserialize::<WorkspacesBody>() {
                        Ok((active, list, showing)) => (active, list, Some(showing)),
                        Err(_) => {
                            let (active, list): WorkspacesBodyE7 = body.deserialize()?;
                            (active, list, None)
                        }
                    };
                    Ok(Some(workspaces_event(b)))
                }),
            };
            match result {
                Ok(Some(e)) => self.shared.emit(e),
                Ok(None) => {}
                Err(e) => {
                    crate::vlog!("-showwindows: window sync: {method} failed: {e}");
                    if method == "GetMonitors" {
                        self.shared.emit(Event::MonitorsFailed);
                    }
                    if let Some(xid) = r.xid() {
                        self.shared.emit(Event::Failed {
                            xid,
                            show,
                            method,
                            error: e.to_string(),
                            answered: matches!(
                                e,
                                zbus::Error::MethodError(..) | zbus::Error::FDO(_)
                            ),
                        });
                    }
                }
            }
        }
    }

    fn connect(address: Option<&str>) -> zbus::Result<Connection> {
        let b = match address {
            Some(a) => zbus::blocking::connection::Builder::address(a)?,
            None => zbus::blocking::connection::Builder::session()?,
        };
        b.method_timeout(CALL_TIMEOUT).build()
    }

    fn name_owner(conn: &Connection) -> Option<String> {
        owner_of(conn, BUS_NAME)
    }

    fn owner_of(conn: &Connection, name: &str) -> Option<String> {
        let dbus = zbus::blocking::fdo::DBusProxy::new(conn).ok()?;
        let name = zbus::names::BusName::try_from(name).ok()?;
        dbus.get_name_owner(name).ok().map(|n| n.to_string())
    }

    /// The name gnome-shell owns on the session bus.
    pub const SHELL_NAME: &str = "org.gnome.Shell";

    /// Whether `owner` (the unique name owning `BUS_NAME`) is gnome-shell's
    /// connection: the extension runs inside gnome-shell, and serves the
    /// name on gnome-shell's own connection. Otherwise the reason, naming
    /// the process that holds the name.
    fn owner_is_the_shell(conn: &Connection, owner: &str) -> Result<(), String> {
        let shell = owner_of(conn, SHELL_NAME);
        if shell.as_deref() == Some(owner) {
            return Ok(());
        }
        let pid = zbus::blocking::fdo::DBusProxy::new(conn)
            .ok()
            .and_then(|d| {
                let n = zbus::names::BusName::try_from(owner.to_string()).ok()?;
                d.get_connection_unix_process_id(n).ok()
            })
            .map_or_else(|| "unknown".to_string(), |p| p.to_string());
        Err(match shell {
            Some(_) => format!(
                "{BUS_NAME} is held by {owner} (pid {pid}), which is not gnome-shell: refusing it"
            ),
            None => format!(
                "{BUS_NAME} is held by {owner} (pid {pid}) and gnome-shell is not on this bus: refusing it"
            ),
        })
    }

    /// A signal of the extension as an event: only from the current owner,
    /// and only about our display's windows.
    fn signal_event(shared: &Shared, display: u32, msg: &zbus::Message) -> Option<Event> {
        let hdr = msg.header();
        let sender = hdr.sender()?.as_str();
        if shared.owner.lock().unwrap().as_deref() != Some(sender) {
            return None;
        }
        let body = msg.body();
        let stamp = wire(msg);
        match hdr.member()?.as_str() {
            "Changed" => changed_event(display, body.deserialize::<ChangedBody>().ok()?, stamp),
            "Restacked" => Some(restacked_event(
                display,
                body.deserialize::<Vec<String>>().ok()?,
                stamp,
            )),
            "Stacking" => Some(Event::Stacking(
                body.deserialize::<Vec<String>>()
                    .ok()?
                    .iter()
                    .filter_map(|t| tag_window(t, display))
                    .collect(),
                stamp,
            )),
            "MonitorsChanged" => Some(Event::MonitorsChanged(stamp)),
            "WorkspaceSwitched" => Some(Event::WorkspaceSwitched),
            "WorkspacesChanged" => Some(Event::WorkspacesChanged(stamp)),
            "AppsChanged" => Some(Event::AppsChanged(stamp)),
            "WindowGone" => {
                let (xid, show) = tag_window(&body.deserialize::<String>().ok()?, display)?;
                Some(Event::WindowGone(xid, show))
            }
            "CloseDialogResponse" => {
                close_dialog_event(display, body.deserialize::<(String, u32)>().ok()?)
            }
            _ => None,
        }
    }

    #[cfg(test)]
    mod signal_tests {
        use super::*;

        fn shared(owner: &str) -> Shared {
            let (events, _) = channel();
            Shared {
                events,
                wake: Wake::new().unwrap(),
                available: AtomicBool::new(true),
                owner: Mutex::new(Some(owner.to_owned())),
            }
        }

        fn response(sender: &str, display: u32) -> zbus::Message {
            zbus::Message::signal(PATH, IFACE, "CloseDialogResponse")
                .unwrap()
                .sender(sender)
                .unwrap()
                .build(&(tag(display, 0x40_0001, 5), 1u32))
                .unwrap()
        }

        /// Signal `member` with body `body` from `sender`.
        macro_rules! signal {
            ($sender:expr, $member:expr, $body:expr) => {
                zbus::Message::signal(PATH, IFACE, $member)
                    .unwrap()
                    .sender($sender)
                    .unwrap()
                    .build($body)
                    .unwrap()
            };
        }

        #[test]
        fn reports_carry_the_show_their_tag_names() {
            // v_tagreuse U3: every report about a window names the show of
            // the tag it came with (not 0, not the window's newest), so the
            // reverse thread can drop one about an earlier show of the XID
            let s = shared(":1.7");
            let (d, x) = (20, 0x40_0001);
            let t = |n| tag(d, x, n);
            let unstamped = |e: Option<Event>| match e {
                Some(Event::Changed { xid, show, .. }) => Some((xid, vec![show])),
                Some(Event::Restacked(l, _) | Event::Stacking(l, _)) => Some((
                    l.first().map_or(0, |p| p.0),
                    l.iter().map(|p| p.1).collect(),
                )),
                Some(Event::WindowGone(xid, show))
                | Some(Event::CloseDialogResponse { xid, show, .. }) => Some((xid, vec![show])),
                other => panic!("{other:?}"),
            };
            let changed = (t(6), (1, 2, 3, 4), 0, 0, 0u32, 9u32);
            assert_eq!(
                unstamped(signal_event(&s, d, &signal!(":1.7", "Changed", &changed))),
                Some((x, vec![6]))
            );
            let list = (vec![t(6), tag(d, x + 1, 9), t(7)],);
            for member in ["Restacked", "Stacking"] {
                assert_eq!(
                    unstamped(signal_event(&s, d, &signal!(":1.7", member, &list))),
                    Some((x, vec![6, 9, 7])),
                    "{member}"
                );
            }
            assert_eq!(
                unstamped(signal_event(
                    &s,
                    d,
                    &signal!(":1.7", "WindowGone", &(t(41),))
                )),
                Some((x, vec![41]))
            );
            assert_eq!(
                unstamped(signal_event(
                    &s,
                    d,
                    &signal!(":1.7", "CloseDialogResponse", &(t(u32::MAX), 1u32))
                )),
                Some((x, vec![u32::MAX]))
            );
            // GetState's reply
            let rect = |q: Quad| OwnedValue::try_from(zbus::zvariant::Value::from(q)).unwrap();
            let entry = |tg: String| {
                (
                    tg,
                    HashMap::from([("rect".to_string(), rect((1, 2, 3, 4)))]),
                )
            };
            let Event::State(list, 3) =
                state_event(d, vec![entry(t(12)), entry(tag(d, x + 1, 2))], 3)
            else {
                panic!()
            };
            assert_eq!(
                list.iter().map(|w| (w.xid, w.show)).collect::<Vec<_>>(),
                [(x, 12), (x + 1, 2)]
            );
        }

        #[test]
        fn a_close_dialog_response_is_taken_only_from_the_extensions_owner() {
            // P2: anyone may emit on the bridge's path; a FORCE_CLOSE from
            // anyone but the shell's extension must never reach the kill
            let s = shared(":1.7");
            assert_eq!(
                signal_event(&s, 20, &response(":1.7", 20)),
                Some(Event::CloseDialogResponse {
                    xid: 0x40_0001,
                    show: 5,
                    response: 1
                })
            );
            assert_eq!(
                signal_event(&s, 20, &response(":1.8", 20)),
                None,
                "another sender's response is dropped"
            );
            assert_eq!(
                signal_event(&s, 20, &response(":1.7", 21)),
                None,
                "a response about another display's window is not ours"
            );
        }
    }
}

#[cfg(test)]
impl Geometry {
    /// The reply to the request in flight, with no order stamp.
    fn reply(&mut self, xid: Xid, applied: Rect) -> Option<Rect> {
        let requested = self.wins.get(&xid)?.in_flight?;
        self.applied(xid, requested, applied, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R0: Rect = Rect::new(100, 100, 400, 300);
    const XID: Xid = 0x1a0_0003;

    fn t0() -> Instant {
        Instant::now()
    }

    fn ms(t: Instant, n: u64) -> Instant {
        t + Duration::from_millis(n)
    }

    /// A tracked window whose desktop rectangle is known (`resync`).
    fn synced(rect: Rect) -> Geometry {
        let mut g = Geometry::new();
        g.track(XID, rect);
        assert_eq!(g.resync(XID, rect, 0, 10), None);
        g
    }

    fn r(x: i32, y: i32) -> Rect {
        Rect::new(x, y, R0.w, R0.h)
    }

    // ---- tags ----

    #[test]
    fn a_tag_names_the_display_the_window_and_the_show() {
        // v_tagreuse U1: the show is the tag's third field, so two shows of
        // one XID never share a tag (the closing window of show 6 is not
        // found by a request for show 7)
        assert_eq!(tag(2, 0x1a00003, 7), "xwlbridge:2:0x1a00003:7");
        assert_eq!(tag(0, 0xffff_ffff, 1), "xwlbridge:0:0xffffffff:1");
        assert_ne!(tag(2, 0x1a00003, 6), tag(2, 0x1a00003, 7));
        assert_eq!(
            parse_tag("xwlbridge:2:0x1a00003:7"),
            Some((2, 0x1a00003, 7))
        );
        for (d, x, n) in [
            (0, 1, 0),
            (0, 1, 1),
            (2, 0x200001, 7),
            (99, 0xdeadbeef, 4096),
            (2, 0x1a00003, u32::MAX),
            (u32::MAX, u32::MAX, u32::MAX),
        ] {
            assert_eq!(parse_tag(&tag(d, x, n)), Some((d, x, n)), "round trip");
        }
        // the two-field form (0.4.0-dev bridges) is not a tag of ours
        assert_eq!(parse_tag("xwlbridge:2:0x1a00003"), None);
        // the show: decimal, canonical, at most u32::MAX, nothing after it
        for bad in [
            "xwlbridge:2:0x1a00003:07",
            "xwlbridge:2:0x1a00003:00",
            "xwlbridge:2:0x1a00003:",
            "xwlbridge:2:0x1a00003:4294967296",
            "xwlbridge:2:0x1a00003:7:extra",
            "xwlbridge:2:0x1a00003:7 ",
            "xwlbridge:2:0x1a00003: 7",
            "xwlbridge:2:0x1a00003:+7",
            "xwlbridge:2:0x1a00003:-7",
            "xwlbridge:2:0x1a00003:0x7",
            "xwlbridge:2:0x1a00003:7a",
        ] {
            assert_eq!(parse_tag(bad), None, "{bad:?}");
        }
        assert_eq!(
            tag_window("xwlbridge:2:0x1a00003:7", 2),
            Some((0x1a00003, 7))
        );
        assert_eq!(tag_window("xwlbridge:2:0x1a00003", 2), None);
    }

    #[test]
    fn a_tag_fits_the_extension_and_the_request() {
        // v_tagreuse U2: the longest tag (42 bytes) is within the
        // extension's MAX_TAG_LENGTH (256, extension.js) and the request's
        // own limit, so no show is ever untaggable
        let longest = tag(u32::MAX, u32::MAX, u32::MAX);
        assert_eq!(longest, "xwlbridge:4294967295:0xffffffff:4294967295");
        assert_eq!(longest.len(), 42);
        assert!(longest.len() <= 256);
        assert!(longest.len() <= crate::util::wire::SET_TOPLEVEL_TAG);
    }

    #[test]
    fn only_canonical_tags_parse() {
        for bad in [
            "",
            "xwlbridge:",
            "xwlbridge:2",
            "xwlbridge:2:",
            "xwlbridge:2::1",
            "xwlbridge::0x1:1",
            "xwlbridge:2:1a00003:1",     // no 0x
            "xwlbridge:2:0X1A00003:1",   // upper case
            "xwlbridge:2:0x1A00003:1",   // upper case digits
            "xwlbridge:2:0x01a00003:1",  // leading zero
            "xwlbridge:02:0x1a00003:1",  // leading zero in the display
            "xwlbridge:2:0x0:1",         // no window
            "xwlbridge:2:0x:1",          // empty
            "xwlbridge:2:0x100000000:1", // more than 32 bits
            "xwlbridge:-2:0x1:1",
            "xwlbridge:+2:0x1:1",
            "xwlbridge:2:0x1:1:extra",
            "xwlbridge:2:0x1:1 ",
            "xwlbridge:2:0x1 :1",
            "xwlbridge:4294967296:0x1:1", // display out of range
            "Xwlbridge:2:0x1:1",
            "other:2:0x1:1",
            "x11:0x1a00003", // GNOME's own Xwayland windows
        ] {
            assert_eq!(parse_tag(bad), None, "{bad:?}");
        }
        assert_eq!(parse_tag("xwlbridge:0:0x1:0"), Some((0, 1, 0)));
    }

    #[test]
    fn tags_of_other_displays_are_not_ours() {
        assert_eq!(
            tag_window("xwlbridge:2:0x1a00003:5", 2),
            Some((0x1a00003, 5))
        );
        assert_eq!(tag_window("xwlbridge:3:0x1a00003:5", 2), None);
        assert_eq!(tag_window("garbage", 2), None);
    }

    #[test]
    fn serials_wrap() {
        assert!(serial_newer(2, 1));
        assert!(!serial_newer(1, 2));
        assert!(!serial_newer(5, 5));
        assert!(serial_newer(0, u32::MAX), "0 follows u32::MAX");
        assert!(serial_newer(3, u32::MAX - 3));
        assert!(!serial_newer(u32::MAX, 0));
    }

    // ---- X -> desktop: coalescing ----

    #[test]
    fn x_moves_coalesce_latest_wins_one_in_flight() {
        let mut g = synced(R0);
        let t = t0();
        for (i, x) in [110, 120, 130].into_iter().enumerate() {
            assert_eq!(g.x_configured(XID, r(x, 100), i as u64 + 1, t), None);
        }
        // one request per frame, with the latest rectangle
        let m = g.frame(XID).expect("a move to send");
        assert_eq!(m.rect, r(130, 100));
        assert_eq!(m.flags, mr::CLAMP);
        assert!(g.in_flight(XID));
        // more X moves while it is in flight: nothing more goes out
        g.x_configured(XID, r(140, 100), 4, t);
        g.x_configured(XID, r(150, 100), 5, t);
        assert_eq!(g.frame(XID), None, "at most one in flight per window");
        assert_eq!(g.frame(XID), None);
        // the reply: applied as asked; the next frame sends the latest
        assert_eq!(g.reply(XID, r(130, 100)), None);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(150, 100)));
        assert_eq!(g.reply(XID, r(150, 100)), None);
        assert_eq!(g.frame(XID), None, "nothing left");
    }

    #[test]
    fn frames_without_moves_send_nothing() {
        let mut g = synced(R0);
        assert_eq!(g.frame(XID), None);
        assert_eq!(g.frame(0xdead), None, "untracked");
        // X moves and comes back before the frame: the desktop is there
        let t = t0();
        g.x_configured(XID, r(200, 100), 1, t);
        g.x_configured(XID, R0, 2, t);
        assert_eq!(g.frame(XID), None);
    }

    #[test]
    fn windows_coalesce_independently() {
        let mut g = synced(R0);
        g.track(7, R0);
        g.resync(7, R0, 0, 10);
        let t = t0();
        g.x_configured(XID, r(1, 1), 1, t);
        g.x_configured(7, r(2, 2), 2, t);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(1, 1)));
        assert_eq!(g.frame(7).map(|m| m.rect), Some(r(2, 2)), "one each");
    }

    #[test]
    fn a_held_button_makes_the_move_a_user_op() {
        let mut g = synced(R0);
        g.button(XID, true);
        g.x_configured(XID, r(300, 100), 1, t0());
        // mutter's user-move constraints, not the work-area clamp (which
        // would keep a self-drag from crossing to another monitor)
        assert_eq!(g.frame(XID).map(|m| m.flags), Some(mr::USER));
        g.button(XID, false);
        g.reply(XID, r(300, 100));
        g.x_configured(XID, r(310, 100), 2, t0());
        assert_eq!(g.frame(XID).map(|m| m.flags), Some(mr::CLAMP));
    }

    #[test]
    fn a_free_window_moves_without_a_work_area_clamp() {
        let mut g = synced(R0);
        g.track(7, R0);
        g.resync(7, R0, 0, 10);
        g.set_free(7, true);
        let t = t0();
        g.x_configured(XID, r(300, 20), 1, t);
        // (the free windows are independent: this also shows the ordinary
        // one keeps its clamp in the same frame)
        g.x_configured(7, r(310, 20), 2, t);
        assert_eq!(g.frame(7).map(|m| m.flags), Some(mr::USER));
        assert_eq!(g.frame(XID).map(|m| m.flags), Some(mr::CLAMP));
    }

    #[test]
    fn a_free_window_never_follows_the_desktop() {
        let mut g = synced(R0);
        g.set_free(XID, true);
        let t = t0();
        // the client moves it: X -> desktop
        g.x_configured(XID, r(0, 32), 1, t);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(0, 32)));
        assert_eq!(g.reply(XID, r(0, 32)), None);
        // the desktop reports a different position (its own constraint): the
        // X window stays where the client put it, and the desktop's rectangle
        // is recorded for echo suppression
        assert_eq!(g.changed(XID, r(0, 0), 0, 11, t), None);
        assert_eq!(g.desk(XID), Some(r(0, 0)));
        assert_eq!(g.frame(XID), None, "no X configure, no reply to send");
        // the same report again sends nothing either
        assert_eq!(g.changed(XID, r(0, 0), 0, 12, t), None);
        assert_eq!(g.frame(XID), None);
        // a resync (the extension came back) records the desktop's rectangle
        // too, and still does not move X
        assert_eq!(g.resync(XID, r(0, 50), 0, 13), None);
        assert_eq!(g.desk(XID), Some(r(0, 50)));
        assert_eq!(g.frame(XID), None);
        // the flag survives the extension going away and coming back
        g.reset();
        assert_eq!(g.resync(XID, r(0, 60), 0, 14), None);
        assert_eq!(g.desk(XID), Some(r(0, 60)));
        assert_eq!(g.frame(XID), None);
        // the client moves it again: exactly one MoveResize
        g.x_configured(XID, r(10, 20), 2, t);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(10, 20)));
        assert_eq!(g.frame(XID), None);
    }

    #[test]
    fn a_failed_move_frees_the_window() {
        let mut g = synced(R0);
        let t = t0();
        g.x_configured(XID, r(1, 1), 1, t);
        assert!(g.frame(XID).is_some());
        g.failed(XID, true);
        assert!(!g.in_flight(XID));
        assert_eq!(g.frame(XID), None, "dropped, not retried every frame");
        g.x_configured(XID, r(2, 2), 2, t);
        assert_eq!(
            g.frame(XID).map(|m| m.rect),
            Some(r(2, 2)),
            "the next move goes"
        );
        // a reply nobody waits for is ignored
        g.failed(XID, true);
        assert_eq!(g.reply(XID, r(2, 2)), None);
    }

    #[test]
    fn untracked_windows_are_ignored() {
        let mut g = Geometry::new();
        let t = t0();
        assert_eq!(g.x_configured(1, R0, 1, t), None);
        assert_eq!(g.changed(1, R0, st::USER, 1, t), None);
        assert_eq!(g.reply(1, R0), None);
        assert_eq!(g.button(1, true), None);
        assert_eq!(g.resync(1, R0, 0, 1), None);
        g.x_sent(1, R0, 1);
        g.failed(1, true);
        assert!(!g.is_tracked(1));
        g.track(1, R0);
        assert!(g.is_tracked(1));
        g.forget(1);
        assert!(!g.is_tracked(1));
    }

    // ---- echo suppression ----

    #[test]
    fn the_desktops_echo_of_our_move_is_dropped() {
        let mut g = synced(R0);
        let t = t0();
        g.x_configured(XID, r(200, 100), 1, t);
        g.frame(XID).unwrap();
        // mutter reports the move before the reply: ours, in flight
        assert_eq!(g.changed(XID, r(200, 100), 0, 11, t), None);
        assert_eq!(g.reply(XID, r(200, 100)), None);
        // and again after it (a later size-changed, same rectangle)
        assert_eq!(g.changed(XID, r(200, 100), 0, 12, t), None);
        assert_eq!(g.frame(XID), None, "converged after one round trip");
    }

    #[test]
    fn an_unflagged_echo_is_dropped_by_its_rectangle() {
        let mut g = synced(R0);
        let t = t0();
        g.x_configured(XID, r(200, 100), 1, t);
        g.frame(XID).unwrap();
        g.reply(XID, r(200, 100));
        // X moved on, then the late echo of the applied rectangle comes
        g.x_configured(XID, r(250, 100), 2, t);
        assert_eq!(
            g.changed(XID, r(200, 100), 0, 12, t),
            None,
            "not a desktop move"
        );
        assert_eq!(
            g.frame(XID).map(|m| m.rect),
            Some(r(250, 100)),
            "X's move still goes"
        );
    }

    #[test]
    fn stale_and_duplicate_desktop_reports_are_dropped() {
        let mut g = synced(R0);
        let t = t0();
        assert_eq!(g.changed(XID, r(5, 5), 0, 20, t), Some(r(5, 5)));
        g.x_sent(XID, r(5, 5), 1);
        assert_eq!(g.changed(XID, r(9, 9), 0, 20, t), None, "duplicate serial");
        assert_eq!(g.changed(XID, r(9, 9), st::USER, 19, t), None, "older");
        assert_eq!(g.changed(XID, r(9, 9), 0, 21, t), Some(r(9, 9)), "newer");
    }

    #[test]
    fn our_configure_notify_is_dropped() {
        let mut g = synced(R0);
        let t = t0();
        // the user moved it on the desktop; we configure X (request 50)
        assert_eq!(
            g.changed(XID, r(300, 300), st::USER, 11, t),
            Some(r(300, 300))
        );
        g.x_sent(XID, r(300, 300), 50);
        // the ConfigureNotify our request generates
        assert_eq!(g.x_configured(XID, r(300, 300), 50, ms(t, 500)), None);
        assert_eq!(g.frame(XID), None, "no echo back to the desktop");
    }

    #[test]
    fn x_events_from_before_our_configure_are_stale() {
        let mut g = synced(R0);
        let t = t0();
        // the client moved itself (request A, not yet seen by us) while we
        // configured it from the desktop (request 50): A's event is older
        g.changed(XID, r(300, 300), 0, 11, t);
        g.x_sent(XID, r(300, 300), 50);
        assert_eq!(g.x_configured(XID, r(120, 100), 49, t), None);
        assert_eq!(g.frame(XID), None, "a frame between them sends nothing");
        assert_eq!(g.x_configured(XID, r(300, 300), 50, t), None);
        assert_eq!(g.frame(XID), None, "X's state is ours: nothing to send");
    }

    #[test]
    fn a_client_move_after_our_configure_goes_to_the_desktop() {
        let mut g = synced(R0);
        let t = t0();
        g.changed(XID, r(300, 300), 0, 11, t);
        g.x_sent(XID, r(300, 300), 50);
        g.x_configured(XID, r(300, 300), 50, t);
        assert_eq!(g.x_configured(XID, r(310, 300), 51, t), None);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(310, 300)));
    }

    #[test]
    fn a_configure_from_the_desktop_supersedes_a_pending_x_move() {
        // the toplevel's configure resizes the X window (the bridge's own
        // ConfigureWindow) before the frame: X is where the desktop wants it
        let mut g = synced(R0);
        g.x_configured(XID, r(150, 100), 1, t0());
        let big = Rect::new(100, 100, 800, 600);
        g.x_sent(XID, big, 2);
        assert_eq!(g.frame(XID), None);
        assert_eq!(g.x_configured(XID, big, 2, t0()), None, "its echo");
    }

    #[test]
    fn a_missing_echo_does_not_swallow_the_next_move() {
        // the X server generates nothing for a no-op ConfigureWindow: the
        // first event after it is the client's
        let mut g = synced(R0);
        let t = t0();
        g.x_sent(XID, R0, 50);
        assert_eq!(g.x_configured(XID, r(1, 2), 52, t), None);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(1, 2)));
    }

    #[test]
    fn restacks_and_border_changes_are_no_moves() {
        let mut g = synced(R0);
        assert_eq!(g.x_configured(XID, R0, 1, t0()), None);
        assert_eq!(g.frame(XID), None);
    }

    // ---- authority ----

    #[test]
    fn x_is_authoritative_while_a_button_is_held() {
        let mut g = synced(R0);
        let t = t0();
        g.button(XID, true);
        g.x_configured(XID, r(150, 100), 1, t);
        let m = g.frame(XID).unwrap();
        assert_eq!(m.rect, r(150, 100));
        // a desktop change while held (even a user one) does not move X
        assert_eq!(g.changed(XID, r(0, 0), 0, 11, t), None);
        assert_eq!(g.changed(XID, r(0, 0), st::USER, 12, t), None);
        assert_eq!(g.reply(XID, r(150, 100)), None);
        g.x_configured(XID, r(160, 100), 2, t);
        assert_eq!(
            g.frame(XID).map(|m| m.rect),
            Some(r(160, 100)),
            "X keeps driving"
        );
    }

    #[test]
    fn on_release_the_desktop_rules_again() {
        let mut g = synced(R0);
        let t = t0();
        g.button(XID, true);
        g.x_configured(XID, r(150, 100), 1, t);
        g.frame(XID).unwrap();
        g.reply(XID, r(150, 100));
        // a desktop change while held is kept for the release
        assert_eq!(g.changed(XID, r(500, 500), 0, 12, t), None);
        assert_eq!(g.button(XID, false), Some(r(500, 500)));
        // a release with nothing pending and the desktop where X is: nothing
        let mut g = synced(R0);
        g.button(XID, true);
        assert_eq!(g.button(XID, false), None);
        assert_eq!(g.button(XID, false), None, "a second release is no release");
    }

    #[test]
    fn a_release_with_a_move_still_to_land_waits_for_it() {
        let mut g = synced(R0);
        let t = t0();
        g.button(XID, true);
        g.x_configured(XID, r(150, 100), 1, t);
        g.frame(XID).unwrap();
        assert_eq!(g.button(XID, false), None, "in flight");
        assert_eq!(g.reply(XID, r(150, 100)), None);
        g.button(XID, true);
        g.x_configured(XID, r(160, 100), 2, t);
        assert_eq!(g.button(XID, false), None, "pending");
        assert_eq!(
            g.frame(XID).map(|m| m.flags),
            Some(mr::CLAMP),
            "released: no user op"
        );
    }

    // ---- the desktop changes the window's state while a button is held ----

    /// Several turns of reverse.rs around one `Geometry`, for the orders of
    /// events the traces of a double click on GTK's own title bar have (GTK
    /// maximises and restores at the press).
    struct Turns {
        g: Geometry,
        seq: u64,
        serial: u32,
        t: Instant,
    }

    impl Turns {
        fn new(rect: Rect) -> Turns {
            Turns {
                g: synced(rect),
                seq: 0,
                serial: 10,
                t: t0(),
            }
        }

        fn x(&self) -> Rect {
            self.g.x_rect(XID).unwrap()
        }

        /// The bridge configures X (`apply_x`, `configure_size`, `csd_reframe`)
        /// and hears its own ConfigureNotify.
        fn sent(&mut self, r: Rect) {
            self.seq += 1;
            self.g.x_sent(XID, r, self.seq);
            assert_eq!(self.g.x_configured(XID, r, self.seq, self.t), None);
        }

        /// The compositor's configure of another state: a size, at X's place.
        /// (Only the work area's is a maximise here.)
        fn configure(&mut self, w: i32, h: i32) {
            let r = Rect { w, h, ..self.x() };
            self.sent(r);
            self.g.settle(XID, r, w < 1000, self.t);
        }

        /// The client's shadow changed: X and what the desktop has are
        /// `around` the same frame.
        fn shadow(&mut self, around: impl Fn(Rect) -> Rect) {
            let desk = around(self.g.desk(XID).unwrap());
            self.g.reframe_desk(XID, desk);
            let from = self.x();
            self.sent(around(from));
            self.g.shadow_moved(XID, (from.x, from.y), self.t);
        }

        /// The client configures its own window: whether X is put back.
        fn asks(&mut self, r: Rect) -> bool {
            self.seq += 1;
            let to = self.g.x_configured(XID, r, self.seq, self.t);
            to.into_iter().for_each(|r| self.sent(r));
            to.is_some()
        }

        fn client(&mut self, r: Rect) {
            assert!(!self.asks(r));
            assert_eq!(self.x(), r);
        }

        /// The place and size that go to the desktop now, if any.
        fn told(&mut self) -> Option<Rect> {
            let told = self.g.frame(XID).map(|m| m.rect)?;
            assert_eq!(self.g.reply(XID, told), None);
            Some(told)
        }

        /// The desktop's report, in content coordinates, with the size of the
        /// last frame the compositor saw; X follows. Whether it had to.
        fn report(&mut self, desk: Rect, flags: u32) -> bool {
            self.serial += 1;
            let rect = desktop_position(desk, self.x(), self.g.space());
            let to = self.g.changed(XID, rect, flags, self.serial, self.t);
            to.into_iter().for_each(|r| self.sent(r));
            to.is_some()
        }

        /// The button goes down (or up); X follows what comes of it. Whether
        /// it had to.
        fn held(&mut self, held: bool) -> bool {
            let to = self.g.button(XID, held);
            to.into_iter().for_each(|r| self.sent(r));
            to.is_some()
        }
    }

    /// gtk4-demo of 800x600 at 273,116, its shadow 14, 14, 12, 17 (l, r, t, b);
    /// the work area is 1213x768 at 67,32.
    const NORMAL: Rect = Rect::new(259, 104, 828, 629);
    const AREA: Rect = Rect::new(67, 32, 1213, 768);
    fn bare(r: Rect) -> Rect {
        Rect::new(r.x + 14, r.y + 12, r.w - 28, r.h - 29)
    }
    fn shadowed(r: Rect) -> Rect {
        Rect::new(r.x - 14, r.y - 12, r.w + 28, r.h + 29)
    }

    /// The trace of gtk4-demo at 12:22:52: the release comes after the
    /// configure and before the desktop has seen a frame of the new size.
    #[test]
    fn a_window_maximised_by_a_press_keeps_its_size_at_the_release() {
        let mut d = Turns::new(NORMAL);
        assert!(!d.held(true)); // .470
        assert!(!d.report(NORMAL, 0)); // .497, the frame of the press
        d.configure(1241, 797); // .497
        d.shadow(bare); // .511
        assert_eq!(d.x(), Rect::new(273, 116, 1213, 768));
        assert!(!d.held(false), "the desktop's last report is older"); // .529
        assert_eq!(d.x(), Rect::new(273, 116, 1213, 768));
        // .548: the new place, with the size of the frame it had seen: X
        // moves and keeps its size
        assert!(d.report(Rect::new(67, 32, 800, 600), st::MAXIMIZED));
        assert_eq!(d.x(), AREA);
        assert!(!d.report(AREA, st::MAXIMIZED), "and stays");
        assert_eq!(d.g.frame(XID), None, "nothing goes to the desktop");
    }

    /// The trace at 14:22:44, the same at a restore.
    #[test]
    fn a_window_restored_by_a_press_keeps_its_size_at_the_release() {
        let mut d = Turns::new(AREA);
        assert!(!d.held(true)); // .282
        assert!(!d.report(AREA, st::MAXIMIZED)); // .328
        d.configure(800, 600); // .328
        assert!(!d.held(false), "the desktop's last report is older"); // .352
        assert_eq!(d.x(), Rect::new(67, 32, 800, 600));
        assert!(d.report(Rect::new(273, 116, 800, 600), 0)); // .393
        d.shadow(shadowed); // .453
        assert_eq!(d.x(), NORMAL);
        assert_eq!(d.g.frame(XID), None, "nothing goes to the desktop");
    }

    /// The trace of gtk3-demo at 11:12:44: the reports come before the
    /// release. The place is the desktop's at once, not at the release.
    #[test]
    fn a_place_a_new_state_brings_is_taken_with_the_button_down() {
        let mut d = Turns::new(NORMAL);
        d.held(true);
        d.configure(1241, 797);
        d.t = ms(d.t, 2 * SETTLE.as_millis() as u64); // (however slow the app is)
        assert!(!d.report(NORMAL, st::MAXIMIZED), "the frame before");
        assert!(d.report(shadowed(AREA), st::MAXIMIZED));
        assert_eq!(d.x(), shadowed(AREA));
        d.shadow(bare);
        assert_eq!(d.x(), AREA);
        assert!(!d.held(false), "nothing is left for the release");
        // a client that gave itself another size before has moved nothing
        let mut d = Turns::new(NORMAL);
        d.held(true);
        d.client(Rect { w: 900, ..NORMAL });
        d.g.frame(XID);
        d.g.reply(XID, d.x());
        d.configure(1241, 797);
        assert!(d.report(shadowed(AREA), st::MAXIMIZED));
        assert_eq!(d.x(), shadowed(AREA));
    }

    /// A video player made fullscreen by a double click, in the bridge's own
    /// frame (a title bar of 37), which goes with it: the same content is at
    /// another place then, and its size stays the screen's.
    #[test]
    fn a_window_made_fullscreen_by_a_press_has_the_screens_size() {
        let mut d = Turns::new(Rect::new(100, 137, 400, 300));
        d.held(true);
        d.configure(1280, 720);
        d.g.reframe_desk(XID, Rect::new(100, 100, 400, 337));
        d.held(false);
        assert_eq!((d.x().w, d.x().h), (1280, 720));
        assert!(d.report(Rect::new(0, 0, 400, 337), st::FULLSCREEN));
        assert_eq!(d.x(), Rect::new(0, 0, 1280, 720));
    }

    /// GTK 4 asks for its size again when it is restored, with its shadow and
    /// at the place it had: left with the old place until the release, that
    /// went to the desktop as a move back to it (a window restored at 67,32,
    /// or at 81,44, its shadow further in).
    #[test]
    fn a_restored_client_that_asks_for_its_size_again_moves_nothing() {
        // the desktop's place comes before the client's request
        let mut d = Turns::new(AREA);
        d.held(true);
        d.configure(800, 600);
        assert!(d.report(Rect::new(273, 116, 800, 600), 0));
        d.shadow(shadowed);
        d.client(Rect { h: 640, ..NORMAL });
        let asked = d.g.frame(XID).map(|m| m.rect);
        assert_eq!(asked, Some(Rect { h: 640, ..NORMAL }), "in its new place");
        // the client's request comes first: at the place X had when the
        // state changed, though X is a shadow further out by now
        let mut d = Turns::new(AREA);
        d.held(true);
        d.configure(800, 600);
        d.shadow(shadowed);
        d.client(Rect::new(67, 32, 828, 640));
        assert_eq!(d.told(), None);
        assert!(d.report(Rect { h: 640, ..NORMAL }, 0));
        assert_eq!(d.x(), Rect { h: 640, ..NORMAL });
        assert_eq!(d.g.frame(XID), None, "the old place goes nowhere");
        assert!(!d.held(false));
    }

    /// A client gives its window a size after a restore and before the
    /// desktop has said where it restored it to: the size goes there with the
    /// client's next frame, X's old place does not.
    #[test]
    fn a_size_given_before_the_restored_place_is_known_takes_no_place_along() {
        for by_shadow in [false, true] {
            let mut d = Turns::new(AREA);
            d.configure(800, 600);
            let own = Rect::new(67, 32, 640, 480);
            d.client(own);
            if by_shadow {
                // (`csd_reframe` has moved X for the shadow it came with)
                d.g.resized_by_client(XID, d.t);
            }
            assert_eq!(d.told(), None);
            assert!(d.report(Rect::new(273, 116, 640, 480), 0));
            assert_eq!(d.x(), Rect::new(273, 116, 640, 480));
            // from then on it goes, in the right place
            d.client(Rect::new(273, 116, 700, 500));
            assert_eq!(d.told(), Some(Rect::new(273, 116, 700, 500)));
        }
        // one that moved its window too says where it is to be
        let mut d = Turns::new(AREA);
        d.configure(800, 600);
        d.client(Rect::new(300, 40, 640, 480));
        d.client(Rect::new(300, 40, 700, 500));
        assert_eq!(d.told(), Some(Rect::new(300, 40, 700, 500)));
        // also when it did so right before the configure, which the bridge
        // then leaves to the client's own move (`configure_size`)
        for sent in [false, true] {
            let mut d = Turns::new(AREA);
            d.client(Rect::new(300, 40, 1213, 768));
            if sent {
                assert!(d.g.frame(XID).is_some());
            }
            d.g.settle(XID, d.x(), true, d.t);
            d.client(Rect::new(300, 40, 800, 600));
            if sent {
                assert_eq!(d.g.reply(XID, Rect::new(300, 40, 1213, 768)), None);
            }
            assert_eq!(d.told(), Some(Rect::new(300, 40, 800, 600)));
        }
        // but not a size it gave its window before, in the old place
        let mut d = Turns::new(AREA);
        d.client(Rect::new(67, 32, 1000, 700));
        d.g.settle(XID, d.x(), true, d.t);
        d.client(Rect::new(67, 32, 800, 600));
        assert_eq!(d.told(), None);
        // a window that stays where it is has no report: only for a moment
        let mut d = Turns::new(AREA);
        d.configure(800, 600);
        d.t = ms(d.t, SETTLE.as_millis() as u64);
        d.client(Rect::new(67, 32, 640, 480));
        assert_eq!(d.told(), Some(Rect::new(67, 32, 640, 480)));
        // and the desktop answers a maximised one with the size it has there
        let mut d = Turns::new(NORMAL);
        d.configure(1241, 797);
        d.client(Rect { w: 900, ..NORMAL });
        assert_eq!(d.told(), Some(Rect { w: 900, ..NORMAL }));
    }

    /// GTK 4 asks for its size again when it is restored, in one flush with
    /// its shadow, at the place it knows. The bridge may have moved X around
    /// the frame for that shadow by then, and the desktop may have said where
    /// the window is: that request moved it back (to 81,44 on a desktop whose
    /// work area begins at 67,32).
    #[test]
    fn a_place_asked_for_again_with_a_new_shadow_moves_nothing() {
        let old = Rect::new(67, 32, 828, 629);
        // before the desktop's report, and after it
        for reported in [false, true] {
            let mut d = Turns::new(AREA);
            d.configure(800, 600);
            if reported {
                assert!(d.report(Rect::new(273, 116, 800, 600), 0));
            }
            d.shadow(shadowed);
            let x = d.x();
            assert!(d.g.left_place(XID, (67, 32), d.t));
            assert!(d.asks(old));
            assert_eq!(d.x(), x, "X stays");
            assert_eq!(d.told(), None);
            if !reported {
                assert!(d.report(NORMAL, 0));
            }
            assert_eq!(d.x(), NORMAL);
            // it is asked for at the place before the shadow, too
            assert!(d.asks(Rect::new(x.x + 14, x.y + 12, 828, 629)));
            assert_eq!(d.x(), NORMAL);
            // a client that insists has it: no fight
            let puts = (0..9).take_while(|_| d.asks(old)).count();
            assert!(puts <= usize::from(PUT_BACKS), "{puts}");
            assert_eq!(d.told(), Some(old));
        }
        // (nor does it when the client placed its window itself, before)
        let mut d = Turns::new(AREA);
        d.client(Rect::new(300, 40, 1213, 768));
        assert_eq!(d.told(), Some(Rect::new(300, 40, 1213, 768)));
        d.configure(800, 600);
        d.shadow(shadowed);
        assert!(d.asks(Rect::new(300, 40, 828, 629)));
        assert_eq!(d.told(), None);
        // another place is the client's own, and so is the old one: later, of
        // a window that has no new shadow, and in a drag of the client's
        let mut d = Turns::new(AREA);
        d.configure(800, 600);
        d.shadow(shadowed);
        d.client(Rect::new(300, 40, 828, 629));
        assert_eq!(d.told(), Some(Rect::new(300, 40, 828, 629)));
        assert!(!d.g.left_place(XID, (67, 32), d.t));
        d.client(old);
        assert_eq!(d.told(), Some(old));
        let mut d = Turns::new(AREA);
        d.configure(800, 600);
        d.shadow(shadowed);
        d.report(NORMAL, 0);
        d.t = ms(d.t, SETTLE.as_millis() as u64);
        assert!(!d.g.left_place(XID, (67, 32), d.t));
        d.client(old);
        assert_eq!(d.told(), Some(old));
        let mut d = Turns::new(AREA);
        d.configure(800, 600);
        d.report(Rect::new(273, 116, 800, 600), 0);
        d.client(Rect::new(67, 32, 800, 600));
        assert_eq!(d.told(), Some(Rect::new(67, 32, 800, 600)));
    }

    /// A client that restores its window and drags it on with a loop of its
    /// own keeps it: the restored place comes back from the desktop later.
    #[test]
    fn a_client_that_drags_its_window_out_of_a_maximise_keeps_it() {
        let mut d = Turns::new(AREA);
        d.held(true);
        d.configure(400, 300);
        d.client(Rect::new(300, 40, 400, 300));
        assert!(!d.report(Rect::new(500, 200, 400, 300), 0));
        assert_eq!(d.x(), Rect::new(300, 40, 400, 300));
        let sent = d.g.frame(XID).map(|m| (m.rect, m.flags));
        assert_eq!(sent, Some((Rect::new(300, 40, 400, 300), mr::USER)));
        // the same when its first move is there before the configure, on its
        // way to the desktop or landed there
        for landed in [false, true] {
            let mut d = Turns::new(AREA);
            d.held(true);
            d.client(Rect::new(300, 40, 1213, 768));
            if landed {
                assert!(d.told().is_some());
            }
            d.g.settle(XID, d.x(), true, d.t);
            assert!(!d.report(Rect::new(500, 200, 1213, 768), 0));
            assert_eq!(d.x(), Rect::new(300, 40, 1213, 768));
            // the next press is another matter: the client has moved nothing
            // yet
            d.told();
            d.held(false);
            d.held(true);
            d.configure(1213, 768);
            assert!(d.report(AREA, st::MAXIMIZED));
            assert_eq!(d.x(), AREA);
        }
    }

    /// Without a new state X keeps its place while the button is held, and
    /// takes the desktop's at the release, with the size it has then: its
    /// client's own resize with the button down is not undone.
    #[test]
    fn a_release_takes_the_desktops_place_and_never_its_size() {
        let mut d = Turns::new(R0);
        d.held(true);
        assert!(!d.report(r(500, 500), 0), "X's place, for now");
        assert_eq!(d.x(), R0);
        assert!(d.held(false));
        assert_eq!(d.x(), r(500, 500));
        // the client resized itself; the desktop's answer is the frame it had
        let mut d = Turns::new(R0);
        d.held(true);
        let grown = Rect::new(100, 100, 600, 500);
        d.client(grown);
        let m = d.g.frame(XID).unwrap();
        assert_eq!(m.rect, grown);
        d.g.failed(XID, true);
        assert!(!d.held(false));
        assert_eq!(d.x(), grown);
        // at S = 2 an odd size stays, too
        let mut d = Turns::new(R0);
        d.g.set_scale(2);
        let odd = Rect::new(100, 100, 299, 201);
        d.sent(odd);
        d.g.resync(XID, Rect::new(50, 50, 150, 101), 0, 11);
        d.serial = 11;
        d.held(true);
        assert!(!d.report(Rect::new(70, 80, 150, 101), 0));
        assert!(d.held(false));
        assert_eq!(d.x(), Rect::new(140, 160, 299, 201));
    }

    /// A tile at the end of a drag that the app gave to the desktop: the
    /// button is let go for X when the desktop takes the pointer, and the
    /// place is the desktop's all along, the size its configure's.
    #[test]
    fn a_window_dropped_on_a_tile_has_the_tiles_size_and_place() {
        for late in [false, true] {
            let mut d = Turns::new(R0);
            d.held(true);
            // (the desktop's reports may overtake the pointer's leave)
            if !late {
                assert!(!d.held(false));
            }
            assert_eq!(d.report(r(20, 60), st::USER), !late);
            if late {
                assert!(d.held(false));
            }
            assert_eq!(d.x(), r(20, 60));
            d.configure(640, 688);
            assert!(!d.report(r(20, 60), st::MAX_VERT), "the frame before");
            assert!(d.report(Rect::new(0, 32, 640, 688), st::MAX_VERT));
            assert_eq!(d.x(), Rect::new(0, 32, 640, 688));
        }
    }

    #[test]
    fn a_user_change_cancels_a_pending_x_move() {
        let mut g = synced(R0);
        let t = t0();
        g.x_configured(XID, r(150, 100), 1, t);
        // before the frame, the user tiles the window
        let tiled = Rect::new(0, 32, 960, 1048);
        assert_eq!(g.changed(XID, tiled, st::USER, 11, t), Some(tiled));
        assert_eq!(g.frame(XID), None, "the X move was cancelled");
        g.x_sent(XID, tiled, 60);
        assert_eq!(g.frame(XID), None);
        assert_eq!(g.x_configured(XID, tiled, 60, t), None);
    }

    #[test]
    fn x_moves_during_a_user_drag_are_put_back() {
        let mut g = synced(R0);
        let t = t0();
        assert_eq!(
            g.changed(XID, r(400, 400), st::USER, 11, t),
            Some(r(400, 400))
        );
        g.x_sent(XID, r(400, 400), 60);
        g.x_configured(XID, r(400, 400), 60, t);
        // the client moves itself mid-drag: the desktop wins
        assert_eq!(
            g.x_configured(XID, r(10, 10), 61, ms(t, 100)),
            Some(r(400, 400))
        );
        g.x_sent(XID, r(400, 400), 62);
        assert_eq!(g.frame(XID), None);
        g.x_configured(XID, r(400, 400), 62, ms(t, 150));
        // the grab ends; just after, the desktop still wins
        assert_eq!(g.changed(XID, r(400, 400), 0, 12, ms(t, 200)), None);
        assert_eq!(
            g.x_configured(XID, r(10, 10), 63, ms(t, 250)),
            Some(r(400, 400))
        );
        g.x_sent(XID, r(400, 400), 64);
        // after the grace, the client's moves go through again
        assert_eq!(g.x_configured(XID, r(10, 10), 65, ms(t, 600)), None);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(10, 10)));
    }

    #[test]
    fn a_user_change_while_ours_is_in_flight_is_restored_if_ours_lands_on_top() {
        let mut g = synced(R0);
        let t = t0();
        g.x_configured(XID, r(150, 100), 1, t);
        g.frame(XID).unwrap();
        // the user drags it on the desktop (a grab) before our move lands
        let max = Rect::new(0, 32, 1920, 1048);
        assert_eq!(g.changed(XID, max, st::USER, 11, t), Some(max));
        g.x_sent(XID, max, 70);
        assert_eq!(g.reply(XID, r(150, 100)), None, "X stays with the user");
        // the user's result goes back to the desktop
        assert_eq!(
            g.frame(XID),
            Some(MoveResize {
                rect: max,
                flags: mr::CLAMP | mr::USER
            })
        );
        assert_eq!(g.reply(XID, max), None);
        assert_eq!(g.frame(XID), None, "converged");
    }

    #[test]
    fn a_desktop_change_before_ours_landed_is_overtaken() {
        // the extension's reply is newer than any Changed before it
        let mut g = synced(R0);
        let t = t0();
        g.x_configured(XID, r(150, 100), 1, t);
        g.frame(XID).unwrap();
        assert_eq!(g.changed(XID, r(20, 20), 0, 11, t), None, "held back");
        assert_eq!(g.reply(XID, r(150, 100)), None, "ours is on top");
        assert_eq!(g.changed(XID, r(150, 100), 0, 12, t), None, "its echo");
        assert_eq!(g.frame(XID), None);
    }

    #[test]
    fn a_grab_keeps_the_desktop_authoritative_until_it_ends() {
        let mut g = synced(R0);
        let t = t0();
        // grab begins (state only), the user drags
        assert_eq!(g.changed(XID, R0, st::USER, 11, t), None);
        assert_eq!(
            g.changed(XID, r(300, 300), st::USER, 12, t),
            Some(r(300, 300))
        );
        g.x_sent(XID, r(300, 300), 5);
        // the client moves itself long after the last report: still put back
        assert_eq!(
            g.x_configured(XID, r(1, 1), 6, ms(t, 5000)),
            Some(r(300, 300))
        );
        g.x_sent(XID, r(300, 300), 7);
        // the grab ends: the client's moves go through again
        assert_eq!(g.changed(XID, r(300, 300), 0, 13, ms(t, 5000)), None);
        assert_eq!(g.x_configured(XID, r(1, 1), 8, ms(t, 6000)), None);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(1, 1)));
    }

    #[test]
    fn a_desktop_change_on_its_own_moves_x() {
        let mut g = synced(R0);
        let t = t0();
        g.x_configured(XID, r(150, 100), 1, t);
        // not the user, not ours: mutter moved it (a monitor went)
        assert_eq!(g.changed(XID, r(0, 0), 0, 11, t), Some(r(0, 0)));
        g.x_sent(XID, r(0, 0), 80);
        assert_eq!(g.frame(XID), None, "the pending X move gave way");
        // one that only confirms X's rectangle does nothing
        assert_eq!(g.changed(XID, r(0, 0), 0, 12, t), None);
    }

    // ---- clamping ----

    #[test]
    fn a_clamped_move_puts_x_back() {
        let mut g = synced(R0);
        let t = t0();
        g.x_configured(XID, r(-50, 100), 1, t);
        g.frame(XID).unwrap();
        // the desktop kept it inside the work area
        assert_eq!(g.reply(XID, r(0, 100)), Some(r(0, 100)));
        g.x_sent(XID, r(0, 100), 90);
        assert_eq!(g.x_configured(XID, r(0, 100), 90, t), None, "our own");
        assert_eq!(g.frame(XID), None);
        assert_eq!(g.changed(XID, r(0, 100), 0, 12, t), None, "the echo");
    }

    #[test]
    fn a_clamped_size_puts_x_back() {
        let mut g = synced(R0);
        let t = t0();
        g.x_configured(XID, Rect::new(100, 100, 5000, 300), 1, t);
        g.frame(XID).unwrap();
        let fit = Rect::new(100, 100, 1820, 300);
        assert_eq!(g.reply(XID, fit), Some(fit));
    }

    #[test]
    fn a_clamped_move_with_a_newer_x_move_waits_for_that() {
        // a client drag pushing past the edge: no back-and-forth per frame,
        // the latest request is clamped in turn
        let mut g = synced(R0);
        let t = t0();
        g.button(XID, true);
        g.x_configured(XID, r(-10, 100), 1, t);
        g.frame(XID).unwrap();
        g.x_configured(XID, r(-20, 100), 2, t);
        assert_eq!(g.reply(XID, r(0, 100)), None);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(-20, 100)));
        // the last one: X goes back to the edge, as under an X WM
        assert_eq!(g.reply(XID, r(0, 100)), Some(r(0, 100)));
    }

    #[test]
    fn an_unclamped_reply_moves_nothing() {
        let mut g = synced(R0);
        g.x_configured(XID, r(1, 1), 1, t0());
        g.frame(XID).unwrap();
        assert_eq!(g.reply(XID, r(1, 1)), None);
    }

    // ---- resync ----

    #[test]
    fn a_resync_makes_x_follow_the_desktop_unless_held() {
        let mut g = Geometry::new();
        g.track(XID, R0);
        assert_eq!(g.resync(XID, r(7, 7), 0, 100), Some(r(7, 7)));
        g.x_sent(XID, r(7, 7), 1);
        assert_eq!(g.resync(XID, r(7, 7), 0, 101), None);
        // a move in flight across a resync waits for its reply
        g.x_configured(XID, r(8, 8), 2, t0());
        g.frame(XID).unwrap();
        assert_eq!(g.resync(XID, r(7, 7), 0, 102), None);
        assert!(g.in_flight(XID));
        assert_eq!(g.reply(XID, r(8, 8)), None);
        // a reconnect voids it, and the stamps restart
        g.x_configured(XID, r(6, 6), 3, t0());
        g.frame(XID).unwrap();
        g.reset();
        assert_eq!(
            g.resync(XID, r(7, 7), 0, 1),
            Some(r(7, 7)),
            "stamps restart"
        );
        assert!(!g.in_flight(XID));
        // held: X's rectangle is pushed instead
        g.x_sent(XID, r(7, 7), 3);
        g.button(XID, true);
        g.x_configured(XID, r(9, 9), 4, t0());
        assert_eq!(g.resync(XID, r(7, 7), 0, 5), None);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(9, 9)));
    }

    // ---- review fixes (0.3.0) ----

    /// The desktop restores the rectangle our last MoveResize got (an
    /// unmaximise, an untile): X follows it (B1).
    #[test]
    fn a_desktop_restore_to_our_last_rectangle_moves_x() {
        let t = t0();
        let a = Rect::new(300, 200, 212, 192);
        let mut g = synced(Rect::new(50, 60, 212, 192));
        assert_eq!(g.x_configured(XID, a, 10, t), None);
        let m = g.frame(XID).expect("sent");
        assert_eq!(g.reply(XID, m.rect), None);
        assert_eq!(g.changed(XID, a, 0, 11, t), None, "its echo");
        // maximised: the configure resized X, the Changed moves it
        let max = Rect::new(0, 32, 1280, 688);
        g.x_sent(XID, max, 20);
        assert_eq!(g.x_configured(XID, max, 20, t), None);
        assert_eq!(
            g.changed(XID, max, st::MAXIMIZED, 12, t),
            None,
            "X is there"
        );
        // unmaximised: the size comes back first, then the position
        let back = Rect::new(0, 32, 212, 192);
        g.x_sent(XID, back, 30);
        assert_eq!(g.x_configured(XID, back, 30, t), None);
        assert_eq!(g.changed(XID, a, 0, 13, t), Some(a), "X follows it back");
    }

    /// The restore configure of a fullscreen (or, before v_ssdheader, a
    /// maximised) window: the first desktop report still carries the
    /// fullscreen surface while the bridge has already re-attached the header
    /// (frame NONE -> chrome), so the same surface is a different *content*
    /// rectangle. It is not a move: X keeps the restore size instead of
    /// re-sending the full-screen rectangle (rc_fix4 item 1, section 10.1 of
    /// rc_0.3.0_vm2.md).
    #[test]
    fn a_restore_echo_does_not_resend_the_maximised_rectangle() {
        let t = t0();
        let pre = Rect::new(200, 200, 366, 266);
        let mut g = synced(pre);
        // maximised: the compositor configure, frame NONE (content = surface)
        let max = Rect::new(67, 32, 1853, 1168);
        g.x_sent(XID, max, 10);
        assert_eq!(g.x_configured(XID, max, 10, t), None);
        assert_eq!(g.changed(XID, max, st::MAXIMIZED, 11, t), None);
        // restore configure: X gets the pre-maximise *size* at the maximised
        // position; the position comes with a later Changed
        let sized = Rect::new(67, 32, 366, 266);
        g.x_sent(XID, sized, 20);
        assert_eq!(g.x_configured(XID, sized, 20, t), None);
        g.settle(XID, sized, true, t);
        // the header came back: the same maximised surface is now
        // (67,32,1853,1168) -> content (73,78,1841,1116). Its position is
        // the one the desktop already had: the stale state surface, no move.
        let stale = Rect::new(73, 78, 1841, 1116);
        g.reframe_desk(XID, stale);
        // the sync takes its size from X (desktop_position), so the report
        // is (73,78) with X's restore size
        assert_eq!(g.changed(XID, Rect::new(73, 78, 366, 266), 0, 12, t), None);
        assert_eq!(g.x_rect(XID), Some(sized), "X keeps the restore size");
        // the desktop moves it to the pre-maximise position: followed
        assert_eq!(
            g.changed(XID, Rect::new(200, 200, 366, 266), 0, 13, t),
            Some(pre)
        );
        g.x_sent(XID, pre, 30); // the caller configures X to what it returned
        assert_eq!(g.x_rect(XID), Some(pre));
    }

    /// The settle window is bounded: a report of another size after it is a
    /// real desktop move again (a maximised bridge window is still resizable
    /// from the desktop after the transition).
    #[test]
    fn a_settle_window_expires() {
        let t = t0();
        let expected = Rect::new(0, 0, 400, 300);
        let mut g = synced(expected);
        g.settle(XID, expected, true, t);
        // the same position, another size: a stale state surface while
        // settling, a real desktop resize once the window has passed
        let other = Rect::new(0, 0, 500, 400);
        assert_eq!(g.changed(XID, other, 0, 11, t), None, "still settling");
        let later = ms(t, SETTLE.as_millis() as u64 + 1);
        assert_eq!(g.changed(XID, other, 0, 12, later), Some(other));
    }

    /// A state-only report (focus, keep-above) while X's own move waits
    /// does not put X back.
    #[test]
    fn a_state_change_does_not_undo_a_pending_x_move() {
        let t = t0();
        let mut g = synced(R0);
        assert_eq!(g.x_configured(XID, r(300, 100), 1, t), None);
        assert_eq!(g.changed(XID, R0, st::FOCUSED, 11, t), None);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(300, 100)));
    }

    /// A GetState computed before a Changed and delivered after it does
    /// not move X back (M6).
    #[test]
    fn an_older_resync_does_not_rewind_a_newer_changed() {
        let t = t0();
        let mut g = synced(r(50, 60));
        let newer = r(700, 300);
        assert_eq!(g.changed(XID, newer, 0, 20, t), Some(newer));
        g.x_sent(XID, newer, 5);
        assert_eq!(g.resync(XID, r(600, 300), 0, 19), None);
        assert_eq!(g.desk(XID), Some(newer));
    }

    /// The reply to our move delivered after the echo of a later move:
    /// the later state stands (M6).
    #[test]
    fn a_reply_older_than_a_report_settles_only_its_request() {
        let t = t0();
        let mut g = synced(R0);
        g.x_configured(XID, r(200, 100), 1, t);
        let m = g.frame(XID).unwrap();
        // the desktop applied ours (stamp 20), then moved it on its own
        // (stamp 21); the signal thread is quicker than the worker
        assert_eq!(g.changed(XID, r(0, 0), 0, 21, t), None, "ours in flight");
        assert_eq!(
            g.applied(XID, m.rect, m.rect, Some(20)),
            Some(r(0, 0)),
            "X follows the newer report"
        );
        assert!(!g.in_flight(XID));
        // the echo of an earlier position after a newer reply is stale
        g.x_sent(XID, r(0, 0), 2);
        g.x_configured(XID, r(40, 0), 3, t);
        let m = g.frame(XID).unwrap();
        assert_eq!(g.applied(XID, m.rect, m.rect, Some(30)), None);
        assert_eq!(g.changed(XID, r(0, 0), 0, 29, t), None, "stale");
        assert_eq!(g.desk(XID), Some(r(40, 0)));
    }

    /// A reply is matched to its request: one that is not in flight is
    /// ignored.
    #[test]
    fn a_reply_to_another_request_is_ignored() {
        let mut g = synced(R0);
        g.x_configured(XID, r(10, 0), 1, t0());
        let m = g.frame(XID).unwrap();
        assert_eq!(g.applied(XID, r(99, 99), r(99, 99), None), None);
        assert!(g.in_flight(XID), "still waiting for its own");
        assert_eq!(g.applied(XID, m.rect, m.rect, None), None);
        assert!(!g.in_flight(XID));
    }

    #[test]
    fn a_reply_matches_an_odd_x_position_through_the_rounding_at_2x() {
        let mut g = Geometry::new();
        g.set_scale(2);
        g.track(XID, Rect::new(600, 400, 220, 160));
        assert_eq!(g.resync(XID, Rect::new(300, 200, 110, 80), 0, 1), None);
        let t = t0();
        // the client moved its X window to an odd y: 405 -> logical 203
        assert_eq!(
            g.x_configured(XID, Rect::new(610, 405, 220, 160), 2, t),
            None
        );
        let m = g.frame(XID).expect("the move is pending");
        assert_eq!(m.rect, Rect::new(305, 203, 110, 80));
        assert!(g.in_flight(XID));
        // the desktop's reply carries the same logical content rectangle
        assert_eq!(g.applied(XID, m.rect, m.rect, None), None);
        assert!(!g.in_flight(XID), "the reply must settle the request");
    }

    #[test]
    fn a_grab_at_2x_keeps_the_content_size_in_x_pixels() {
        let mut g = Geometry::new();
        g.set_scale(2);
        g.track(XID, Rect::new(200, 100, 400, 300));
        let t = t0();
        // the desktop reports the same content in logical pixels (200x150),
        // not a resize to half the X content
        assert_eq!(
            g.changed(XID, Rect::new(100, 50, 200, 150), st::USER, 11, t),
            None
        );
        // a user move to logical 150,75: X content 300,150 in X pixels
        assert_eq!(
            g.changed(XID, Rect::new(150, 75, 200, 150), st::USER, 12, t),
            Some(Rect::new(300, 150, 400, 300))
        );
    }

    /// While the user has the window, a client that re-asserts its
    /// position is put back a few times per desktop report, not at X
    /// speed, and only its position (M8).
    #[test]
    fn put_backs_during_a_grab_are_bounded_and_keep_the_clients_size() {
        let t = t0();
        let mut g = synced(r(400, 300));
        let user = r(600, 300);
        assert_eq!(g.changed(XID, user, st::USER, 11, t), Some(user));
        g.x_sent(XID, user, 1);
        let mut n = 0;
        for i in 0..1000u64 {
            if let Some(back) = g.x_configured(XID, r(400, 300), 2 + 2 * i, t) {
                n += 1;
                g.x_sent(XID, back, 3 + 2 * i);
            }
        }
        assert_eq!(n, usize::from(PUT_BACKS));
        // the next report allows a few more
        assert_eq!(
            g.changed(XID, r(610, 300), st::USER, 12, t),
            Some(r(610, 300))
        );
        g.x_sent(XID, r(610, 300), 3000);
        // a resize of its own during the user's move keeps its size
        let grown = Rect::new(400, 300, R0.w + 50, R0.h);
        assert_eq!(
            g.x_configured(XID, grown, 3001, t),
            Some(Rect::new(610, 300, R0.w + 50, R0.h))
        );
        // the grab ends where the client left X: X follows the desktop
        g.x_sent(XID, Rect::new(610, 300, R0.w + 50, R0.h), 3002);
        for i in 0..10u64 {
            if let Some(back) = g.x_configured(XID, r(400, 300), 3003 + 2 * i, t) {
                g.x_sent(XID, back, 3004 + 2 * i);
            }
        }
        assert_eq!(g.x_rect(XID), Some(r(400, 300)), "it gave up");
        assert_eq!(g.changed(XID, r(610, 300), 0, 13, t), Some(r(610, 300)));
        // after the grace, a client that insists wins
        g.x_sent(XID, r(610, 300), 4000);
        let later = ms(t, 50);
        let mut back = 0;
        for i in 0..10u64 {
            if let Some(b) = g.x_configured(XID, r(400, 300), 4001 + 2 * i, later) {
                back += 1;
                g.x_sent(XID, b, 4002 + 2 * i);
            }
        }
        assert!(back <= usize::from(PUT_BACKS));
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(400, 300)));
    }

    /// A MoveResize that times out may still land: its late report is
    /// ours, and X's newer position goes next (fallback review).
    #[test]
    fn a_timed_out_move_that_lands_late_is_ours() {
        let t = t0();
        let mut g = synced(R0);
        g.x_configured(XID, r(100, 300), 1, t);
        let a = g.frame(XID).unwrap();
        g.x_configured(XID, r(500, 300), 2, t);
        g.failed(XID, false); // timed out
        assert_eq!(g.changed(XID, a.rect, 0, 11, t), None, "no X move");
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(500, 300)));
        // an error reply did nothing: forget it
        let mut g = synced(R0);
        g.x_configured(XID, r(100, 300), 1, t);
        g.frame(XID).unwrap();
        g.failed(XID, true);
        assert!(!g.pending(XID) && !g.in_flight(XID));
        // a timeout with X still where it asked: sent again (a no-op if it
        // landed)
        let mut g = synced(R0);
        g.x_configured(XID, r(100, 300), 1, t);
        g.frame(XID).unwrap();
        g.failed(XID, false);
        assert_eq!(g.frame(XID).map(|m| m.rect), Some(r(100, 300)));
    }

    fn monitor(index: i32, rect: Rect, scale: f64) -> MonitorInfo {
        MonitorInfo {
            index,
            rect,
            work_area: rect,
            scale,
            primary: index == 0,
        }
    }

    #[test]
    fn the_layout_must_fit_the_x_screen_in_x_space() {
        let one = monitor(0, Rect::new(0, 0, 1280, 720), 1.0);
        assert_eq!(
            layout_fits(std::slice::from_ref(&one), (1280, 720), 1),
            Ok(())
        );
        assert_eq!(
            layout_fits(
                &[one.clone(), monitor(1, Rect::new(1280, 0, 1280, 720), 1.0)],
                (2560, 720),
                1
            ),
            Ok(())
        );
        // a monitor added and the X screen could not grow (Xvfb)
        assert!(
            layout_fits(
                &[one.clone(), monitor(1, Rect::new(1280, 0, 1280, 720), 1.0)],
                (1280, 720),
                1
            )
            .is_err()
        );
        // scaled with HiDPI off: X and the desktop are in different spaces
        assert!(
            layout_fits(
                &[monitor(0, Rect::new(0, 0, 1280, 720), 2.0)],
                (2560, 1440),
                1
            )
            .is_err()
        );
        assert!(
            layout_fits(
                &[monitor(0, Rect::new(0, 0, 1280, 720), 1.25)],
                (1600, 900),
                1
            )
            .is_err()
        );
        assert!(layout_fits(&[], (1280, 720), 1).is_err());
    }

    #[test]
    fn hidpi_scales_the_x_screen_by_the_largest_monitor_scale_rounded_up() {
        let m = |rect, scale| monitor(0, rect, scale);
        // 1x: identity
        assert_eq!(hidpi_scale(&[m(Rect::new(0, 0, 1280, 720), 1.0)]), 1);
        // 2x: 2, and the X screen is twice the logical layout
        let two = m(Rect::new(0, 0, 1280, 720), 2.0);
        assert_eq!(hidpi_scale(std::slice::from_ref(&two)), 2);
        assert_eq!(
            layout_fits(std::slice::from_ref(&two), (2560, 1440), 2),
            Ok(())
        );
        assert!(layout_fits(std::slice::from_ref(&two), (1280, 720), 2).is_err());
        // 1.25x rounds up to 2 (Xwayland's model: integer S, downscaled to logical)
        let frac = m(Rect::new(0, 0, 1536, 864), 1.25);
        assert_eq!(hidpi_scale(std::slice::from_ref(&frac)), 2);
        assert_eq!(
            layout_fits(std::slice::from_ref(&frac), (3072, 1728), 2),
            Ok(())
        );
        // mixed 1x + 2x: one S for the whole X screen
        let mixed = [
            monitor(0, Rect::new(0, 0, 1280, 720), 1.0),
            monitor(1, Rect::new(1280, 0, 1280, 720), 2.0),
        ];
        assert_eq!(hidpi_scale(&mixed), 2);
        assert_eq!(layout_fits(&mixed, (5120, 1440), 2), Ok(()));
        // 3x
        assert_eq!(hidpi_scale(&[m(Rect::new(0, 0, 640, 360), 3.0)]), 3);
    }

    #[test]
    fn a_configure_size_is_logical() {
        // xdg_toplevel's width/height are logical (surface-local): X is
        // logical x S, or a configure of the window's current size would
        // shrink an X window by S every time the compositor sent one
        assert_eq!(Space::new(1).configure_size(300, 200), (300, 200));
        assert_eq!(Space::new(2).configure_size(300, 200), (600, 400));
        assert_eq!(Space::new(2).configure_size(0, 0), (0, 0));
        // 1.25x still runs at S = 2, and an odd logical size rounds once
        assert_eq!(Space::new(2).configure_size(1537, 865), (3074, 1730));
    }

    #[test]
    fn space_converts_between_logical_and_x_pixels() {
        let r = Rect::new(10, 20, 300, 200);
        assert_eq!(Space::new(1).to_x(r), r);
        assert_eq!(Space::new(1).to_desk(r), r);
        assert_eq!(Space::new(2).to_x(r), Rect::new(20, 40, 600, 400));
        assert_eq!(Space::new(2).to_desk(Rect::new(20, 40, 600, 400)), r);
        // 1.25x runs at S = 2: destination is the logical rectangle
        assert_eq!(
            Space::new(2).to_x(Rect::new(0, 0, 1536, 864)),
            Rect::new(0, 0, 3072, 1728)
        );
        assert_eq!(
            Space::new(2).to_desk(Rect::new(0, 0, 3072, 1728)),
            Rect::new(0, 0, 1536, 864)
        );
        // rounding happens once, at the boundary
        assert_eq!(
            Space::new(2).to_desk(Rect::new(1, 3, 5, 7)),
            Rect::new(1, 2, 3, 4)
        );
    }

    /// What reverse.rs hands `resync`/`changed`: the desktop's position with
    /// X's own size (`desktop_position`).
    fn report(g: &Geometry, desk: Rect) -> Rect {
        desktop_position(desk, g.x_rect(XID).unwrap(), g.space())
    }

    #[test]
    fn an_s_change_keeps_each_x_window_as_the_x_server_has_it() {
        // a 400x300 X window at 100,50 on an unscaled desktop
        let mut g = Geometry::new();
        g.track(XID, Rect::new(100, 50, 400, 300));
        let r = report(&g, Rect::new(100, 50, 400, 300));
        assert_eq!(g.resync(XID, r, 0, 1), None);
        // 1 -> 2: nothing configured X, so its rectangle stands (0.3.0 made it
        // 200,100 800x600 here, and the resync then found it "already there")
        g.set_scale(2);
        assert_eq!(g.x_rect(XID), Some(Rect::new(100, 50, 400, 300)));
        assert_eq!(
            g.desk(XID),
            None,
            "the screen was reconfigured: wait for a resync"
        );
        assert_eq!(g.space(), Space::new(2));
        // the desktop still has it at 100,50 (its surface is now 200x150
        // logical): X goes to 200,100 in the new space, at its own size
        let r = report(&g, Rect::new(100, 50, 200, 150));
        assert_eq!(r, Rect::new(100, 50, 200, 150));
        assert_eq!(g.resync(XID, r, 0, 2), Some(Rect::new(200, 100, 400, 300)));
    }

    #[test]
    fn after_two_to_one_the_resync_puts_x_where_the_desktop_has_it() {
        // a 400x300 X window at 200,100 at S = 2 (logical 100,50 200x150)
        let mut g = Geometry::new();
        g.set_scale(2);
        g.track(XID, Rect::new(200, 100, 400, 300));
        let r = report(&g, Rect::new(100, 50, 200, 150));
        assert_eq!(g.resync(XID, r, 0, 1), None);
        // 2 -> 1: the desktop moved it to logical 760,465 (mutter keeps a
        // window's place in the monitor); X follows there at S = 1, 400x300
        g.set_scale(1);
        assert_eq!(g.x_rect(XID), Some(Rect::new(200, 100, 400, 300)));
        let r = report(&g, Rect::new(760, 465, 200, 150));
        assert_eq!(
            r,
            Rect::new(760, 465, 400, 300),
            "X's size, not the old logical one"
        );
        assert_eq!(g.resync(XID, r, 0, 2), Some(Rect::new(760, 465, 400, 300)));
        // and the same position again is no move (0.3.0 left X at 200,100
        // because it believed X was at the desktop's rectangle already)
        g.x_sent(XID, Rect::new(760, 465, 400, 300), 9);
        assert_eq!(
            g.x_configured(XID, Rect::new(760, 465, 400, 300), 9, t0()),
            None
        );
        let r = report(&g, Rect::new(760, 465, 400, 300));
        assert_eq!(g.resync(XID, r, 0, 3), None);
    }

    #[test]
    fn an_odd_x_size_at_2x_is_never_rounded_by_a_desktop_report() {
        // GTK's client-side-decorated 352x299 at S = 2 (logical 176x149.5)
        let x = Rect::new(200, 100, 352, 299);
        let mut g = Geometry::new();
        g.set_scale(2);
        g.track(XID, x);
        let at = |g: &Geometry, px, py| report(g, Rect::new(px, py, 999, 999));
        // a resync, a desktop move and a user's drag: the position follows,
        // the size stays X's to the pixel (0.3.0 made it 352x300 each time,
        // and that ConfigureWindow undid a resize GTK had just made)
        let r = at(&g, 100, 50);
        assert_eq!(g.resync(XID, r, 0, 1), None, "X is there already");
        let r = at(&g, 150, 60);
        assert_eq!(
            g.changed(XID, r, 0, 2, t0()),
            Some(Rect::new(300, 120, 352, 299))
        );
        g.x_sent(XID, Rect::new(300, 120, 352, 299), 5);
        g.x_configured(XID, Rect::new(300, 120, 352, 299), 5, t0());
        let r = at(&g, 160, 60);
        assert_eq!(
            g.changed(XID, r, st::USER, 3, t0()),
            Some(Rect::new(320, 120, 352, 299))
        );
        // a size of the desktop's own (tiling) is still taken
        assert_eq!(
            g.changed(XID, Rect::new(0, 16, 480, 524), st::USER, 4, t0()),
            Some(Rect::new(0, 32, 960, 1048))
        );
    }

    #[test]
    fn an_s_change_drops_what_was_in_flight_in_the_old_space() {
        let mut g = Geometry::new();
        g.track(XID, Rect::new(100, 50, 400, 300));
        let r = report(&g, Rect::new(100, 50, 400, 300));
        g.resync(XID, r, 0, 1);
        g.x_configured(XID, Rect::new(120, 50, 400, 300), 1, t0());
        let m = g.frame(XID).expect("a move goes");
        assert!(g.in_flight(XID));
        g.set_scale(2);
        assert!(!g.in_flight(XID) && !g.pending(XID));
        // its late reply (old-space coordinates) moves nothing
        assert_eq!(g.applied(XID, m.rect, m.rect, Some(2)), None);
        assert_eq!(g.x_rect(XID), Some(Rect::new(120, 50, 400, 300)));
    }

    #[test]
    fn reports_after_monitors_changed_wait_for_the_new_layout() {
        let mut gate: LayoutGate<u32> = LayoutGate::new();
        assert!(!gate.holds(5), "no change pending: taken at once");
        gate.changed(10, false);
        assert!(!gate.holds(9), "sent before the change: the old layout's");
        assert!(gate.holds(11), "sent after it: the new layout's");
        gate.hold(11);
        gate.hold(12);
        assert_eq!(gate.waiting(), 2);
        assert_eq!(gate.answered(), Answered::Release(vec![11, 12]));
        assert!(!gate.holds(13), "answered: taken at once again");
        assert_eq!(gate.answered(), Answered::Release(vec![]));
    }

    #[test]
    fn a_change_while_the_monitors_were_asked_waits_for_the_next_answer() {
        let mut gate: LayoutGate<u32> = LayoutGate::new();
        gate.changed(10, false);
        // another change while that GetMonitors is on its way: its answer
        // may predate it
        gate.changed(20, true);
        assert!(gate.holds(15), "after the first change: not answered yet");
        assert!(gate.holds(21));
        gate.hold(15);
        gate.hold(21);
        assert_eq!(gate.answered(), Answered::AskAgain);
        assert!(gate.holds(22), "still waiting");
        gate.hold(22);
        assert_eq!(gate.answered(), Answered::Release(vec![15, 21, 22]));
        // the oldest unanswered change decides
        gate.changed(30, false);
        gate.changed(40, false);
        assert!(!gate.holds(28));
        assert!(gate.holds(31));
    }

    #[test]
    fn the_layout_gate_survives_wrapping_stamps_and_drops_on_reset() {
        let mut gate: LayoutGate<u32> = LayoutGate::new();
        gate.changed(u32::MAX - 1, false);
        assert!(gate.holds(u32::MAX));
        assert!(gate.holds(3), "wrapped: still newer");
        assert!(!gate.holds(u32::MAX - 5));
        gate.hold(3);
        gate.reset();
        assert!(!gate.holds(4));
        assert_eq!(gate.answered(), Answered::Release(vec![]));
        // bounded
        gate.changed(1, false);
        for i in 0..(MAX_HELD as u32 + 10) {
            gate.hold(i);
        }
        assert_eq!(gate.waiting(), MAX_HELD);
        match gate.answered() {
            Answered::Release(v) => assert_eq!(v.first(), Some(&10), "the oldest went"),
            a => panic!("{a:?}"),
        }
    }

    #[test]
    fn a_failed_get_monitors_is_asked_once_more_then_what_waited_goes() {
        let mut gate: LayoutGate<u32> = LayoutGate::new();
        gate.changed(10, false);
        gate.hold(11);
        assert!(gate.failed(), "the first failure: ask once more");
        assert!(gate.holds(12), "the reports wait on for that answer");
        gate.hold(12);
        assert_eq!(
            gate.answered(),
            Answered::Release(vec![11, 12]),
            "the retry's answer takes them at its S"
        );
        // an answer ends the retry: the next failure is asked again too
        gate.changed(20, false);
        gate.hold(21);
        assert!(gate.failed());
        assert!(!gate.failed(), "failed again: no more asking");
        assert_eq!(gate.waiting(), 0, "what waited is dropped");
        assert!(!gate.holds(22), "the next reports are taken at once");
        // the next change starts afresh
        gate.changed(30, false);
        assert!(gate.failed());
    }

    #[test]
    fn always_on_top_from_the_desktop_becomes_the_windows_own() {
        let mut l = Layers::new();
        l.set(1, true, None);
        assert_eq!(l.changes(), vec![(1, true)]);
        assert!(!l.desktop(1, true), "what it was told");
        assert!(l.desktop(1, false), "the user turned it off");
        assert!(!l.above(1));
        assert_eq!(l.changes(), vec![], "nothing to tell back");
        l.retell();
        assert_eq!(l.changes(), vec![], "a retell repeats the user's choice");
        assert!(l.desktop(1, true));
        l.retell();
        assert_eq!(l.changes(), vec![(1, true)]);
        assert!(!l.desktop(2, true), "unknown windows are not taken");
    }

    #[test]
    fn the_desktops_first_report_of_a_window_is_never_the_users_change() {
        // a keep-above told at map that overtook the window's tag (winstate
        // audit C2): the desktop's first report says "not above"
        let mut l = Layers::new();
        l.set(1, true, None);
        assert_eq!(l.changes(), vec![(1, true)]);
        assert!(l.told_above(1));
        assert!(l.first_report(1, false), "the telling was lost");
        assert!(l.above(1), "still the window's wish");
        assert_eq!(l.changes(), vec![(1, true)], "told again");
        // the next report is the desktop's state: a user's change again
        assert!(!l.desktop(1, true));
        assert!(l.desktop(1, false), "the user turned it off");
        // a first report that agrees, or a window never told above: nothing
        let mut l = Layers::new();
        l.set(2, true, None);
        l.changes();
        assert!(!l.first_report(2, true));
        assert_eq!(l.changes(), vec![]);
        l.set(3, false, None);
        assert!(!l.first_report(3, false));
        assert!(!l.first_report(3, true), "not told: not a lost telling");
        assert!(!l.above(3), "and not the window's wish either");
        // without the guard, the first report became the wish
        let mut l = Layers::new();
        l.set(4, true, None);
        l.changes();
        assert!(l.desktop(4, false));
        assert!(!l.above(4));
    }

    #[test]
    fn a_reset_forgets_what_was_in_flight() {
        let mut g = synced(R0);
        g.x_configured(XID, r(1, 1), 1, t0());
        g.frame(XID).unwrap();
        g.reset();
        assert!(!g.in_flight(XID));
        assert_eq!(g.reply(XID, r(1, 1)), None, "a late reply is ignored");
        assert_eq!(g.frame(XID), None);
        assert!(g.is_tracked(XID));
    }

    // ---- a longer run: a client dragging its own window to an edge ----

    #[test]
    fn a_client_drag_converges() {
        let mut g = synced(R0);
        let t = t0();
        let mut seq = 0;
        let mut desk = R0;
        let mut x = R0;
        let mut sent = 0;
        g.button(XID, true);
        for _ in 0..60 {
            // the client moves itself left 10 px per motion, 2 motions a frame
            for _ in 0..2 {
                seq += 1;
                x.x -= 10;
                assert_eq!(g.x_configured(XID, x, seq, t), None);
            }
            if let Some(m) = g.frame(XID) {
                sent += 1;
                // the desktop clamps at x = 0 and replies at once
                desk = Rect {
                    x: m.rect.x.max(0),
                    ..m.rect
                };
                if let Some(back) = g.reply(XID, desk) {
                    seq += 1;
                    g.x_sent(XID, back, seq);
                    x = back;
                }
            }
        }
        assert_eq!(sent, 60, "one request per frame");
        g.button(XID, false);
        if let Some(m) = g.frame(XID) {
            desk = Rect {
                x: m.rect.x.max(0),
                ..m.rect
            };
            if let Some(back) = g.reply(XID, desk) {
                x = back;
            }
        }
        assert_eq!(desk.x, 0, "held at the edge");
        assert_eq!(x, desk, "X and the desktop agree");
    }

    // ---- the loop guard ----

    #[test]
    fn a_refused_request_is_forwarded_once_per_window_per_interval() {
        let mut g = RaiseGate::new();
        let t = t0();
        assert!(g.refuse(XID, t), "first refusal");
        assert!(!g.refuse(XID, ms(t, 100)), "again: ignored");
        assert!(!g.refuse(XID, ms(t, 2999)), "still within 3 s");
        assert!(g.refuse(XID, ms(t, 3000)), "one interval later");
        // per window: another window gets its own attempt
        assert!(g.refuse(7, ms(t, 3001)));
        g.forget_window(7);
        assert!(g.refuse(7, ms(t, 3002)), "forgotten");
    }

    #[test]
    fn a_self_raise_loop_cannot_flicker() {
        // a timer re-raising every 50 ms for a minute, nobody touching it
        let mut g = RaiseGate::new();
        let t = t0();
        let forwarded = (0..1200).filter(|i| g.refuse(XID, ms(t, i * 50))).count();
        assert_eq!(forwarded, 20, "one per 3 s");
    }

    // ---- the integration's decisions ----

    #[test]
    fn the_shared_rectangle_includes_the_border() {
        assert_eq!(outer_rect(10, 20, 100, 50, 0), Rect::new(10, 20, 100, 50));
        assert_eq!(outer_rect(10, 20, 100, 50, 2), Rect::new(10, 20, 104, 54));
        assert_eq!(outer_rect(-5, -7, 1, 1, 0), Rect::new(-5, -7, 1, 1));
        assert_eq!(inner_size(104, 54, 2), (100, 50));
        assert_eq!(inner_size(100, 50, 0), (100, 50));
        assert_eq!(inner_size(3, 3, 2), (1, 1), "never below 1x1");
        // round trip
        let r = outer_rect(1, 2, 640, 480, 1);
        assert_eq!(inner_size(r.w, r.h, 1), (640, 480));
    }

    #[test]
    fn desktop_reports_carry_the_position_not_the_size() {
        // the client grew to 500x400; the desktop still reports its last
        // frame (400x300) at a new position: X keeps its size
        let x = Rect::new(100, 100, 500, 400);
        let desk = Rect::new(150, 120, 400, 300);
        assert_eq!(
            desktop_position(desk, x, Space::new(1)),
            Rect::new(150, 120, 500, 400)
        );
        // fed to Geometry, the stale size does not shrink X back
        let mut g = synced(Rect::new(100, 100, 400, 300));
        let t = t0();
        assert_eq!(g.x_configured(XID, x, 1, t), None);
        let m = g.frame(XID).expect("the client's resize goes out");
        assert_eq!(m.rect, x);
        assert_eq!(g.reply(XID, x), None);
        let stale = Rect::new(100, 100, 400, 300);
        assert_eq!(
            g.changed(
                XID,
                desktop_position(stale, g.x_rect(XID).unwrap(), Space::new(1)),
                0,
                11,
                t
            ),
            None,
            "the frame before the new buffer is no desktop resize"
        );
        assert_eq!(g.x_rect(XID), Some(x));
    }

    #[test]
    fn desktop_reports_carry_the_logical_size_at_s() {
        // a 600x400 X window at S = 2 is 300x200 on the desktop: a reported
        // logical 300x200 must stay 600x400 X, not become 1200x800
        let x = Rect::new(0, 0, 600, 400);
        let desk = Rect::new(363, 216, 300, 200);
        assert_eq!(
            desktop_position(desk, x, Space::new(2)),
            Rect::new(363, 216, 300, 200)
        );
        // a stale logical frame (250x150) does not shrink the X size either
        assert_eq!(
            desktop_position(Rect::new(363, 216, 250, 150), x, Space::new(2)),
            Rect::new(363, 216, 300, 200)
        );
        // rounding once: an odd X size
        assert_eq!(
            desktop_position(desk, Rect::new(0, 0, 601, 401), Space::new(2)),
            Rect::new(363, 216, 301, 201)
        );
    }

    #[test]
    fn a_user_or_meaningful_program_position_opens_there() {
        let flags = |f: u32| vec![f, 0, 0, 0, 0];
        assert_eq!(
            initial_position(&flags(1), 300, 200),
            Some((300, 200)),
            "USPosition"
        );
        assert_eq!(
            initial_position(&flags(1), 0, 0),
            Some((0, 0)),
            "the user's 0,0 too"
        );
        assert_eq!(
            initial_position(&flags(4), 300, 200),
            Some((300, 200)),
            "PPosition"
        );
        assert_eq!(
            initial_position(&flags(4), 0, 0),
            None,
            "a program's 0,0 is no position"
        );
        assert_eq!(initial_position(&flags(5), 0, 0), Some((0, 0)));
        assert_eq!(
            initial_position(&flags(2 | 8), 300, 200),
            None,
            "sizes only"
        );
        assert_eq!(initial_position(&flags(0), 300, 200), None);
        assert_eq!(initial_position(&[], 300, 200), None, "no WM_NORMAL_HINTS");
    }

    #[test]
    fn win_gravity_moves_the_frame_as_mutter_adjust_for_gravity() {
        let hints = |g: u32| {
            let mut h = vec![0; 18];
            h[17] = g;
            h
        };
        assert_eq!(win_gravity(&[]), 1, "NorthWest is the default");
        assert_eq!(win_gravity(&hints(0)), 1, "Forget is the default");
        assert_eq!(win_gravity(&hints(10)), 10);
        // the visible frame has the header on top and no side/bottom border
        let borders = (0, 0, 46, 0);
        assert_eq!(
            adjust_for_gravity(1, 50, 100, borders),
            (50, 100),
            "NorthWest: the client's point is the frame's top-left"
        );
        assert_eq!(
            adjust_for_gravity(10, 50, 100, borders),
            (50, 54),
            "Static: the client's point is the content's top-left, below the header"
        );
        assert_eq!(
            adjust_for_gravity(5, 50, 100, borders),
            (50, 77),
            "Center: the point is the frame's middle"
        );
        assert_eq!(
            adjust_for_gravity(8, 50, 100, borders),
            (50, 54),
            "South: the point is the frame's bottom"
        );
        // with visible side borders, the horizontal gravities use them too
        let b = (6, 4, 46, 10);
        assert_eq!(adjust_for_gravity(10, 50, 100, b), (44, 54));
        assert_eq!(adjust_for_gravity(5, 50, 100, b), (45, 72));
        assert_eq!(adjust_for_gravity(9, 50, 100, b), (40, 44));
        assert_eq!(adjust_for_gravity(6, 50, 100, b), (40, 72), "East: middle");
    }

    #[test]
    fn urgency_is_wm_hints_bit_8() {
        assert!(urgent(&[1 << 8, 1, 0]));
        assert!(urgent(&[(1 << 8) | 3, 1, 1]));
        assert!(!urgent(&[3, 1, 1]));
        assert!(!urgent(&[]));
    }

    #[test]
    fn the_pointer_maps_from_the_desktops_position_once_known() {
        assert_eq!(
            pointer_origin(None, (5, 6)),
            (5, 6),
            "not reported yet: X's"
        );
        assert_eq!(
            pointer_origin(Some(Rect::new(70, 80, 1, 1)), (5, 6)),
            (70, 80)
        );
        assert_eq!(
            pointer_origin(Some(Rect::new(1 << 20, -(1 << 20), 1, 1)), (0, 0)),
            (i16::MAX, i16::MIN)
        );
    }

    /// The X client's own drag loop (window = pointer - grab offset) with
    /// the pointer mapped from the desktop's position: the desktop window
    /// stays under the pointer step for step.
    #[test]
    fn a_self_drag_follows_the_pointer_with_the_desktops_origin() {
        let start = Rect::new(100, 100, 200, 150);
        let mut g = synced(start);
        let t = t0();
        let grab = 10; // the pointer is 10 px into the window
        let (mut p, mut desk_actual, mut seq) = (110, 100, 1u64);
        assert!(g.button(XID, true).is_none());
        for _ in 0..40 {
            p += 7; // the desktop's pointer
            let sx = p - desk_actual; // wl_pointer.motion, surface-local
            let origin = i32::from(pointer_origin(g.desk(XID), (0, 0)).0);
            let root = origin + sx;
            let x = Rect::new(root - grab, 100, 200, 150);
            seq += 1;
            assert_eq!(g.x_configured(XID, x, seq, t), None);
            if let Some(m) = g.frame(XID) {
                assert_ne!(m.flags & mr::USER, 0, "a held drag is the user's");
                desk_actual = m.rect.x; // mutter moves it in the call
                assert_eq!(g.reply(XID, m.rect), None);
            }
            assert_eq!(root, p, "the X pointer is where the desktop's is");
        }
        assert_eq!(desk_actual, p - grab, "the desktop window followed");
        assert_eq!(g.x_rect(XID).unwrap().x, p - grab);
        assert!(g.button(XID, false).is_none(), "nothing to put back");
    }

    /// Why 0.1.2's held mapping is not kept with the sync: once the surface
    /// moves under the pointer, a fixed origin reads only part of the
    /// pointer's motion and the window falls behind it.
    #[test]
    fn a_held_origin_would_stall_a_drag_the_desktop_follows() {
        let (fixed_origin, grab) = (100, 10);
        let (mut p, mut desk_actual) = (110, 100);
        let mut window = 100;
        for _ in 0..20 {
            p += 7;
            let root = fixed_origin + (p - desk_actual);
            window = root - grab;
            desk_actual = window; // the desktop follows X
        }
        // half the pointer's speed: 70 px behind after 20 steps of 7
        assert_eq!(p - grab - window, 70, "window {window}, pointer {p}");
    }

    #[test]
    fn move_resizes_go_with_frames_or_every_16_ms() {
        let t = t0();
        assert_eq!(send_due(None, None, t), Due::Now);
        assert_eq!(
            send_due(Some(t), None, ms(t, 5)),
            Due::Frame,
            "a commit waits"
        );
        assert_eq!(
            send_due(Some(t), Some(t), ms(t, 150)),
            Due::Now,
            "a frame callback this late does not hold it"
        );
        assert_eq!(send_due(None, Some(t), ms(t, 5)), Due::At(ms(t, 16)));
        assert_eq!(send_due(None, Some(t), ms(t, 16)), Due::Now);
        assert_eq!(send_due(None, Some(t), ms(t, 40)), Due::Now);
    }

    #[test]
    fn the_client_list_keeps_management_order_and_a_reshown_window_goes_last() {
        // W12: _NET_CLIENT_LIST is mutter's management order, not stacking
        let mut l = ClientList::new();
        assert!(l.is_empty());
        l.shown(10);
        l.shown(20);
        l.shown(30);
        assert_eq!(l.as_slice(), &[10, 20, 30]);
        // showing one already managed changes nothing
        l.shown(20);
        assert_eq!(l.as_slice(), &[10, 20, 30]);
        // hiding removes it; a re-show manages it afresh at the end
        assert!(l.gone(20));
        assert!(!l.gone(20), "already gone");
        assert_eq!(l.as_slice(), &[10, 30]);
        l.shown(20);
        assert_eq!(l.as_slice(), &[10, 30, 20]);
        assert!(l.contains(30));
        assert!(!l.contains(40));
    }

    /// Applies `restack_plan`'s operations to a whole X stack.
    fn restacked(stack: &[Xid], ops: &[(Xid, Stack)]) -> Vec<Xid> {
        let mut s = stack.to_vec();
        for &(w, to) in ops {
            s.retain(|&v| v != w);
            match to {
                Stack::Above(below) => {
                    let i = s.iter().position(|&v| v == below).unwrap();
                    s.insert(i + 1, w);
                }
                Stack::Below(above) => {
                    let i = s.iter().position(|&v| v == above).unwrap();
                    s.insert(i, w);
                }
            }
        }
        s
    }

    #[test]
    fn x_restacks_to_the_desktops_order() {
        let (a, b, c, d) = (1, 2, 3, 4);
        assert!(restack_plan(&[a, b, c], &[a, b, c]).is_empty(), "agrees");
        assert!(
            restack_plan(&[a, b, c], &[90, a, 91, b, c, 92]).is_empty(),
            "other windows in between don't matter"
        );
        // the client raised a: one restack puts it back
        let ops = restack_plan(&[a, b, c], &[b, c, a]);
        assert_eq!(ops.len(), 1);
        assert_eq!(restacked(&[b, c, a], &ops), vec![a, b, c]);
        // reversed: n-1 restacks
        let ops = restack_plan(&[a, b, c, d], &[d, c, b, a]);
        assert_eq!(ops.len(), 3);
        assert_eq!(restacked(&[d, c, b, a], &ops), vec![a, b, c, d]);
        // windows in only one list are left out; duplicates count once
        let ops = restack_plan(&[a, 77, b, b, c], &[c, 88, b, a]);
        let x = restacked(&[c, 88, b, a], &ops);
        let ours: Vec<Xid> = x.into_iter().filter(|v| [a, b, c].contains(v)).collect();
        assert_eq!(ours, vec![a, b, c]);
        assert!(restack_plan(&[a], &[a]).is_empty());
        assert!(restack_plan(&[], &[a, b]).is_empty());
    }

    #[test]
    fn every_order_restacks_to_the_desktops() {
        // all permutations of 4 windows, with others interleaved
        let ws = [1, 2, 3, 4];
        let mut perms = vec![vec![]];
        for _ in 0..ws.len() {
            perms = perms
                .into_iter()
                .flat_map(|p: Vec<Xid>| {
                    ws.iter()
                        .filter(|w| !p.contains(w))
                        .map(|w| {
                            let mut q = p.clone();
                            q.push(*w);
                            q
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
        }
        for desk in &perms {
            for x in &perms {
                let stack: Vec<Xid> = x.iter().flat_map(|w| [100 + w, *w]).collect();
                let ops = restack_plan(desk, &stack);
                let got: Vec<Xid> = restacked(&stack, &ops)
                    .into_iter()
                    .filter(|v| ws.contains(v))
                    .collect();
                assert_eq!(&got, desk, "x {x:?}");
                assert!(ops.len() < ws.len());
                // one restack per window out of the longest run in order
                let pos: Vec<usize> = desk
                    .iter()
                    .map(|w| x.iter().position(|u| u == w).unwrap())
                    .collect();
                let longest = (0..1u32 << ws.len())
                    .filter(|m| {
                        let p: Vec<usize> = (0..ws.len())
                            .filter(|i| m & (1 << i) != 0)
                            .map(|i| pos[i])
                            .collect();
                        p.windows(2).all(|q| q[0] < q[1])
                    })
                    .map(|m| m.count_ones() as usize)
                    .max()
                    .unwrap();
                assert_eq!(ops.len(), ws.len() - longest, "x {x:?} desk {desk:?}");
                if desk == x {
                    assert!(ops.is_empty());
                }
            }
        }
    }

    #[test]
    fn restacks_are_told_from_moves() {
        let before = ((10, 20), 100, 50, Some(7));
        assert!(
            restack_event(before, ((10, 20), 100, 50, 7)),
            "XRaiseWindow with the same sibling below"
        );
        assert!(
            restack_event(before, ((10, 20), 100, 50, 9)),
            "a new sibling below"
        );
        assert!(!restack_event(before, ((11, 20), 100, 50, 7)), "a move");
        assert!(!restack_event(before, ((10, 20), 101, 50, 7)), "a resize");
        assert!(
            restack_event(before, ((11, 20), 100, 50, 9)),
            "a move and a restack"
        );
        assert!(
            restack_event(((10, 20), 100, 50, None), ((10, 20), 100, 50, 7)),
            "first seen"
        );
        assert!(!restack_event(
            ((10, 20), 100, 50, None),
            ((0, 0), 100, 50, 7)
        ));
    }

    #[test]
    fn only_a_raise_over_the_desktops_order_is_a_request() {
        let (a, b, c) = (1, 2, 3);
        let desk = [a, b, c];
        assert!(raised_over_desktop(a, &desk, &[b, c, a]), "XRaiseWindow");
        assert!(raised_over_desktop(a, &desk, &[b, 9, a, c]), "over b");
        assert!(!raised_over_desktop(c, &desk, &[a, b, c]), "on top already");
        assert!(
            !raised_over_desktop(c, &desk, &[c, a, b]),
            "a lower is no request"
        );
        assert!(!raised_over_desktop(b, &desk, &[a, b, c]), "unchanged");
        assert!(
            !raised_over_desktop(7, &desk, &[a, b, c, 7]),
            "not on the desktop yet"
        );
        assert!(!raised_over_desktop(a, &desk, &[b, c]), "not in X");
    }

    #[test]
    fn only_a_lower_below_the_desktops_order_is_a_request() {
        let (a, b, c) = (1, 2, 3);
        let desk = [a, b, c];
        assert!(lowered_below_desktop(c, &desk, &[c, a, b]), "XLowerWindow");
        assert!(lowered_below_desktop(b, &desk, &[b, a, c]), "below a");
        assert!(
            !lowered_below_desktop(a, &desk, &[a, b, c]),
            "on the bottom already"
        );
        assert!(
            !lowered_below_desktop(c, &desk, &[a, c, b]),
            "below b only: a stays below it"
        );
        assert!(!lowered_below_desktop(b, &desk, &[a, b, c]), "unchanged");
        assert!(
            !lowered_below_desktop(7, &desk, &[7, a, b, c]),
            "not on the desktop yet"
        );
        assert!(!lowered_below_desktop(c, &desk, &[a, b]), "not in X");
    }

    #[test]
    fn a_restack_counts_only_at_the_top_or_bottom_of_the_shown_windows() {
        let (a, b, c) = (1, 2, 3);
        let desk = [a, b, c];
        assert!(at_desktop_top(c, &desk, &[a, b, c]));
        assert!(!at_desktop_top(c, &desk, &[c, a, b]));
        assert!(at_desktop_top(b, &desk, &[a, c, b]));
        assert!(at_desktop_bottom(a, &desk, &[a, b, c]));
        assert!(at_desktop_bottom(c, &desk, &[c, a, b]));
        assert!(!at_desktop_bottom(c, &desk, &[a, c, b]));
        // another window above the topmost on the X screen does not count
        assert!(at_desktop_top(c, &desk, &[99, a, b, c]));
        assert!(at_desktop_bottom(a, &desk, &[a, b, c, 99]));
        // a desktop window not in X is left out
        assert!(at_desktop_top(b, &desk, &[a, b]));
        assert!(at_desktop_bottom(b, &desk, &[b, c]));
        assert!(!at_desktop_top(7, &desk, &[a, b, c]));
    }

    #[test]
    fn keep_above_is_told_on_change_only() {
        let mut l = Layers::new();
        l.set(1, false, None);
        assert!(l.changes().is_empty(), "untold means not above");
        l.set(1, true, None);
        assert_eq!(l.changes(), vec![(1, true)]);
        assert!(l.changes().is_empty());
        l.set(1, true, None);
        assert!(l.changes().is_empty(), "the same again");
        l.set(1, false, None);
        assert_eq!(l.changes(), vec![(1, false)]);
    }

    #[test]
    fn a_child_of_an_above_window_is_above_too() {
        let (top, dialog, sub) = (1, 2, 3);
        let mut l = Layers::new();
        l.set(top, true, None);
        l.set(dialog, false, Some(top));
        l.set(sub, false, Some(dialog));
        assert_eq!(l.changes(), vec![(top, true), (dialog, true), (sub, true)]);
        assert!(l.above(sub), "through the chain");
        l.set(top, false, None);
        assert_eq!(
            l.changes(),
            vec![(top, false), (dialog, false), (sub, false)]
        );
        // a child above of its own stays so
        l.set(top, true, None);
        l.set(dialog, true, Some(top));
        let _ = l.changes();
        l.set(top, false, None);
        assert_eq!(l.changes(), vec![(top, false)]);
        assert!(l.above(sub), "its own parent still is");
        // the parent goes: the inheritance with it
        l.set(dialog, false, Some(top));
        l.set(top, true, None);
        let _ = l.changes();
        l.forget(top);
        assert_eq!(l.changes(), vec![(dialog, false), (sub, false)]);
    }

    #[test]
    fn transient_cycles_end() {
        let mut l = Layers::new();
        l.set(1, false, Some(2));
        l.set(2, false, Some(1));
        l.set(3, false, Some(3));
        assert!(!l.above(1) && !l.above(2) && !l.above(3));
        assert!(l.changes().is_empty());
    }

    #[test]
    fn keep_above_is_told_again_when_the_extension_comes_back() {
        let mut l = Layers::new();
        l.set(1, true, None);
        l.set(2, false, None);
        let _ = l.changes();
        l.retell();
        assert!(!l.told_above(1), "untold until the next changes");
        assert_eq!(l.changes(), vec![(1, true)], "not-above needs no telling");
        assert!(l.told_above(1));
        assert!(l.changes().is_empty(), "told once");
        // a window told above whose client removed it while the desktop side
        // was away (the desktop kept it above): told "not above" then
        l.set(3, true, None);
        let _ = l.changes();
        l.set(3, false, None);
        l.retell();
        assert_eq!(l.changes(), vec![(1, true), (3, false)]);
        assert!(l.changes().is_empty());
        // gone in between: nothing
        l.retell();
        l.forget(1);
        assert!(l.changes().is_empty());
    }

    #[test]
    fn keep_below_is_told_on_change_and_again_when_the_extension_comes_back() {
        let mut b = Below::new();
        b.set(2, false);
        b.set(1, true);
        assert!(b.below(1) && !b.below(2));
        assert_eq!(b.changes(), vec![(1, true)], "untold means not below");
        assert!(b.told_below(1) && !b.told_below(2));
        assert!(b.changes().is_empty(), "told once");
        b.retell();
        assert!(!b.told_below(1), "untold until the next changes");
        assert_eq!(
            b.changes(),
            vec![(1, true)],
            "a retell repeats the window's wish"
        );
        // a window told below whose client removed it while the desktop side
        // was away (the desktop kept it below): told "not below" then
        b.set(1, false);
        b.retell();
        assert_eq!(b.changes(), vec![(1, false)]);
        assert!(b.changes().is_empty());
        // a lost telling (NoSuchWindow) is told again, and a gone window is forgotten
        b.set(3, true);
        assert_eq!(b.changes(), vec![(3, true)]);
        b.forget_told(3);
        assert_eq!(b.changes(), vec![(3, true)]);
        b.forget(3);
        assert!(b.changes().is_empty());
    }

    #[test]
    fn attention_asked_for_again_is_told_again() {
        // mutter decides at every request (meta_window_set_demands_attention
        // sets its flag only for a covered window): a refusal in full view,
        // then one once covered, are both told
        let mut a = Attention::new();
        a.ask(1);
        assert_eq!(a.hint(1, true), Some(true), "the first refusal");
        assert_eq!(a.hint(1, true), None, "a hint alone: on change only");
        a.ask(1);
        assert_eq!(a.hint(1, true), Some(true), "refused again: told again");
        assert_eq!(a.hint(1, true), None, "the ask is used up");
        // an ask while the window has the keyboard (no attention) tells
        // nothing, and is not kept for later
        a.ask(1);
        assert_eq!(a.hint(1, false), Some(false));
        a.ask(1);
        assert_eq!(a.hint(1, false), None);
        assert_eq!(a.hint(1, true), Some(true));
        assert_eq!(a.hint(1, true), None);
        // forgotten with the window
        a.ask(2);
        a.forget(2);
        assert_eq!(a.hint(2, true), Some(true));
        assert_eq!(a.hint(2, true), None);
    }

    #[test]
    fn attention_is_told_on_change_and_again_after_a_comeback() {
        let mut a = Attention::new();
        assert_eq!(a.hint(1, false), None, "untold means none");
        assert_eq!(a.hint(1, true), Some(true));
        assert_eq!(a.hint(1, true), None);
        assert_eq!(a.hint(2, true), Some(true));
        assert_eq!(a.retell(), vec![1, 2]);
        assert_eq!(a.hint(1, false), Some(false));
        assert_eq!(a.retell(), vec![2]);
        a.forget(2);
        assert!(a.retell().is_empty());
        assert_eq!(a.hint(2, true), Some(true), "forgotten: told afresh");
    }

    /// One of each event, for the reach table.
    fn one_of_each() -> Vec<Event> {
        vec![
            Event::Available {
                version: 1,
                features: vec!["move-resize".into()],
            },
            Event::Unavailable,
            Event::Applied {
                xid: XID,
                show: 1,
                requested: R0,
                applied: R0,
                wire: 7,
            },
            Event::Failed {
                xid: XID,
                show: 1,
                method: "SetAbove",
                error: "NoSuchWindow".into(),
                answered: true,
            },
            Event::Maximized { xid: XID, show: 1 },
            Event::Changed {
                xid: XID,
                show: 1,
                rect: R0,
                monitor: 0,
                workspace: 0,
                flags: st::ABOVE,
                serial: 3,
                wire: 8,
            },
            Event::Restacked(vec![(XID, 1)], 9),
            Event::Stacking(vec![(XID, 1)], 9),
            Event::MonitorsChanged(11),
            Event::MonitorsFailed,
            Event::WindowGone(XID, 1),
            Event::State(Vec::new(), 10),
            Event::Monitors(Vec::new()),
            Event::WorkArea(R0),
        ]
    }

    #[test]
    fn showing_bits_reduce_to_iconic_and_hidden() {
        // minimised: HIDDEN, and not VISIBLE -> Iconic + HIDDEN
        assert_eq!(
            showing(st::MINIMIZED | st::HIDDEN),
            Showing {
                iconic: true,
                hidden: true
            }
        );
        // another workspace: neither HIDDEN nor VISIBLE -> Iconic only
        assert_eq!(
            showing(0),
            Showing {
                iconic: true,
                hidden: false
            }
        );
        // show desktop: HIDDEN, and not VISIBLE -> Iconic + HIDDEN
        assert_eq!(
            showing(st::HIDDEN),
            Showing {
                iconic: true,
                hidden: true
            }
        );
        // shown on its own, active workspace -> Normal, no HIDDEN
        assert_eq!(
            showing(st::VISIBLE),
            Showing {
                iconic: false,
                hidden: false
            }
        );
    }

    #[test]
    fn maximize_axes_are_meta_maximize_flags() {
        // E10: Meta.MaximizeFlags HORIZONTAL 1, VERTICAL 2, BOTH 3
        assert_eq!(maximize_axes(false, false), 0);
        assert_eq!(maximize_axes(true, false), 1);
        assert_eq!(maximize_axes(false, true), 2);
        assert_eq!(maximize_axes(true, true), 3);
        // and the state bits are their own, apart from MAXIMIZED and STICKY
        assert_eq!(st::MAX_HORZ, 256);
        assert_eq!(st::MAX_VERT, 512);
        assert_eq!(st::MAX_HORZ | st::MAX_VERT, 768);
        assert_eq!(st::MAXIMIZED, 4);
    }

    #[test]
    fn window_state_syncs_whether_or_not_the_layout_fits() {
        // winstate audit C1: an X screen smaller than the monitors (Xvfb
        // after a monitor is plugged in), or a scaled desktop with HiDPI
        // off, keeps the geometry sync off; keep-above and attention need
        // no coordinates and still go both ways
        let unfit = Reach::new(true, false);
        assert_eq!(
            unfit,
            Reach {
                state: true,
                geometry: false
            }
        );
        let full = Reach::new(true, true);
        assert_eq!(
            full,
            Reach {
                state: true,
                geometry: true
            }
        );
        // no extension (or the lock screen): nothing, even if the layout fits
        assert_eq!(Reach::new(false, true), Reach::default());
        assert_eq!(Reach::new(false, false), Reach::default());
        let both = Parts {
            state: true,
            geometry: true,
        };
        for e in one_of_each() {
            let (u, f, none) = (unfit.takes(&e), full.takes(&e), Reach::default().takes(&e));
            match e {
                // the desktop's Always on Top (state) and its move (geometry);
                // the snapshot: the first report of a window the desktop had
                // not reported (state) and a resync (geometry)
                Event::Changed { .. } | Event::State(..) => {
                    assert_eq!(
                        u,
                        Parts {
                            state: true,
                            geometry: false
                        },
                        "{e:?}"
                    );
                    assert_eq!(f, both, "{e:?}");
                    assert_eq!(
                        none,
                        Parts {
                            state: false,
                            geometry: false
                        }
                    );
                }
                // X positions are not the desktop's: nothing to apply
                Event::Applied { .. } => {
                    assert_eq!(
                        u,
                        Parts {
                            state: false,
                            geometry: false
                        },
                        "{e:?}"
                    );
                    assert_eq!(
                        f,
                        Parts {
                            state: false,
                            geometry: true
                        },
                        "{e:?}"
                    );
                }
                // the reach's own inputs, and what is handled on its own
                // terms (the client lists' order does not need the layout)
                _ => assert!(u == both && f == both && none == both, "{e:?}"),
            }
        }
    }

    #[test]
    fn the_desktops_first_report_comes_once_per_shown_window() {
        let mut s = StateStamps::new();
        assert!(
            !s.seen(XID),
            "shown, not reported yet: the next is the first"
        );
        assert!(s.take(XID, 10));
        assert!(s.seen(XID));
        // the extension went and came (the lock screen): it numbers afresh,
        // but its first report of a window it already had is no first report
        // of the window (the user's own change, often)
        s.reset();
        assert!(s.seen(XID), "still reported since shown");
        assert!(s.take(XID, 3), "the new extension's numbering");
        // a window shown while it was away: its first report is still to come
        assert!(!s.seen(XID + 1));
        // hidden and shown again: the next report is a first one
        s.forget(XID);
        assert!(!s.seen(XID));
        s.reset();
        assert!(!s.seen(XID));
        assert!(s.take(XID, 4));
        assert!(s.seen(XID));
    }

    #[test]
    fn a_window_shown_while_the_extension_was_away_is_first_reported_by_the_snapshot() {
        // the lock screen: XID was shown before it, XID + 1 while the
        // extension was away; the extension that comes back reports both
        // when it is enabled, before the bridge is its caller, so neither
        // report reaches the bridge, and the GetState asked for at the
        // return lists both
        let mut s = StateStamps::new();
        assert!(s.take(XID, 10));
        s.reset();
        assert!(
            s.snapshot(XID + 1, 2, 40),
            "the desktop's first report of the window"
        );
        assert!(s.seen(XID + 1));
        assert!(
            s.take(XID + 1, 41),
            "its next Changed (the user's Always on Top) is a report, not a first one"
        );
        assert!(!s.snapshot(XID + 1, 3, 42), "a first report comes once");
        // a window reported already is left to its Changed: the snapshot is
        // not taken, and a Changed older than it still is
        assert!(!s.snapshot(XID, 1, 40));
        assert!(s.take(XID, 39));
        // a Changed older than a snapshot that was the first report is stale
        // (the snapshot says what the desktop had then)
        assert!(s.snapshot(XID + 2, 4, 50));
        assert!(!s.take(XID + 2, 49));
        assert!(s.take(XID + 2, 51));
        // hidden and shown again: a first report is to come again
        s.forget(XID + 1);
        assert!(s.snapshot(XID + 1, 5, 60));
    }

    #[test]
    fn a_window_the_extension_has_not_reported_keeps_its_first_changed() {
        // GetState lists a window with serial 0: its tag has just arrived,
        // or the desktop has not shown it yet, and the extension's first
        // Changed of it is still to come (to this caller, which asked):
        // that Changed, newer than the snapshot, is the first report (the
        // C2 guard), not a change
        let mut s = StateStamps::new();
        assert!(!s.snapshot(XID, 0, 40), "no report of the window yet");
        assert!(!s.seen(XID), "its first report is still to come");
        assert!(s.take(XID, 41));
        assert!(s.seen(XID));
        // the same at a return of the extension, for a window shown while
        // it was away whose tag arrives as the snapshot is made
        s.reset();
        assert!(!s.snapshot(XID + 1, 0, 70));
        assert!(!s.seen(XID + 1));
        assert!(s.snapshot(XID + 1, 6, 72), "reported to nobody before");
    }

    #[test]
    fn state_reports_are_ordered_among_themselves() {
        let mut s = StateStamps::new();
        assert!(!s.seen(XID));
        assert!(s.take(XID, 10), "the first report");
        assert!(s.seen(XID));
        assert!(!s.take(XID, 10), "a repeat");
        assert!(!s.take(XID, 9), "an older one (a signal overtaken)");
        assert!(s.take(XID, 11));
        assert!(s.take(XID + 1, 5), "per window");
        // the extension's message serial wraps
        for stamp in [0x6000_0000, 0xc000_0000, u32::MAX] {
            assert!(s.take(XID, stamp), "{stamp:#x}");
        }
        assert!(s.take(XID, 2), "after the wrap");
        assert!(!s.take(XID, u32::MAX - 1), "before the wrap");
        // a MoveResize reply carries no state: geometry's stamps (which only
        // advance while the layout fits) never make a state report stale
        let mut g = Geometry::new();
        g.track(XID + 2, R0);
        assert_eq!(g.resync(XID + 2, R0, 0, 40), None);
        assert!(
            s.take(XID + 2, 30),
            "older than geometry's newest, still state's newest"
        );
        // gone, or a new extension (it numbers afresh)
        s.forget(XID);
        assert!(s.take(XID, 1));
        s.reset();
        assert!(s.take(XID + 1, 1) && s.take(XID + 2, 1));
    }
}

#[cfg(all(test, feature = "gnome"))]
mod bus_tests {
    use super::bus::*;
    use super::*;

    #[test]
    fn signals_and_replies_decode_for_our_display_only() {
        let ours = tag(2, 0x400001, 7);
        let theirs = tag(3, 0x400001, 7);
        assert_eq!(
            changed_event(
                2,
                (ours.clone(), (1, 2, 3, 4), 1, ALL_WORKSPACES, st::USER, 9),
                44
            ),
            Some(Event::Changed {
                xid: 0x400001,
                show: 7,
                rect: Rect::new(1, 2, 3, 4),
                monitor: 1,
                workspace: ALL_WORKSPACES,
                flags: st::USER,
                serial: 9,
                wire: 44,
            })
        );
        assert_eq!(
            changed_event(2, (theirs.clone(), (1, 2, 3, 4), 0, 0, 0, 9), 45),
            None
        );
        assert_eq!(
            restacked_event(
                2,
                vec![
                    ours,
                    theirs,
                    "junk".into(),
                    tag(2, 5, 8),
                    "xwlbridge:2:0x6".into()
                ],
                46
            ),
            Event::Restacked(vec![(0x400001, 7), (5, 8)], 46)
        );
        assert_eq!(
            monitors_event(vec![(
                0,
                (0, 0, 1920, 1080),
                (0, 32, 1920, 1048),
                1.0,
                true
            )]),
            Event::Monitors(vec![MonitorInfo {
                index: 0,
                rect: Rect::new(0, 0, 1920, 1080),
                work_area: Rect::new(0, 32, 1920, 1048),
                scale: 1.0,
                primary: true
            }])
        );
    }
}

/// The client against a stand-in extension served by GDBus (gjs), with the
/// extension's interface and encodings, on a private bus (skipped where
/// there is no dbus-daemon or gjs).
#[cfg(all(test, feature = "gnome"))]
mod live_tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    use super::bus::*;
    use super::*;
    use crate::util::testbus::{self, TestBus};

    const DISPLAY: u32 = 5;
    /// The show of the stand-in's window (its tag's third field).
    const SHOW: Show = 3;
    const WAIT: Duration = Duration::from_secs(5);

    /// The stand-in: the window `xwlbridge:5:0x400001:3` (show `SHOW`) is the caller's;
    /// MoveResize with CLAMP keeps x >= 0. `org.xwlbridge.Test` at
    /// /org/xwlbridge/Test: `Calls() -> as` (what it was asked), `Emit()`
    /// (a set of signals to the last caller of Version).
    const FAKE: &str = r#"
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import System from 'system';

const [address, version, features, squat, monitors] = System.programArgs;
// GetWorkspaces' reply carries the show-desktop flag from an extension with
// 'showing-desktop' (E9); an E7 one has the shorter reply
const SHOWING = (features || '').split(',').includes('showing-desktop');
const WORKSPACES = SHOWING ? '(ia(s(iiii)a(iiii))b)' : '(ia(s(iiii)a(iiii)))';
const IFACE = `<node><interface name="org.xwlbridge.Windows1">
 <method name="Version"><arg type="u" direction="out"/></method>
 <method name="Features"><arg type="as" direction="out"/></method>
 <method name="MoveResize"><arg type="s" direction="in"/><arg type="i" direction="in"/>
  <arg type="i" direction="in"/><arg type="i" direction="in"/><arg type="i" direction="in"/>
  <arg type="u" direction="in"/><arg type="(iiii)" name="applied" direction="out"/></method>
 <method name="SetInitialPosition"><arg type="s" direction="in"/><arg type="i" direction="in"/>
  <arg type="i" direction="in"/></method>
 <method name="SetInitialPositionUnconstrained"><arg type="s" direction="in"/><arg type="i" direction="in"/>
  <arg type="i" direction="in"/></method>
 <method name="SetInitialState"><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/></method>
 <method name="SetMaximized"><arg type="s" direction="in"/><arg type="u" direction="in"/><arg type="b" direction="in"/></method>
 <method name="SetNoFocus"><arg type="s" direction="in"/><arg type="b" direction="in"/></method>
 <method name="SetShowDesktopHides"><arg type="s" direction="in"/><arg type="b" direction="in"/></method>
 <method name="Activate"><arg type="s" direction="in"/><arg type="u" direction="in"/></method>
 <method name="Focus"><arg type="s" direction="in"/><arg type="u" direction="in"/></method>
 <method name="Raise"><arg type="s" direction="in"/></method>
 <method name="SetAbove"><arg type="s" direction="in"/><arg type="b" direction="in"/></method>
 <method name="SetSkipTaskbar"><arg type="s" direction="in"/><arg type="b" direction="in"/></method>
 <method name="SetDemandsAttention"><arg type="s" direction="in"/><arg type="b" direction="in"/></method>
 <method name="Stick"><arg type="s" direction="in"/><arg type="b" direction="in"/></method>
 <method name="SetWorkspace"><arg type="s" direction="in"/><arg type="i" direction="in"/></method>
 <method name="Minimize"><arg type="s" direction="in"/><arg type="b" direction="in"/></method>
 <method name="GetState"><arg type="a(sa{sv})" direction="out"/></method>
 <method name="GetMonitors"><arg type="a(i(iiii)(iiii)db)" direction="out"/></method>
 <method name="GetWorkspaces"><arg type="${WORKSPACES}" direction="out"/></method>
 <method name="ShowDesktop"><arg type="b" direction="in"/><arg type="u" direction="in"/></method>
 <signal name="Changed"><arg type="s"/><arg type="(iiii)"/><arg type="i"/><arg type="i"/>
  <arg type="u"/><arg type="u"/></signal>
 <signal name="Restacked"><arg type="as"/></signal>
 <signal name="Stacking"><arg type="as"/></signal>
 <signal name="MonitorsChanged"/>
 <signal name="WorkspaceSwitched"/>
 <signal name="WindowGone"><arg type="s"/></signal>
</interface></node>`;
const TEST = `<node><interface name="org.xwlbridge.Test">
 <method name="Calls"><arg type="as" direction="out"/></method>
 <method name="Emit"/>
 <method name="EmitSwitch"/>
 <method name="EmitWorkspaces"/>
</interface></node>`;
const MINE = 'xwlbridge:5:0x400001:3';
const calls = [];
let subscriber = null;
const conn = Gio.DBusConnection.new_for_address_sync(address,
    Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
    null, null);
const mine = (tag, inv) => {
    if (tag === MINE)
        return true;
    inv.return_dbus_error('org.xwlbridge.Windows1.Error.NoSuchWindow', `no window ${tag} of the calling process`);
    return false;
};
const plain = name => function (args, inv) {
    calls.push([name, ...args].join(' '));
    if (mine(args[0], inv))
        inv.return_value(null);
};
const windows = {
    VersionAsync(_, inv) {
        subscriber = inv.get_sender();
        inv.return_value(new GLib.Variant('(u)', [Number(version)]));
    },
    FeaturesAsync(_, inv) {
        inv.return_value(new GLib.Variant('(as)', [features ? features.split(',') : []]));
    },
    MoveResizeAsync([tag, x, y, w, h, flags], inv) {
        calls.push(`MoveResize ${tag} ${x},${y} ${w}x${h} ${flags}`);
        if (!mine(tag, inv))
            return;
        if (flags & 1)
            x = Math.max(0, x);
        inv.return_value(new GLib.Variant('((iiii))', [[x, y, w, h]]));
    },
    SetInitialPositionAsync([tag, x, y], inv) {
        calls.push(`SetInitialPosition ${tag} ${x},${y}`);
        if (mine(tag, inv))
            inv.return_value(null);
    },
    SetInitialPositionUnconstrainedAsync([tag, x, y], inv) {
        calls.push(`SetInitialPositionUnconstrained ${tag} ${x},${y}`);
        if (mine(tag, inv))
            inv.return_value(null);
    },
    SetInitialStateAsync([tag, state], inv) {
        const b = v => v instanceof GLib.Variant ? v.get_boolean() : v;
        const u = v => v instanceof GLib.Variant ? v.get_uint32() : v;
        let text = `${b(state.above)},${b(state.attention)}`;
        if (state.type !== undefined)
            text += `,type=${u(state.type)}`;
        if (state.skip_taskbar !== undefined)
            text += `,skip=${b(state.skip_taskbar)}`;
        if (state.user_time !== undefined)
            text += `,user_time=${u(state.user_time)}`;
        if (state.no_input !== undefined)
            text += `,no_input=${b(state.no_input)}`;
        if (state.restore_rect !== undefined) {
            const [x, y, w, h] = state.restore_rect.deep_unpack();
            text += `,restore=${x},${y} ${w}x${h}`;
        }
        if (state.minimized !== undefined)
            text += `,minimized=${b(state.minimized)}`;
        if (state.maximize_axes !== undefined)
            text += `,maximize_axes=${u(state.maximize_axes)}`;
        calls.push(`SetInitialState ${tag} ${text}`);
        if (mine(tag, inv))
            inv.return_value(null);
    },
    SetMaximizedAsync([tag, axes, on], inv) {
        calls.push(`SetMaximized ${tag} ${axes} ${on}`);
        if (mine(tag, inv))
            inv.return_value(null);
    },
    SetNoFocusAsync([tag, on], inv) {
        calls.push(`SetNoFocus ${tag} ${on}`);
        if (mine(tag, inv))
            inv.return_value(null);
    },
    SetShowDesktopHidesAsync([tag, hides], inv) {
        calls.push(`SetShowDesktopHides ${tag} ${hides}`);
        if (mine(tag, inv))
            inv.return_value(null);
    },
    ActivateAsync: plain('Activate'),
    FocusAsync: plain('Focus'),
    RaiseAsync: plain('Raise'),
    SetAboveAsync: plain('SetAbove'),
    SetSkipTaskbarAsync: plain('SetSkipTaskbar'),
    SetDemandsAttentionAsync: plain('SetDemandsAttention'),
    StickAsync: plain('Stick'),
    SetWorkspaceAsync: plain('SetWorkspace'),
    MinimizeAsync: plain('Minimize'),
    GetStateAsync(_, inv) {
        const v = (t, x) => new GLib.Variant(t, x);
        inv.return_value(new GLib.Variant('(a(sa{sv}))', [[
            ['xwlbridge:6:0x400001:3', {rect: v('(iiii)', [0, 0, 10, 10])}],
            [MINE, {rect: v('(iiii)', [10, 20, 300, 200]), monitor: v('i', 1), workspace: v('i', -1),
                flags: v('u', 32), serial: v('u', 7), shown: v('b', true), stack: v('u', 1),
                minimized: v('b', false)}],
            ['xwlbridge:5:0x400002:4', {monitor: v('i', 0)}],
        ]]));
    },
    GetWorkspacesAsync(_, inv) {
        const list = [
            ['First', [0, 32, 1280, 688], [[0, 32, 1280, 688]]],
            ['Ünïcode', [0, 0, 2304, 800], [[0, 0, 1280, 800], [1280, 0, 1024, 800]]],
        ];
        inv.return_value(new GLib.Variant(`(${WORKSPACES})`, [SHOWING ? [1, list, true] : [1, list]]));
    },
    ShowDesktopAsync([on, timestamp], inv) {
        calls.push(`ShowDesktop ${on} ${timestamp}`);
        inv.return_value(null);
    },
    GetMonitorsAsync(_, inv) {
        if (monitors === 'fail') {
            inv.return_dbus_error('org.xwlbridge.Windows1.Error.Failed', 'no monitor layout');
            return;
        }
        inv.return_value(new GLib.Variant('(a(i(iiii)(iiii)db))', [[
            [0, [0, 0, 1920, 1080], [0, 32, 1920, 1048], 1.0, true],
            [1, [1920, 0, 2560, 1440], [1920, 0, 2560, 1440], 2.0, false],
        ]]));
    },
};
const test = {
    CallsAsync(_, inv) {
        inv.return_value(new GLib.Variant('(as)', [calls]));
    },
    EmitSwitchAsync(_, inv) {
        conn.emit_signal(subscriber, '/org/xwlbridge/Windows', 'org.xwlbridge.Windows1',
            'WorkspaceSwitched', null);
        inv.return_value(null);
    },
    EmitWorkspacesAsync(_, inv) {
        conn.emit_signal(subscriber, '/org/xwlbridge/Windows', 'org.xwlbridge.Windows1',
            'WorkspacesChanged', null);
        inv.return_value(null);
    },
    EmitAsync(_, inv) {
        const e = (name, sig, vals) => conn.emit_signal(subscriber, '/org/xwlbridge/Windows',
            'org.xwlbridge.Windows1', name, sig ? new GLib.Variant(sig, vals) : null);
        e('Changed', '(s(iiii)iiuu)', ['xwlbridge:6:0x400001:3', [1, 1, 1, 1], 0, 0, 0, 102]);
        e('Changed', '(s(iiii)iiuu)', [MINE, [50, 60, 300, 200], 1, -1, 1, 103]);
        e('Restacked', '(as)', [['xwlbridge:5:0x1:1', 'xwlbridge:6:0x2:2', 'xwlbridge:5:0x3:3']]);
        e('Stacking', '(as)', [['xwlbridge:5:0x3:3', 'xwlbridge:6:0x4:4', 'xwlbridge:5:0x1:1']]);
        e('MonitorsChanged', null, null);
        e('WindowGone', '(s)', [MINE]);
        inv.return_value(null);
    },
};
Gio.DBusExportedObject.wrapJSObject(IFACE, windows).export(conn, '/org/xwlbridge/Windows');
Gio.DBusExportedObject.wrapJSObject(TEST, test).export(conn, '/org/xwlbridge/Test');
// the extension runs in gnome-shell: the bridge accepts only the owner of org.gnome.Shell
// ("squat": a process that took the name but is not gnome-shell)
const own = () => Gio.bus_own_name_on_connection(conn, 'org.xwlbridge.Windows', Gio.BusNameOwnerFlags.NONE,
    () => print('OWNED'), null);
if (squat === 'squat')
    own();
else
    Gio.bus_own_name_on_connection(conn, 'org.gnome.Shell', Gio.BusNameOwnerFlags.NONE, own, null);
new GLib.MainLoop(null, false).run();
"#;

    /// The private bus (`util::testbus`, on which nothing is activated) and
    /// the stand-in's script.
    struct Bus {
        address: String,
        dir: std::path::PathBuf,
        _bus: TestBus,
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn private_bus() -> Option<Bus> {
        Command::new("gjs").arg("--version").output().ok()?;
        // one directory (and bus socket) per bus: tests run in parallel
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("xwlbridge-winsync-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(dir.join("fake.js"), FAKE).ok()?;
        let bus = testbus::bus()?;
        Some(Bus {
            address: bus.address.clone(),
            dir,
            _bus: bus,
        })
    }

    /// The stand-in, once it owns the name.
    struct Fake(Child);

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn serve(bus: &Bus, version: u32, features: &str) -> Fake {
        serve_as(bus, version, features, "shell")
    }

    /// `who`: "shell" (it is gnome-shell's connection) or "squat" (not).
    fn serve_as(bus: &Bus, version: u32, features: &str, who: &str) -> Fake {
        serve_with(bus, version, features, who, "ok")
    }

    /// `monitors`: "ok", or "fail" (GetMonitors answers with an error).
    fn serve_with(bus: &Bus, version: u32, features: &str, who: &str, monitors: &str) -> Fake {
        let mut child = Command::new("gjs")
            .arg("-m")
            .arg(bus.dir.join("fake.js"))
            .args([
                bus.address.as_str(),
                &version.to_string(),
                features,
                who,
                monitors,
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("gjs");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "OWNED", "the stand-in did not start");
        Fake(child)
    }

    fn connect(bus: &Bus) -> zbus::blocking::Connection {
        zbus::blocking::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .build()
            .unwrap()
    }

    fn test_call(conn: &zbus::blocking::Connection, method: &str) -> zbus::Message {
        conn.call_method(
            Some(BUS_NAME),
            "/org/xwlbridge/Test",
            Some("org.xwlbridge.Test"),
            method,
            &(),
        )
        .unwrap()
    }

    /// The next event that `want` accepts, within `WAIT` (others are kept
    /// in `seen`).
    fn wait_for(c: &Client, seen: &mut Vec<Event>, want: impl Fn(&Event) -> bool) -> Option<Event> {
        let end = Instant::now() + WAIT;
        while Instant::now() < end {
            for e in c.events() {
                if want(&e) {
                    return Some(e);
                }
                seen.push(e);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    /// Every event within `d`.
    fn settle(c: &Client, d: Duration) -> Vec<Event> {
        std::thread::sleep(d);
        c.events().collect()
    }

    /// `e` with its order stamp 0 (stamps are the bus's serials).
    fn unstamped(e: Event) -> Event {
        match e {
            Event::Applied {
                xid,
                show,
                requested,
                applied,
                ..
            } => Event::Applied {
                xid,
                show,
                requested,
                applied,
                wire: 0,
            },
            Event::Changed {
                xid,
                show,
                rect,
                monitor,
                workspace,
                flags,
                serial,
                ..
            } => Event::Changed {
                xid,
                show,
                rect,
                monitor,
                workspace,
                flags,
                serial,
                wire: 0,
            },
            Event::Restacked(o, _) => Event::Restacked(o, 0),
            Event::Stacking(o, _) => Event::Stacking(o, 0),
            Event::State(s, _) => Event::State(s, 0),
            Event::MonitorsChanged(_) => Event::MonitorsChanged(0),
            e => e,
        }
    }

    #[test]
    fn a_failing_get_monitors_says_that_no_answer_comes() {
        let Some(bus) = private_bus() else {
            eprintln!("no dbus-daemon or gjs: skipped");
            return;
        };
        let c = Client::spawn_at(DISPLAY, Some(bus.address.clone())).unwrap();
        let mut seen = Vec::new();
        let _ext = serve_with(&bus, 1, "move-resize,monitors", "shell", "fail");
        assert!(
            wait_for(&c, &mut seen, |e| matches!(e, Event::Available { .. })).is_some(),
            "{seen:?}"
        );
        // the bridge asks once at a time: without this event it would wait
        // for the answer for good (and never ask again)
        c.send(Request::GetMonitors, 0);
        let e = wait_for(&c, &mut seen, |e| {
            matches!(e, Event::MonitorsFailed | Event::Monitors(_))
        });
        assert_eq!(e, Some(Event::MonitorsFailed), "{seen:?}");
        // and once more (the bridge's retry): the same
        c.send(Request::GetMonitors, 0);
        let e = wait_for(&c, &mut seen, |e| {
            matches!(e, Event::MonitorsFailed | Event::Monitors(_))
        });
        assert_eq!(e, Some(Event::MonitorsFailed), "{seen:?}");
    }

    #[test]
    fn workspaces_changed_asks_for_the_workspaces_and_reads_them() {
        let Some(bus) = private_bus() else {
            eprintln!("no dbus-daemon or gjs: skipped");
            return;
        };
        let c = Client::spawn_at(DISPLAY, Some(bus.address.clone())).unwrap();
        let mut seen = Vec::new();
        let _ext = serve(&bus, 1, "move-resize,workspaces");
        assert!(
            wait_for(&c, &mut seen, |e| matches!(e, Event::Available { .. })).is_some(),
            "{seen:?}"
        );
        // a WorkspaceSwitched says mutter has now published
        // _NET_CURRENT_DESKTOP (it leaves it unset until the first switch)
        let test = connect(&bus);
        test_call(&test, "EmitSwitch");
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::WorkspaceSwitched));
        assert_eq!(e, Some(Event::WorkspaceSwitched), "{seen:?}");
        // a WorkspacesChanged tells the bridge to ask; GetWorkspaces' reply
        // carries the active index, and each workspace's name and work areas
        test_call(&test, "EmitWorkspaces");
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::WorkspacesChanged(_)));
        assert!(matches!(e, Some(Event::WorkspacesChanged(_))), "{seen:?}");
        c.send(Request::GetWorkspaces, 0);
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Workspaces(_)));
        let Some(Event::Workspaces(ws)) = e else {
            panic!("{e:?}")
        };
        assert_eq!(ws.active, 1);
        assert_eq!(ws.list.len(), 2);
        assert_eq!(ws.list[0].name, "First");
        assert_eq!(ws.list[0].area, Rect::new(0, 32, 1280, 688));
        assert_eq!(ws.list[0].monitors, [Rect::new(0, 32, 1280, 688)]);
        assert_eq!(ws.list[1].name, "Ünïcode");
        assert_eq!(
            ws.list[1].monitors,
            [Rect::new(0, 0, 1280, 800), Rect::new(1280, 0, 1024, 800)]
        );
        // an E7 extension (no showing-desktop) has no show-desktop flag
        assert_eq!(ws.showing_desktop, None);
    }

    /// E9: with `showing-desktop`, `GetWorkspaces`' reply also carries the
    /// active workspace's show-desktop flag, and a `ShowDesktop` goes out as
    /// (flag, 0): the desktop takes its current time, as mutter does for
    /// the X message.
    #[test]
    fn workspaces_carry_the_show_desktop_flag_and_show_desktop_goes_out() {
        let Some(bus) = private_bus() else {
            eprintln!("no dbus-daemon or gjs: skipped");
            return;
        };
        let c = Client::spawn_at(DISPLAY, Some(bus.address.clone())).unwrap();
        let mut seen = Vec::new();
        let _ext = serve(&bus, 1, "move-resize,workspaces,showing-desktop");
        assert!(
            wait_for(&c, &mut seen, |e| matches!(e, Event::Available { .. })).is_some(),
            "{seen:?}"
        );
        c.send(Request::GetWorkspaces, 0);
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Workspaces(_)));
        let Some(Event::Workspaces(ws)) = e else {
            panic!("{e:?} {seen:?}")
        };
        assert_eq!(ws.showing_desktop, Some(true));
        assert_eq!((ws.active, ws.list.len()), (1, 2));
        assert_eq!(ws.list[1].name, "Ünïcode");
        c.send(Request::ShowDesktop { on: true }, 0);
        c.send(Request::ShowDesktop { on: false }, 0);
        let test = connect(&bus);
        let end = Instant::now() + WAIT;
        let mut calls: Vec<String> = Vec::new();
        while Instant::now() < end && calls.len() < 2 {
            calls = test_call(&test, "Calls").body().deserialize().unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(calls, ["ShowDesktop true 0", "ShowDesktop false 0"]);
    }

    #[test]
    fn negotiates_calls_and_receives_from_the_extension() {
        let Some(bus) = private_bus() else {
            eprintln!("no dbus-daemon or gjs: skipped");
            return;
        };
        let c = Client::spawn_at(DISPLAY, Some(bus.address.clone())).unwrap();
        let mut seen = Vec::new();
        let mine = 0x400001;

        // no extension: unavailable, and a MoveResize still gets its answer
        assert!(settle(&c, Duration::from_millis(300)).is_empty());
        assert!(!c.available());
        let rect = Rect::new(-5, 10, 100, 100);
        c.send(
            Request::MoveResize {
                xid: mine,
                rect,
                flags: mr::CLAMP,
            },
            SHOW,
        );
        c.send(Request::Raise { xid: mine }, SHOW); // dropped
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Failed { .. }));
        assert!(
            matches!(
                e,
                Some(Event::Failed {
                    xid: 0x400001,
                    method: "MoveResize",
                    ..
                })
            ),
            "{e:?}"
        );

        // the extension appears: negotiated
        let ext = serve(&bus, 1, "move-resize,state");
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Available { .. }));
        assert_eq!(
            e,
            Some(Event::Available {
                version: 1,
                features: vec!["move-resize".into(), "state".into()]
            })
        );
        assert!(c.available());

        // calls
        c.send(
            Request::MoveResize {
                xid: mine,
                rect,
                flags: mr::CLAMP,
            },
            SHOW,
        );
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Applied { .. }));
        assert_eq!(
            e.map(unstamped),
            Some(Event::Applied {
                xid: mine,
                show: SHOW,
                requested: rect,
                applied: Rect::new(0, 10, 100, 100),
                wire: 0,
            }),
            "the (iiii) reply"
        );
        c.send(Request::Raise { xid: 0x400002 }, SHOW);
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Failed { .. }));
        assert!(
            matches!(&e, Some(Event::Failed { xid: 0x400002, show: SHOW, method: "Raise", error, answered: true }) if error.contains("NoSuchWindow")),
            "{e:?}"
        );
        for r in [
            Request::SetInitialPosition {
                xid: mine,
                x: 40,
                y: -30,
            },
            Request::SetInitialState {
                xid: mine,
                workspace: None,
                above: true,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            },
            // E2: only what is set is on the wire, as keys of the same a{sv}
            Request::SetInitialState {
                xid: mine,
                workspace: None,
                above: false,
                attention: false,
                type_: 1,
                skip_taskbar: Some(true),
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            },
            // E3: the map-focus keys, absent when not asked
            Request::SetInitialState {
                xid: mine,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: Some(0),
                no_input: Some(false),
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            },
            // V26: the restore rectangle and the pre-map minimise, gated by
            // their features and absent when not asked
            Request::SetInitialState {
                xid: mine,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: Some(Rect::new(200, 150, 400, 300)),
                minimized: Some(true),
                maximize_axes: None,
            },
            Request::SetNoFocus {
                xid: mine,
                on: true,
            },
            Request::SetShowDesktopHides {
                xid: mine,
                hides: true,
            },
            Request::SetSkipTaskbar {
                xid: mine,
                on: true,
            },
            Request::Activate {
                xid: mine,
                timestamp: 1234,
            },
            Request::SetAbove {
                xid: mine,
                on: true,
            },
            Request::SetDemandsAttention {
                xid: mine,
                on: false,
            },
            Request::Stick {
                xid: mine,
                on: true,
            },
            Request::SetWorkspace {
                xid: mine,
                index: 2,
            },
            Request::Minimize {
                xid: mine,
                on: true,
            },
            Request::GetState,
        ] {
            let show = r.xid().map_or(0, |_| SHOW);
            c.send(r, show);
        }
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::State(..)));
        assert_eq!(
            e.map(unstamped),
            Some(Event::State(
                vec![WindowState {
                    xid: mine,
                    show: SHOW,
                    rect: Rect::new(10, 20, 300, 200),
                    monitor: 1,
                    workspace: ALL_WORKSPACES,
                    flags: st::FOCUSED,
                    serial: 7,
                    shown: true,
                }],
                0
            )),
            "only display 5's windows, and only with a rectangle"
        );
        c.send(Request::GetMonitors, 0);
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Monitors(_)));
        let Some(Event::Monitors(m)) = e else {
            panic!("{e:?}")
        };
        assert_eq!(m.len(), 2);
        assert_eq!(m[1].rect, Rect::new(1920, 0, 2560, 1440));
        assert_eq!(m[1].scale, 2.0);
        assert!(m[0].primary && !m[1].primary);
        assert_eq!(m[0].work_area, Rect::new(0, 32, 1920, 1048));
        assert!(seen.is_empty(), "nothing else came: {seen:?}");
        let test = connect(&bus);
        let calls: Vec<String> = test_call(&test, "Calls").body().deserialize().unwrap();
        let t = tag(DISPLAY, mine, SHOW);
        assert_eq!(
            calls,
            vec![
                format!("MoveResize {t} -5,10 100x100 1"),
                format!("Raise {}", tag(DISPLAY, 0x400002, SHOW)),
                format!("SetInitialPosition {t} 40,-30"),
                format!("SetInitialState {t} true,false"),
                format!("SetInitialState {t} false,false,type=1,skip=true"),
                format!("SetInitialState {t} false,false,user_time=0,no_input=false"),
                format!("SetInitialState {t} false,false,restore=200,150 400x300,minimized=true"),
                format!("SetNoFocus {t} true"),
                format!("SetShowDesktopHides {t} true"),
                format!("SetSkipTaskbar {t} true"),
                format!("Activate {t} 1234"),
                format!("SetAbove {t} true"),
                format!("SetDemandsAttention {t} false"),
                format!("Stick {t} true"),
                format!("SetWorkspace {t} 2"),
                format!("Minimize {t} true"),
            ],
            "the tags and arguments on the wire"
        );

        // signals: a spoofer's (dropped), then the extension's
        test.emit_signal(
            None::<&str>,
            PATH,
            IFACE,
            "Changed",
            &(t.clone(), (9, 9, 9, 9), 0, 0, st::USER, 999u32),
        )
        .unwrap();
        test.emit_signal(None::<&str>, PATH, IFACE, "WindowGone", &(t.clone(),))
            .unwrap();
        test_call(&test, "Emit");
        let got = settle(&c, Duration::from_millis(500));
        let stamps: Vec<u32> = got
            .iter()
            .filter_map(|e| match e {
                Event::Changed { wire, .. }
                | Event::Restacked(_, wire)
                | Event::Stacking(_, wire)
                | Event::MonitorsChanged(wire) => Some(*wire),
                _ => None,
            })
            .collect();
        assert!(
            stamps.len() == 4 && stamps.windows(2).all(|w| serial_newer(w[1], w[0])),
            "stamps in the extension's order: {stamps:?}"
        );
        assert_eq!(
            got.into_iter().map(unstamped).collect::<Vec<_>>(),
            vec![
                Event::Changed {
                    xid: mine,
                    show: SHOW,
                    rect: Rect::new(50, 60, 300, 200),
                    monitor: 1,
                    workspace: ALL_WORKSPACES,
                    flags: st::USER,
                    serial: 103,
                    wire: 0,
                },
                Event::Restacked(vec![(1, 1), (3, 3)], 0),
                Event::Stacking(vec![(3, 3), (1, 1)], 0),
                Event::MonitorsChanged(0),
                Event::WindowGone(mine, SHOW),
            ],
            "only the extension's, only ours, in order"
        );

        // the extension goes away
        drop(ext);
        let e = wait_for(&c, &mut seen, |e| *e == Event::Unavailable);
        assert_eq!(e, Some(Event::Unavailable));
        assert!(!c.available());

        // incompatible ones come and go: still unavailable
        for (version, features) in [(0, "move-resize"), (1, ""), (1, "state")] {
            let other = serve(&bus, version, features);
            let got = settle(&c, Duration::from_millis(400));
            assert!(
                !got.iter().any(|e| matches!(e, Event::Available { .. })),
                "version {version} features {features:?}: {got:?}"
            );
            assert!(!c.available());
            drop(other);
            std::thread::sleep(Duration::from_millis(100));
        }

        // a compatible one that is not gnome-shell (the name is free while
        // the screen is locked): refused
        let squatter = serve_as(&bus, 1, "move-resize", "squat");
        let got = settle(&c, Duration::from_millis(400));
        assert!(
            !got.iter().any(|e| matches!(e, Event::Available { .. })),
            "a squatter: {got:?}"
        );
        assert!(!c.available());
        drop(squatter);
        std::thread::sleep(Duration::from_millis(100));

        // a compatible one again: available again
        let _ext = serve(&bus, 2, "move-resize");
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Available { .. }));
        assert!(
            matches!(e, Some(Event::Available { version: 2, .. })),
            "{e:?}"
        );
        assert!(c.available());
    }

    #[test]
    fn maximize_axes_go_on_the_wire_each_axis_and_before_map() {
        // E10: SetMaximized(tag, axes, on) carries Meta.MaximizeFlags, and
        // SetInitialState's maximize_axes is a uint key; both are additive
        // (the interface name stays org.xwlbridge.Windows1)
        let Some(bus) = private_bus() else {
            eprintln!("no dbus-daemon or gjs: skipped");
            return;
        };
        let c = Client::spawn_at(DISPLAY, Some(bus.address.clone())).unwrap();
        let mut seen = Vec::new();
        let mine = 0x400001;
        // no extension: a SetMaximized still gets its answer (each ends in
        // one Maximized or Failed: the bridge counts them for E10's
        // first-frame fence)
        assert!(settle(&c, Duration::from_millis(300)).is_empty());
        c.send(
            Request::SetMaximized {
                xid: mine,
                axes: 2,
                on: true,
            },
            SHOW,
        );
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Failed { .. }));
        assert!(
            matches!(
                e,
                Some(Event::Failed {
                    xid: 0x400001,
                    method: "SetMaximized",
                    answered: true,
                    ..
                })
            ),
            "{e:?}"
        );
        let ext = serve(&bus, 1, "move-resize,state,maximize-axes");
        let e = wait_for(&c, &mut seen, |e| matches!(e, Event::Available { .. }));
        assert!(
            matches!(
                e,
                Some(Event::Available { ref features, .. })
                    if features.iter().any(|f| f == "maximize-axes")
            ),
            "{e:?}"
        );
        for (axes, on) in [(1, true), (2, false), (3, true)] {
            c.send(
                Request::SetMaximized {
                    xid: mine,
                    axes,
                    on,
                },
                SHOW,
            );
        }
        c.send(
            Request::SetInitialState {
                xid: mine,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: Some(2),
                workspace: None,
            },
            SHOW,
        );
        let answers = settle(&c, Duration::from_millis(300));
        assert_eq!(
            answers
                .iter()
                .filter(|e| **e
                    == Event::Maximized {
                        xid: mine,
                        show: SHOW
                    })
                .count(),
            3,
            "each SetMaximized is answered: {answers:?}"
        );
        let test = connect(&bus);
        let calls: Vec<String> = test_call(&test, "Calls").body().deserialize().unwrap();
        let t = tag(DISPLAY, mine, SHOW);
        assert_eq!(
            calls,
            vec![
                format!("SetMaximized {t} 1 true"),
                format!("SetMaximized {t} 2 false"),
                format!("SetMaximized {t} 3 true"),
                format!("SetInitialState {t} false,false,maximize_axes=2"),
            ],
            "the axes and the initial key on the wire"
        );
        drop(ext);
    }
}

/// The client against the real extension in a real GNOME Shell: this test is
/// a Wayland client with one tagged toplevel (the extension serves only the
/// windows of the calling process), and drives the extension through
/// `bus::Client`, feeding what comes back into `Geometry`. Needs
/// gnome-shell with xwlbridge-windows@xwlbridge enabled on this session bus
/// and WAYLAND_DISPLAY (the headless-shell scripts in contrib/gnome-shell/tests
/// start such a session in a container): `cargo test --features gnome,xvfb
/// e2e -- --ignored`.
#[cfg(all(test, feature = "gnome"))]
mod e2e_tests {
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};

    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
    };
    use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
    use wayland_protocols::xdg::toplevel_tag::v1::client::xdg_toplevel_tag_manager_v1;

    use super::bus::*;
    use super::*;

    const DISPLAY: u32 = 77;
    const XID: Xid = 0x2a00001;
    /// The show the test's toplevel is tagged with.
    const SHOW: Show = 1;
    const WAIT: Duration = Duration::from_secs(10);

    #[derive(Default)]
    struct Wl {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        wm_base: Option<xdg_wm_base::XdgWmBase>,
        tags: Option<xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1>,
        configured: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for Wl {
        fn event(
            s: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name, interface, ..
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" => s.compositor = Some(registry.bind(name, 4, qh, ())),
                    "wl_shm" => s.shm = Some(registry.bind(name, 1, qh, ())),
                    "xdg_wm_base" => s.wm_base = Some(registry.bind(name, 1, qh, ())),
                    "xdg_toplevel_tag_manager_v1" => s.tags = Some(registry.bind(name, 1, qh, ())),
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Wl {
        fn event(
            _: &mut Self,
            base: &xdg_wm_base::XdgWmBase,
            event: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = event {
                base.pong(serial);
            }
        }
    }

    impl Dispatch<xdg_surface::XdgSurface, ()> for Wl {
        fn event(
            s: &mut Self,
            xs: &xdg_surface::XdgSurface,
            event: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                xs.ack_configure(serial);
                s.configured = true;
            }
        }
    }

    delegate_noop!(Wl: ignore wl_compositor::WlCompositor);
    delegate_noop!(Wl: ignore wl_surface::WlSurface);
    delegate_noop!(Wl: ignore wl_shm::WlShm);
    delegate_noop!(Wl: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(Wl: ignore wl_buffer::WlBuffer);
    delegate_noop!(Wl: ignore xdg_toplevel::XdgToplevel);
    delegate_noop!(Wl: ignore xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1);

    /// Answers the compositor while waiting for the client's next event
    /// that `want` accepts.
    fn wait(
        q: &mut EventQueue<Wl>,
        wl: &mut Wl,
        c: &Client,
        mut want: impl FnMut(&Event) -> bool,
    ) -> Event {
        let end = Instant::now() + WAIT;
        let mut seen = Vec::new();
        while Instant::now() < end {
            q.roundtrip(wl).unwrap();
            for e in c.events() {
                if want(&e) {
                    return e;
                }
                seen.push(e);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out; other events: {seen:?}")
    }

    #[test]
    #[ignore = "needs gnome-shell with xwlbridge-windows@xwlbridge on this session"]
    #[allow(clippy::disallowed_methods)] // a short title, a tag and one surface of a test client
    fn the_real_extension_moves_clamps_and_reports_our_window() {
        let conn = Connection::connect_to_env().expect("WAYLAND_DISPLAY");
        let mut q = conn.new_event_queue();
        let qh = q.handle();
        let mut wl = Wl::default();
        conn.display().get_registry(&qh, ());
        q.roundtrip(&mut wl).unwrap();
        let tags = wl.tags.clone().expect("xdg_toplevel_tag_manager_v1");
        let surface = wl.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xs = wl
            .wm_base
            .as_ref()
            .unwrap()
            .get_xdg_surface(&surface, &qh, ());
        let top = xs.get_toplevel(&qh, ());
        tags.set_toplevel_tag(&top, tag(DISPLAY, XID, SHOW));
        top.set_title("winsync e2e".into());
        surface.commit();
        while !wl.configured {
            q.blocking_dispatch(&mut wl).unwrap();
        }
        let (w, h) = (200, 150);
        let size = (w * h * 4) as usize;
        let fd = unsafe {
            let fd = libc::memfd_create(c"winsync-e2e".as_ptr(), libc::MFD_CLOEXEC);
            assert!(fd >= 0);
            assert_eq!(libc::ftruncate(fd, size as libc::off_t), 0);
            OwnedFd::from_raw_fd(fd)
        };
        let pool = wl
            .shm
            .as_ref()
            .unwrap()
            .create_pool(fd.as_fd(), size as i32, &qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        q.roundtrip(&mut wl).unwrap();

        let c = Client::spawn(DISPLAY).unwrap();
        let e = wait(&mut q, &mut wl, &c, |e| {
            matches!(e, Event::Available { .. })
        });
        eprintln!("e2e: {e:?}");
        // the window as the desktop has it, once shown
        let state = loop {
            c.send(Request::GetState, 0);
            let Event::State(s, swire) =
                wait(&mut q, &mut wl, &c, |e| matches!(e, Event::State(..)))
            else {
                unreachable!()
            };
            if let Some(ws) = s.into_iter().find(|ws| ws.xid == XID && ws.shown) {
                break (ws, swire);
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let (state, swire) = state;
        eprintln!("e2e: shown as {state:?}");
        assert_eq!((state.rect.w, state.rect.h), (w, h));
        c.send(Request::GetMonitors, 0);
        let Event::Monitors(monitors) =
            wait(&mut q, &mut wl, &c, |e| matches!(e, Event::Monitors(_)))
        else {
            unreachable!()
        };
        eprintln!("e2e: monitors {monitors:?}");
        let mon = monitors
            .iter()
            .find(|m| m.index == state.monitor)
            .expect("its monitor");
        let wa = mon.work_area;

        // the decision logic on the real replies: X pushes the window past
        // the left edge of the work area; the desktop clamps; X goes back
        let mut g = Geometry::new();
        g.track(XID, state.rect);
        assert_eq!(g.resync(XID, state.rect, state.flags, swire), None);
        let past = Rect::new(wa.x - 50, wa.y + 40, w, h);
        let t = Instant::now();
        assert_eq!(g.x_configured(XID, past, 1, t), None);
        let m = g.frame(XID).expect("a move to send");
        c.send(
            Request::MoveResize {
                xid: XID,
                rect: m.rect,
                flags: m.flags,
            },
            SHOW,
        );
        let Event::Applied {
            applied,
            requested,
            wire: awire,
            ..
        } = wait(&mut q, &mut wl, &c, |e| matches!(e, Event::Applied { .. }))
        else {
            unreachable!()
        };
        eprintln!("e2e: asked {past:?}, applied {applied:?}");
        assert_eq!(
            applied,
            Rect::new(wa.x, wa.y + 40, w, h),
            "clamped to the work area"
        );
        assert_eq!(
            g.applied(XID, requested, applied, Some(awire)),
            Some(applied),
            "X goes back"
        );
        g.x_sent(XID, applied, 2);
        // the desktop's report of it is an echo
        let Event::Changed {
            rect, flags, wire, ..
        } = wait(
            &mut q,
            &mut wl,
            &c,
            |e| matches!(e, Event::Changed { xid: XID, rect, .. } if *rect == applied),
        )
        else {
            unreachable!()
        };
        assert_eq!(g.changed(XID, rect, flags, wire, Instant::now()), None);
        assert_eq!(g.frame(XID), None, "converged after one round trip");

        // state requests come back as state bits
        c.send(Request::SetAbove { xid: XID, on: true }, SHOW);
        wait(
            &mut q,
            &mut wl,
            &c,
            |e| matches!(e, Event::Changed { xid: XID, flags, .. } if flags & st::ABOVE != 0),
        );
        // a window that is not ours (no such tag in this process)
        c.send(Request::Raise { xid: XID + 1 }, SHOW);
        let e = wait(&mut q, &mut wl, &c, |e| matches!(e, Event::Failed { .. }));
        assert!(
            matches!(&e, Event::Failed { xid, error, .. } if *xid == XID + 1 && error.contains("NoSuchWindow")),
            "{e:?}"
        );
        // and gone
        top.destroy();
        xs.destroy();
        surface.destroy();
        let e = wait(&mut q, &mut wl, &c, |e| matches!(e, Event::WindowGone(..)));
        assert_eq!(e, Event::WindowGone(XID, SHOW));
    }
}
