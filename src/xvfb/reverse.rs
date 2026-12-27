//! `-showwindows`: X windows on the engine display shown natively on the
//! desktop ("reverse Xwayland", backlog #22; experimental, off by default).
//! `-reverseinput` uses only this module's master device (below), for a
//! desktop-side proxy (tools/x11-a11y-proxy) that types and clicks into the
//! display's windows through it; it shows no windows.
//!
//! Two layouts:
//! - per window (default): each managed top-level X window is a Wayland
//!   `xdg_toplevel`, each override-redirect window (menu, tooltip, combo
//!   list) an `xdg_popup` on the shown window of the same client;
//! - `-showscreen`: the whole X screen is one `xdg_toplevel`, its windows
//!   composited in stacking order over a plain background (like a rootful X
//!   server without a window manager), with a minimal click-to-focus.
//!
//! - Contents: the agent already redirects every top-level window offscreen
//!   (Composite, manually). Per shown window this names its pixmap, watches it
//!   with DAMAGE, and reads it with MIT-SHM GetImage straight into a memfd
//!   that is also the `wl_shm` pool (two buffers). Commits follow the
//!   compositor's frame callbacks, so a fast client costs at most one copy per
//!   compositor frame.
//! - Window state: title from `_NET_WM_NAME`/`WM_NAME`, app id from `WM_CLASS`,
//!   `WM_TRANSIENT_FOR` as the toplevel's parent (a child's first frame waits
//!   for its parent's), `WM_HINTS` initial iconic state as a minimised
//!   toplevel, the compositor's close as `WM_DELETE_WINDOW`, and the
//!   compositor's size as the X window's size.
//! - Input: the desktop's pointer and keyboard on a shown window are injected
//!   with XTest on a separate XInput2 master device ("xwlbridge-reverse"), so
//!   they reach that window and nothing else: the agent ignores raw events
//!   from that master instead of forwarding them to the desktop, and the core
//!   (desktop) pointer is held by the agent's grab, so it can't reach a shown
//!   window. The window's owner gets that master as its ClientPointer, so its
//!   pointer grabs, warps and queries follow the desktop's pointer, and its
//!   own XTest goes to the reverse master's focus (an on-screen keyboard on
//!   the engine types into the X window that has that keyboard, inside X; the
//!   keyboard is given ICCCM-style, see `focus_x`); when the desktop's
//!   keyboard leaves our windows, the X focus is cleared too, so X clients
//!   see FocusOut as on Xwayland while a Wayland window is active. The X
//!   cursor of that master is the desktop's cursor over shown windows.
//!   Mouse-look: when the cursor is blank and the client warps the pointer or
//!   holds a pointer grab (SDL2's relative mode), the desktop's pointer is
//!   locked (pointer-constraints) and its relative motion is injected as
//!   Xwayland emulates warps: as relative XTest motion (the unaccelerated
//!   deltas) on the stock engines, through the seat's
//!   xwayland-relative-pointer on `-engine xwayland` (`seatroute`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime};

use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_display, wl_keyboard, wl_output, wl_pointer, wl_region, wl_seat, wl_shm,
    wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface, wl_touch,
};
use wayland_client::{Connection as WlConnection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibitor_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::presentation_time::client::{wp_presentation, wp_presentation_feedback};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2, zwp_tablet_pad_group_v2, zwp_tablet_pad_ring_v2,
    zwp_tablet_pad_strip_v2, zwp_tablet_pad_v2, zwp_tablet_seat_v2, zwp_tablet_tool_v2,
    zwp_tablet_v2,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1};
use wayland_protocols::xdg::dialog::v1::client::{xdg_dialog_v1, xdg_wm_dialog_v1};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols::xdg::toplevel_tag::v1::client::xdg_toplevel_tag_manager_v1;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::render::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ButtonPressEvent, CONFIGURE_NOTIFY_EVENT, ClientMessageEvent, ConfigureNotifyEvent,
    ConfigureWindowAux, ConnectionExt as _, DestroyNotifyEvent, EventMask, GetPropertyReply,
    MapState, PropMode, QueryPointerReply, ReparentNotifyEvent, SELECTION_NOTIFY_EVENT,
    SelectionNotifyEvent, SelectionRequestEvent, StackMode, UnmapNotifyEvent, Window, WindowClass,
};
use x11rb::protocol::{Event, composite, damage, shape as xshape, shm, xtest};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use commithold::CommitHold;
use limits::Limits;

use super::activation::{self, Do, Facts, Kbd, Request as ActRequest};
use super::decor;
use super::decor_settings;
use super::grabpolicy;
use super::gtkshell::{
    self,
    gtk_shell::{gtk_shell1, gtk_surface1},
};
use super::identity;
use super::screenmove::ScreenMoves;
use super::selfdrag;
use super::settings;
use super::shape;
use super::text;
use super::tray::tokens as tray_tokens;
use super::winsync::{self, Due, Rect, Request};
use super::wmstate;
use super::{AnyError, Auth};
use crate::bridge::input::{BUTTON_PRESS, BUTTON_RELEASE, KEY_PRESS, KEY_RELEASE, MOTION_NOTIFY};
use crate::util::wire;

// Parts of this module that most changes touch, in files of their own:
// the X pointer while the desktop's is on none of our windows,
mod away;
// the X client's requests to the window manager (ClientMessage),
mod clientmsg;
// (a client-side-decorated window's geometry and `_GTK_EDGE_CONSTRAINTS`)
mod csd;
// when a shown toplevel acks the compositor's configure,
mod configack;
// the desktop's keys for an X client's grab of the core keyboard (dmenu, rofi),
pub(super) mod coreroute;
// when a shown window's content may commit after a configure,
mod commithold;
mod framesync;
// X cursor images as the desktop's cursor at S,
mod cursorimg;
// the icon of an X app's drag, which the desktop's pointer goes through,
mod dragicon;
// a generated .desktop entry written before its window maps (V36),
mod early;
// the file I/O of the generated entries, on a writer thread (v_entryio),
mod entryio;
// what clients ask of the window manager (RECORD's facts),
mod facts;
// an X client's confining pointer grab on the desktop's pointer,
mod confine;
// a framed window's header and drop shadow, their buffers and their paints,
mod frame;
// the header's controls, press to release,
mod headerpress;
// keyboard grabs by mutter's policy (the rules, _XWAYLAND_MAY_GRAB_KEYBOARD),
mod grabs;
// a client's grab that the X server ends by itself,
mod grabend;
// the desktop's keyboard and pointer on shown windows, the desktop's keymap and
// keyboard state (layout group, locks) on the reverse keyboards (the keymap
// also the agent's, under -reverseinput),
mod kbdstate;
mod keyboard;
pub(super) mod keymap;
// the desktop's keyboard state for clients that asked for it too early,
mod latekbd;
// a shown toplevel's size limits, and the commit they go with,
mod limits;
// a shown surface across a live change of S,
mod livescale;
mod ping;
// the desktop's first word on where a window is, with the pointer on it,
mod placed;
mod pointer;
// the window manager's state written at a map, before the show (v_firstframe),
mod manage;
// the X server's time of each of the desktop's presses,
mod presses;
// the shown windows' X properties (PropertyNotify),
mod propnotify;
// GNOME's key repeat rate and delay on the reverse keyboards,
mod repeat;
// the compositor's globals,
mod registry;
// -engine xwayland: the desktop's pointer through the wlhost seat (D1-pointer),
mod seatroute;
// the rules of mutter's that the shown windows' surfaces keep,
mod surfaces;
// what `_NET_WM_STATE` says of the states that come with a size, and when,
mod told;
// the sync counters of the X windows the bridge does not show (S8),
mod unshown;
// a client's warp of the reverse pointer, from the RECORD facts,
mod warps;
// and the waits on a Wayland queue that another thread's reads also fill.
mod wlwait;
// Tests of the wiring: this module's state on a real X server and a fake mutter.
#[cfg(test)]
mod testbed;

/// The master device the desktop's input on shown windows (or a proxy's)
/// goes through.
pub const MASTER_NAME: &str = "xwlbridge-reverse";

/// Largest side of a shown window, and the most bytes its two buffers may
/// take: anything bigger is not shown (one client must not be able to break
/// the compositor connection every shown window shares; review F3).
const MAX_SIDE: u16 = 16384;
const MAX_POOL: usize = 1 << 30;

/// Scroll distance (surface pixels) of one emulated wheel click for smooth
/// (touchpad, continuous) scrolling: Xwayland's step.
const SCROLL_STEP: f64 = 10.0;

/// The plain background of `-showscreen` (no desktop picture: that would
/// show the desktop inside itself).
const SCREEN_BG: render::Color = render::Color {
    red: 0x3030,
    green: 0x3434,
    blue: 0x3838,
    alpha: 0xffff,
};

/// `-showscreen`'s toplevel: its title and app id.
fn screen_title(display: u32) -> String {
    format!("X display :{display} (xwlbridge)")
}
const SCREEN_APP_ID: &str = "xwlbridge-screen";

/// The resource base of the reverse thread's X connection (0: none yet). Its
/// XTest is on the reverse master, whose buttons and keys are its own, so
/// the RECORD thread must not count it among the core devices' holders.
static CONNECTION_BASE: AtomicU32 = AtomicU32::new(0);

/// Whether the reverse thread was started (it lives for the process).
static SPAWNED: AtomicBool = AtomicBool::new(false);

/// Whether the desktop holds a button down in a window of a desktop driver's
/// own (`State::seems_driver`). The reverse thread says so before the press
/// goes to the X server, and takes it back as the last button comes up; the
/// agent asks (`Agent::driver_let_go`).
pub(super) static DRIVER_PRESSED: LazyLock<Arc<AtomicBool>> = LazyLock::new(Arc::default);

/// Whether `xid_base` is the reverse thread's X connection.
pub fn is_reverse_client(xid_base: u32) -> bool {
    xid_base != 0 && CONNECTION_BASE.load(Ordering::Relaxed) == xid_base
}

/// The X server dropped the client with `xid_base`: if it was the reverse
/// thread's, its slot goes to the next client, which must count again.
pub fn forget_client(xid_base: u32) {
    let _ = CONNECTION_BASE.compare_exchange(xid_base, 0, Ordering::Relaxed, Ordering::Relaxed);
}

/// Whether `w` is a window of one of the bridge's own X connections, which
/// the reverse thread never gives the reverse master as an X client's: its
/// own (`own_base`), whose ClientPointer is the reverse master already, and
/// the running agent's, whose input is the core devices' (its core focus
/// requests keep the core keyboard on its own focus window, and its XTest and
/// pointer queries are the core pointer's). The window's owner says so: the
/// resource base of the connection that created it, as the agent published
/// its own ([`super::is_agent_client`]), not what the window looks like. An
/// agent restarted while this thread runs creates its windows (its clipboard
/// window is a top-level that is not override-redirect) in front of it, and
/// adopting it put the reverse keyboard's focus on the agent's focus window
/// at every round of its housekeeping: shown windows got no keys.
pub(super) fn bridge_window(w: Window, resource_mask: u32, own_base: u32) -> bool {
    let base = w & !resource_mask;
    base == own_base || super::is_agent_client(base)
}

/// The reverse master's devices: input from these must not go to the desktop.
#[derive(Clone, Debug)]
pub struct Devices {
    pub pointer: u16,
    pub keyboard: u16,
    /// How many buttons the reverse pointer's XTest slave reports: stock
    /// Xvfb, Xvnc and Xwayland have 10 (as GNOME 50.1's own Xwayland does),
    /// and XTest refuses a button above that count. XTest checks the slave
    /// attached to the reverse master, so that is the count read here (the
    /// master's own class, then 10, is the fallback). The built-in engine's
    /// core mapping reports 20; the reverse path never runs there, since
    /// `find_master` needs XInput.
    pub buttons: u8,
}

impl Devices {
    /// Whether an XI2 event from `deviceid` is the reverse direction's own.
    pub fn owns(&self, deviceid: u16) -> bool {
        deviceid == self.pointer || deviceid == self.keyboard
    }
}

/// Creates (or finds, if it is there already) the reverse master device. The
/// connection must have announced XI 2.
pub fn create_master(conn: &RustConnection) -> Result<Devices, AnyError> {
    if let Some(d) = find_master(conn)? {
        return Ok(d);
    }
    let name = MASTER_NAME.as_bytes().to_vec();
    conn.xinput_xi_change_hierarchy(&[xinput::HierarchyChange {
        len: add_master_len(name.len()),
        data: xinput::HierarchyChangeData::AddMaster(xinput::HierarchyChangeDataAddMaster {
            send_core: true,
            enable: true,
            name,
        }),
    }])?
    .check()?;
    find_master(conn)?.ok_or_else(|| "the reverse master device didn't appear".into())
}

/// XIChangeHierarchy's AddMaster length in 4-byte units: the 4-byte change
/// header, name_len + send_core + enable, and the name padded to 4.
fn add_master_len(name_len: usize) -> u16 {
    (4 + 4 + name_len).div_ceil(4) as u16
}

/// The largest rectangle with `src`'s aspect inside `dst` (integer pixels,
/// at least 1x1), for the letterboxed presentation.
fn letterbox(src: (i32, i32), dst: (i32, i32)) -> (i32, i32) {
    let (sw, sh) = (src.0.max(1) as i64, src.1.max(1) as i64);
    let (dw, dh) = (dst.0.max(1) as i64, dst.1.max(1) as i64);
    if dw * sh <= dh * sw {
        (dw as i32, ((sh * dw + sw / 2) / sw).max(1) as i32)
    } else {
        (((sw * dh + sh / 2) / sh).max(1) as i32, dh as i32)
    }
}

/// Where a logical (viewport-destination) point on an emulated-mode parent
/// surface is in the game's X pixels: the letterbox offset and size are X
/// pixels (divided by S once), so the result is the game's pixel / S plus
/// the monitor's logical origin (the game window sits at the monitor's X
/// origin, and `root_position` puts it back into X).
fn present_game_point(
    surface: (f64, f64),
    origin: (i32, i32),
    game: (i32, i32),
    dest: (i32, i32),
    offset: (i32, i32),
    scale: f64,
) -> (f64, f64) {
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let gx = (surface.0 - f64::from(offset.0) / s) * f64::from(game.0) / f64::from(dest.0.max(1));
    let gy = (surface.1 - f64::from(offset.1) / s) * f64::from(game.1) / f64::from(dest.1.max(1));
    (f64::from(origin.0) / s + gx, f64::from(origin.1) / s + gy)
}

/// [`present_game_point`]'s inverse: where X root point `(x, y)` (the game
/// window at `origin`) is on the emulated-mode parent surface, in logical
/// (viewport-destination) pixels.  The letterbox is X pixels, so the offset
/// and the game's aspect conversion happen in X once, then the result is
/// divided by S.
fn present_surface_point(
    x: f64,
    y: f64,
    origin: (i32, i32),
    game: (i32, i32),
    dest: (i32, i32),
    offset: (i32, i32),
    scale: f64,
) -> (f64, f64) {
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let surf = |p: f64, origin: i32, game: i32, dest: i32, offset: i32| {
        (f64::from(offset)
            + (p - f64::from(origin)) * f64::from(dest.max(1)) / f64::from(game.max(1)))
            / s
    };
    (
        surf(x, origin.0, game.0, dest.0, offset.0),
        surf(y, origin.1, game.1, dest.1, offset.1),
    )
}

/// How long a lock may stay pending before the bridge gives the desktop's
/// pointer back to absolute motion: mutter activates a lock only for the
/// focused window under the pointer.
const PENDING_LOCK_TIMEOUT: Duration = Duration::from_millis(250);
/// How long, at most, the first frame of a window maximised through the
/// extension before it (E10: a pre-map one-axis maximise, or a request before
/// the first frame: `Shown::first_axes`) waits for the compositor's configure
/// with the axes' size, or for the extension's answers to the requests and one
/// Wayland roundtrip after them (`AxesMark`): a compositor or an extension
/// that never answers shows the window as it is (logged once).
const FIRST_AXES_HOLD: Duration = Duration::from_millis(500);

/// The mouse-look emulation's state: no lock (absolute motion), the lock
/// asked for but not yet active (pending), or the compositor's `locked`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Emulation {
    None,
    Pending,
    Active,
}

/// The desktop's relative motion (`zwp_relative_pointer_v1`), in logical
/// units: microseconds, the accelerated and the unaccelerated deltas.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RelMotion {
    utime: u64,
    d: (f64, f64),
    du: (f64, f64),
}

/// Xwayland's warp emulator stops injecting absolute motion from the warp
/// on, whether the pointer lock is still pending or active.
fn emulation_suppresses_absolute(e: Emulation) -> bool {
    e != Emulation::None
}

/// Relative deltas move the X pointer from the first event after the warp:
/// while the lock is pending as well as while it is active.
fn emulation_applies_relative(e: Emulation) -> bool {
    e != Emulation::None
}

fn pending_lock_timed_out(pending: bool, age: Duration) -> bool {
    pending && age >= PENDING_LOCK_TIMEOUT
}

/// Whether a warp-triggered emulation ends after a relative step: the X
/// pointer left the locked window's rectangle and no client confines it
/// there.  (A lock taken for a confining grab keeps its own end rule.)
fn lock_bounds_end(outside: bool, grab: bool, confining: bool) -> bool {
    !grab && outside && !confining
}

fn fit(p: i16, len: u16, max: i32) -> i16 {
    if len as i32 >= max {
        0
    } else {
        (p as i32).clamp(0, max - len as i32) as i16
    }
}

/// P1: the names of the `_NET_WM_WINDOW_TYPE`s of the windows that belong to a
/// main window (an X window manager keeps them above it and hides them with
/// it), in `Atoms::group_types`' order.
const GROUP_TYPES: [&str; 4] = ["UTILITY", "TOOLBAR", "DIALOG", "MENU"];

/// P1: whether a window whose `_NET_WM_WINDOW_TYPE`s are `types` and that
/// `asks` to be modal (`_NET_WM_STATE_MODAL`) belongs to a main window: it is
/// a panel, toolbar, dialog or menu, or it is modal. An untyped window does
/// not (it may be the main window).
fn p1_groups(types: &[u32], group_types: &[u32; GROUP_TYPES.len()], asks: bool) -> bool {
    asks || types.iter().any(|t| group_types.contains(t))
}

/// P1: the main window among a client's toplevels that may be one,
/// `(window, painted, takes the input, area)` each: the one with the input,
/// else the one painted last (the lower in the stack: a dialog is above the
/// window it was opened from), else the largest. Ties go to the lowest id, so
/// the choice is stable.
fn p1_main(candidates: &[(Window, bool, bool, u64)]) -> Option<Window> {
    let key = |c: &&(Window, bool, bool, u64)| (std::cmp::Reverse(c.3), c.0);
    if let Some(c) = candidates.iter().filter(|c| c.2).min_by_key(key) {
        return Some(c.0);
    }
    if let Some(c) = candidates.iter().filter(|c| c.1).min_by_key(key) {
        return Some(c.0);
    }
    candidates.iter().min_by_key(key).map(|c| c.0)
}

/// P2: the most times P2 moves a window back on the X screen before its
/// client is left to have the last word (until the window is shown again).
const P2_MOVES: u8 = 3;

/// P2's one per-axis rule, which `fit` follows for the side that does not
/// fit: where a `size`-long side of a window at `at` on an `axis`-long
/// screen goes so that the window lies on the screen, moving it the least
/// that does; `None` if it already lies on it, or cannot (a side longer
/// than the screen keeps the origin it had, off the screen end, so that a
/// later shrink back can be followed). An axis of `None` never needs a move.
fn p2_axis(at: i32, size: i32, axis: i32) -> Option<i32> {
    if at >= 0 && at.saturating_add(size) <= axis {
        return None;
    }
    Some(if size <= axis {
        at.clamp(0, axis - size)
    } else {
        at.clamp(axis - size, 0)
    })
}

/// P2: where a window at `(x, y)` of `w`x`h` goes so that it lies wholly on
/// the `screen`: `None` if it does.
fn p2_fit(pos: (i32, i32), size: (i32, i32), screen: (i32, i32)) -> Option<(i32, i32)> {
    let (x, y) = pos;
    let (w, h) = size;
    match (p2_axis(x, w, screen.0), p2_axis(y, h, screen.1)) {
        (None, None) => None,
        (ax, ay) => Some((ax.unwrap_or(x), ay.unwrap_or(y))),
    }
}

/// A shown toplevel's frame: its outer position and size.
type Frame = (Window, (i32, i32), (i32, i32));

/// P2 and `fit_windows`: where each window of `frames` goes so that it lies
/// on the `screen` (`p2_fit`): the windows that are off it, and where.
fn off_screen(frames: &[Frame], screen: (i32, i32)) -> Vec<(Window, i32, i32)> {
    frames
        .iter()
        .filter_map(|(w, pos, size)| p2_fit(*pos, *size, screen).map(|(x, y)| (*w, x, y)))
        .collect()
}

/// The bytes of one frame of `w`x`h` pixels, if a window that size may be
/// shown at all.
fn frame_bytes(w: u16, h: u16) -> Option<usize> {
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
        return None;
    }
    let frame = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    (frame.checked_mul(2)? <= MAX_POOL).then_some(frame)
}

/// A window's shm pools shrink only after it stayed smaller than the pool for
/// this long, so an interactive resize back and forth does not churn memfds.
const POOL_SHRINK_AFTER: Duration = Duration::from_secs(2);

/// The capacity (bytes of one buffer) a pool is given for a frame needing
/// `needed` bytes: 25% headroom, rounded up to 64 RGBA pixels (the unit the
/// task asks for), and never more than half of [`MAX_POOL`] (the pool holds
/// two buffers plus the damage scratch area and must stay inside wl_shm's
/// `int` size).
fn pool_capacity(needed: usize) -> usize {
    const GRAIN_PX: usize = 64;
    let grain = GRAIN_PX * 4;
    let grown = needed.saturating_add(needed / 4);
    grown
        .div_ceil(grain)
        .saturating_mul(grain)
        .min(MAX_POOL / 2)
        .max(needed)
}

/// `FrameGeom`'s margins and header are logical CSS pixels (decor.rs).  This
/// is the one conversion to X pixels, used for the X-sized buffers, the X
/// window/EWMH properties and the X-side frame maths.  Pointer, winsync and
/// window-geometry paths stay logical.
fn frame_x(frame: decor::FrameGeom, scale: u32) -> decor::FrameGeom {
    let s = scale.max(1) as i32;
    let mul = |v: i32| v.max(0).saturating_mul(s);
    decor::FrameGeom {
        header: mul(frame.header),
        left: mul(frame.left),
        right: mul(frame.right),
        top: mul(frame.top),
        bottom: mul(frame.bottom),
        tiles: frame.tiles,
        csd: frame.csd.map(mul),
    }
}

/// The surface box (content + frame) in X pixels.
fn surface_x(frame: decor::FrameGeom, content: (u16, u16), scale: u32) -> (u16, u16) {
    frame_x(frame, scale).surface_size(content)
}

/// The logical size of an X-pixel length under S (the integer cover of the
/// content, at least 1): a buffer is padded to a multiple of S, so its
/// destination is exactly buffer / S.
fn logical_x(w: i32, h: i32, scale: u32) -> (i32, i32) {
    let s = scale.max(1) as i32;
    let ceil = |v: i32| (v.max(0).div_euclid(s) + i32::from(v.max(0).rem_euclid(s) != 0)).max(1);
    (ceil(w), ceil(h))
}

/// `v` rounded up to a whole number of X pixels at S (0 stays 0).
fn pad_to_scale(v: i32, scale: u32) -> i32 {
    let s = scale.max(1) as i32;
    let v = v.max(0);
    (v.div_euclid(s) + i32::from(v.rem_euclid(s) != 0)) * s
}

/// The size of a shown window's buffer for an X-pixel surface of `w`x`h`:
/// padded to a multiple of S when it has a viewport (so the destination is
/// buffer / S), else the surface itself.
fn buffer_x(viewport: bool, w: i32, h: i32, scale: u32) -> (i32, i32) {
    if viewport {
        (pad_to_scale(w, scale).max(1), pad_to_scale(h, scale).max(1))
    } else {
        (w.max(1), h.max(1))
    }
}

/// An `xdg_surface` window geometry: `(x, y, width, height)`, logical and
/// surface-local (`xdg_surface.set_window_geometry`).
type Geometry = (i32, i32, i32, i32);

/// The logical size a shown window's parent surface gets from an X-pixel
/// buffer of `w`x`h`: its viewport destination (X / S, see [`logical_x`])
/// when it has a viewport, else the buffer itself (buffer scale 1).
fn surface_logical(viewport: bool, w: i32, h: i32, scale: u32) -> (i32, i32) {
    if viewport {
        logical_x(w, h, scale)
    } else {
        (w.max(1), h.max(1))
    }
}

/// The content surface's input region from a shown window's shapes, in
/// surface-local logical coordinates. `shape` is the bounding shape and
/// `input` the effective one (bounding ∩ input, see
/// [`shape::effective_input`]), both in content X pixels.
///
/// Unframed toplevels and popups use the effective region (an empty one is
/// click-through); a tooltip or notification without a declared input shape
/// keeps its empty region. A framed window keeps its own band (header and
/// resize margins) plus the bounding shape at the content origin, as mutter's
/// decorated rule; its client input holes are filtered before the XTest press
/// (`State::press_reaches_x`).
#[allow(clippy::too_many_arguments)]
fn shown_input_region(
    shape: Option<&shape::Region>,
    input: Option<&shape::Region>,
    input_shaped: bool,
    auto_empty: bool,
    frame: decor::FrameGeom,
    content: (u16, u16),
    scale: u32,
    viewport: bool,
) -> Option<shape::Region> {
    let s = i32::try_from(scale).unwrap_or(1).max(1);
    if auto_empty && !input_shaped {
        return Some(shape::Region::default());
    }
    if frame.is_framed() {
        let (sx, sy) = surface_x(frame, content, scale);
        let surface = surface_logical(viewport, i32::from(sx), i32::from(sy), scale);
        let content = surface_logical(viewport, i32::from(content.0), i32::from(content.1), scale);
        return Some(shape::framed_surface_input(
            shape,
            s,
            frame.content_origin(),
            content,
            surface,
        ));
    }
    input.map(|r| r.to_logical_outward(s))
}

/// Gives a shown window's content surface the input region its shapes and
/// frame make (`shown_input_region`) at S, and records what it was made for.
/// `click_through`: none at all, whatever its shapes say (a drag's icon).
fn apply_input_region(
    s: &mut Shown,
    click_through: bool,
    compositor: &wl_compositor::WlCompositor,
    qh: &QueueHandle<State>,
    scale: u32,
) {
    let region = shown_input_region(
        s.shape.as_ref(),
        s.input.as_ref(),
        s.input_shaped && !click_through,
        s.auto_empty || click_through,
        s.frame,
        (s.width, s.height),
        scale,
        s.viewport.is_some(),
    );
    match region {
        None => s.surface.set_input_region(None),
        Some(region) => {
            let wl_region = compositor.create_region(qh, ());
            for r in region.rects() {
                wl_region.add(r.x, r.y, r.w, r.h);
            }
            s.surface.set_input_region(Some(&wl_region));
            wl_region.destroy();
        }
    }
    s.input_for = Some((s.frame, (s.width, s.height), scale));
}

/// The `wl_surface.frame` callback of a frozen parent's invisible first
/// commit (`frame::Blank`): mutter answers it once it showed the window, and
/// the parent's transient may then go (`frame::Blank::ready`).
struct BlankShown(Window);

/// The buffer of an invisible first commit, and its size in buffer pixels:
/// the shared 1x1 one, or a surface's own zero-filled one without a viewport.
/// Its release says nothing (the shared one is on several surfaces at once,
/// and neither is a frame's slot).
struct BlankBuffer((i32, i32));

/// The window geometry to send with a parent commit, given the geometry
/// `sent` last: `origin` and `size` unless that is what was sent last.
///
/// A normally framed window's geometry is its visible frame: the content
/// plus the header (mutter's frame rect), the invisible resize margins lying
/// outside it on all four sides. Mutter does not clip pointer input to the
/// window geometry (V5m: the pick is the surface's buffer box intersected
/// with its input region, meta-wayland-pointer.c / meta-surface-actor.c), so
/// the margins still take input (the surface's input region covers them).
/// Unframed or fullscreen, the geometry is the content, less the shadow a
/// client-side-decorated window's client draws inside it
/// (`_GTK_FRAME_EXTENTS`, `csd`: mutter's frame rect there too); presenting
/// an emulated mode, the monitor. Only the drop shadow, a
/// subsurface below the parent, lies outside it. The `-showscreen` window
/// declares none ([`declares_geometry`]).
///
/// It goes out with the commit that attaches that buffer, never before:
/// the geometry is double-buffered state applied by that commit, and mutter
/// intersects it with the surface tree's extents at each commit
/// (`meta_wayland_xdg_surface_post_apply_state`). On a commit without a
/// buffer, such as the initial commit before the first configure, the
/// extents are empty, so is the intersection, and mutter logs "Client
/// provided invalid window geometry for xdg_surface#N (...). Working around.";
/// on a commit of an older, smaller buffer it is cut to that buffer. GTK and
/// libdecor send it the same way, with the buffer it describes.
///
/// Width and height are at least 1: a geometry of zero or negative size is a
/// protocol error (`xdg_surface.invalid_size`), which would end every shown
/// window on the connection.
fn geometry_update(
    sent: Option<Geometry>,
    origin: (i32, i32),
    size: (i32, i32),
) -> Option<Geometry> {
    let g = (origin.0, origin.1, size.0.max(1), size.1.max(1));
    (sent != Some(g)).then_some(g)
}

/// The window geometry of a framed window whose X-pixel content is
/// `content`: the visible frame (content + header), the resize margins
/// outside it on all four sides (of a client-side-decorated one: the content
/// less its client's shadow), in logical surface coordinates: its origin
/// is the left and top margins (the X-pixel margins rounded up to logical
/// pixels under a viewport, as the surface is X / S).
fn frame_geometry(
    frame: decor::FrameGeom,
    content: (u16, u16),
    viewport: bool,
    scale: u32,
) -> Geometry {
    let fx = frame_x(frame, scale);
    let (w, h) = fx.window_size(content);
    let (lw, lh) = surface_logical(viewport, i32::from(w), i32::from(h), scale);
    let (mx, my) = fx.frame_origin();
    let (ox, oy) = if viewport {
        let s = scale.max(1) as i32;
        ((mx + s - 1) / s, (my + s - 1) / s)
    } else {
        (mx, my)
    };
    (ox, oy, lw, lh)
}

/// Whether a shown window declares its window geometry: every `-showwindows`
/// window does ([`geometry_update`]); the `-showscreen` window does not, as
/// rootful Xwayland's own window does not (only its libdecor frame, with
/// `-decorate`, sets one). Its surface is the X screen scaled to fit the
/// work area by the viewport destination `rescale` sets ([`screen_fit`]),
/// not X / S, and it is the window and nothing else: mutter's default
/// geometry, the surface's extents at every commit, is exactly that, and it
/// can never lie outside the surface. (0.3.0 sent none either.)
fn declares_geometry(role: &Role) -> bool {
    !matches!(role, Role::Screen { .. })
}

/// The `-showscreen` window's fit for the compositor's size `size` for it
/// (logical; 0: the window's own choice): the scale (at most 1) that fits the
/// X screen `screen` (X pixels) into it, and the viewport destination that
/// makes the window's surface (logical, at least 1x1).
fn screen_fit(screen: (u16, u16), size: (i32, i32)) -> (f64, (i32, i32)) {
    let (sw, sh) = (f64::from(screen.0), f64::from(screen.1));
    let scale = if size.0 > 0 && size.1 > 0 {
        (f64::from(size.0) / sw)
            .min(f64::from(size.1) / sh)
            .min(1.0)
    } else {
        1.0
    };
    let (dw, dh) = ((sw * scale).round() as i32, (sh * scale).round() as i32);
    (scale, (dw.max(1), dh.max(1)))
}

/// A shown window's parent surface, for [`attach_parent`].
struct Parent<'a> {
    surface: &'a wl_surface::WlSurface,
    xdg: &'a xdg_surface::XdgSurface,
    viewport: Option<&'a wp_viewport::WpViewport>,
    /// The window's role: whether it declares a geometry at all
    /// ([`declares_geometry`]).
    role: &'a Role,
}

/// Attaches `buffer` to a shown window's parent surface, which it makes
/// `surface` (logical, [`surface_logical`]): the viewport destination, then
/// the window `geometry` ([`geometry_update`], recorded in `sent`; none for a
/// window that declares none, [`declares_geometry`]), then the buffer. All
/// three are double-buffered and take effect together with the commit the
/// caller makes next (after its damage); every buffer the bridge commits on a
/// parent goes through here, and no other path sends a window geometry.
fn attach_parent(
    p: &Parent<'_>,
    sent: &mut Option<Geometry>,
    buffer: &wl_buffer::WlBuffer,
    surface: (i32, i32),
    geometry: Geometry,
) {
    if let Some(v) = p.viewport {
        v.set_destination(surface.0.max(1), surface.1.max(1));
    }
    if declares_geometry(p.role)
        && let Some(g) = geometry_update(*sent, (geometry.0, geometry.1), (geometry.2, geometry.3))
    {
        p.xdg.set_window_geometry(g.0, g.1, g.2, g.3);
        *sent = Some(g);
    }
    p.surface.attach(Some(buffer), 0, 0);
}

/// The origin of the window geometry last sent (surface-local, logical);
/// `(0, 0)` before the first buffer, where the surface's origin is.
fn geometry_origin(sent: Option<Geometry>) -> (i32, i32) {
    sent.map_or((0, 0), |g| (g.0, g.1))
}

/// The logical content size of an X-pixel content size: what `FrameGeom`
/// (logical) and pointer positions are measured in.  The header hit-test,
/// hover and edge cursor must use this, never the X content size, or at S = 2
/// every logical point is compared with a surface twice as wide as it is.
fn content_logical(w: i32, h: i32, scale: u32) -> (u16, u16) {
    let (w, h) = logical_x(w, h, scale);
    (
        u16::try_from(w.max(1)).unwrap_or(u16::MAX),
        u16::try_from(h.max(1)).unwrap_or(u16::MAX),
    )
}

/// The X size for a restore configure (`configure`, X pixels, of a window
/// whose X size is `current`, as last told to the X server) of a window
/// that opened maximised or fullscreen and was never shown otherwise
/// (`own`: its client's own size, None for any other window or restore).
/// The bridge asked for the state before the window's first commit, so the
/// desktop never had a size of its own for it: mutter 50.1's restore
/// configure is 0x0 ("the client decides"), and a compositor could as well
/// repeat the maximised size. Natively mutter restores such an X window to
/// the client's own size (its saved rectangle is the one the client mapped
/// with), so that is the size; a configure with another size is the
/// compositor's own choice and is followed (None).
fn restore_size(
    own: Option<(u16, u16)>,
    configure: (i32, i32),
    current: (u16, u16),
) -> Option<(u16, u16)> {
    let own = own?;
    let unknown = configure.0 <= 0
        || configure.1 <= 0
        || configure == (i32::from(current.0), i32::from(current.1));
    (unknown && own != current && frame_bytes(own.0, own.1).is_some()).then_some(own)
}

/// An X window's size, border included.
type XSize = (u16, u16);

/// What one configure (`now`: its states; `configure`: its size, X pixels)
/// does with the client's own size of a window that opened maximised or
/// fullscreen (`own`, `Shown::own_size`; `current`: the X size as last told
/// to the X server): the X size to give the window instead of the
/// configure's (`restore_size`), and the own size kept after it. `was`: the
/// window was maximised, fullscreen or tiled before this configure. The own
/// size lasts while the window is in a state the compositor sizes itself,
/// tiling included (mutter tiles a maximised window and restores it from
/// there to its saved rectangle), and goes once a configure in none of
/// them was worked: from then on the desktop has a size of its own.
fn first_restore(
    own: Option<XSize>,
    was: bool,
    now: TopStates,
    configure: (i32, i32),
    current: XSize,
) -> (Option<XSize>, Option<XSize>) {
    let sized = now.maximized || now.fullscreen || now.tiles != 0;
    let size = if was && !sized {
        restore_size(own, configure, current)
    } else {
        None
    };
    (size, own.filter(|_| sized))
}

/// The compositor's last configure size for the maximised and the
/// fullscreen state of a toplevel (X pixels, and the S they are in).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StateSizes {
    maximized: Option<(i32, i32, u32)>,
    fullscreen: Option<(i32, i32, u32)>,
}

impl StateSizes {
    /// The size to work for a configure of `size` (X pixels at S `scale`)
    /// in the states `st`. A maximised or fullscreen configure's own size is
    /// kept as that state's; a dimension it leaves 0 ("the client decides")
    /// is the compositor's last size for that state. xdg-shell makes a
    /// maximised or fullscreen size the compositor's, and mutter 50.1 sends
    /// a maximised 0x0 when a window that opened maximised and fullscreen
    /// leaves fullscreen (its saved rectangle predates any size): the
    /// window goes back to the maximised size, as natively. Any other
    /// configure is worked as it came.
    fn work(&mut self, st: TopStates, size: (i32, i32), scale: u32) -> (i32, i32) {
        let slot = if st.fullscreen {
            &mut self.fullscreen
        } else if st.maximized {
            &mut self.maximized
        } else {
            return size;
        };
        if size.0 > 0 && size.1 > 0 {
            *slot = Some((size.0, size.1, scale));
            return size;
        }
        let Some((w, h, at)) = *slot else {
            return size;
        };
        // X pixels are logical x S: in the S of now
        let to_now = |v: i32| v / at.max(1) as i32 * scale.max(1) as i32;
        (
            if size.0 > 0 { size.0 } else { to_now(w) },
            if size.1 > 0 { size.1 } else { to_now(h) },
        )
    }
}

/// The X content rectangle of an X-pixel window configure: `w`/`h` are the
/// toplevel's configure size after `Space::configure_size`, i.e. its window
/// geometry (content + header) in X pixels. The header is logical, so it is
/// converted to X once here (subtracting the logical value would leave the
/// client the frame's size again: 624x504 for a 300x200 request at S = 2);
/// the side and bottom resize margins are outside the geometry and take
/// nothing off the content. A client's own shadow lies outside the geometry
/// and inside the content, which is that much larger.
fn configure_content(frame: decor::FrameGeom, w: i32, h: i32, scale: u32) -> (i32, i32) {
    let fx = frame_x(frame, scale);
    let [l, r, t, b] = fx.csd;
    (
        w.saturating_add(l + r).max(1),
        h.saturating_sub(fx.header.max(0))
            .saturating_add(t + b)
            .max(1),
    )
}

/// The surface-local point (logical) where GNOME opens the window menu for a
/// header press at the content-local `p`: xdg_toplevel.show_window_menu is
/// surface-local, and R's frame sends the pointer's root pixel, so the point
/// is the content origin plus `p`, floored to the pixel.
fn window_menu_point(frame: decor::FrameGeom, p: (f64, f64)) -> (i32, i32) {
    let (ox, oy) = frame.content_origin();
    (
        ((p.0 + f64::from(ox)).floor() as i32).max(0),
        ((p.1 + f64::from(oy)).floor() as i32).max(0),
    )
}

/// An anchor rectangle inside a parent of `pw`x`ph` for a popup at `(dx, dy)`
/// from the parent's origin, and the offset from it (the anchor must lie in
/// the parent; the offset may point anywhere).
fn popup_anchor(dx: i32, dy: i32, pw: u16, ph: u16) -> ((i32, i32), (i32, i32)) {
    let ax = dx.clamp(0, (pw as i32 - 1).max(0));
    let ay = dy.clamp(0, (ph as i32 - 1).max(0));
    ((ax, ay), (dx - ax, dy - ay))
}

/// Where a popup whose X outer corner is at `at` lands on its parent's
/// surface (logical pixels), for a parent whose content's X origin is
/// `origin` and whose content begins at `content` in its surface: the
/// positioner `show_popup` makes asks for `popup_anchor`'s anchor plus its
/// offset from the content origin, which is this point. mutter's popup
/// check (`surfaces::popup_touches_parent`) is made on it.
fn popup_rel(content: (i32, i32), origin: (i32, i32), at: (i32, i32), scale: i32) -> (i32, i32) {
    let s = scale.max(1);
    (
        content.0 + (at.0 - origin.0).div_euclid(s),
        content.1 + (at.1 - origin.1).div_euclid(s),
    )
}

/// Named X pixmaps include the border: their shown origin is one border
/// width before the client origin returned by TranslateCoordinates.
fn shown_origin(client: (i16, i16), border: u16) -> (i32, i32) {
    (
        i32::from(client.0) - i32::from(border),
        i32::from(client.1) - i32::from(border),
    )
}

/// Popup positions and xdg_popup.configure use the same shown-parent origin.
fn popup_position(parent: (i32, i32), offset: (i32, i32)) -> (i32, i32) {
    (parent.0 + offset.0, parent.1 + offset.1)
}

/// The relative pointer of a held button on a synced toplevel (its user
/// data): its motion picks where the desktop's pointer is while the client
/// moves its own window (`selfdrag`).
struct DragRel;

/// A frame callback of a held self-drag's window (its user data), committed
/// after the reply to one of the drag's MoveResize requests: when it fires,
/// the window has been laid out at that origin (`SelfDrag::laid_out`).
struct DragMark {
    drag: u64,
    origin: usize,
}

/// A `wl_display.sync` sent right before a fullscreen request of shown
/// window `.0` (its user data), as a barrier: requests are handled and
/// events delivered in order (wl_display.sync), so every configure that
/// comes before its `done` was sent before the compositor read the request
/// (`Shown::fullscreen_due`), whatever and whenever the compositor answers.
#[derive(Clone, Copy, Debug)]
struct FullscreenMark(Window);

/// A `wl_display.sync` sent for shown window `window` once the extension
/// has answered every `SetMaximized` of it (E10: roundtrip number `fence`,
/// `wmstate::AskedAxes::fence`). The extension carries a call out before it
/// answers it (`set_maximize_flags`/`set_unmaximize_flags` on the window, or
/// the waiting initial state, which it applies as the window's tag is set),
/// mutter sends the configures for it right then (meta-window-wayland.c:209
/// `meta_window_wayland_configure`), and the window's tag went out in the
/// map's Wayland batch, ahead of this. So every configure the calls made comes
/// before its `done`, which is worked after them (`after_dispatch` works the
/// configures: `State::axes_fences_done`), and the extension knows the
/// window by then: a first frame held for the axes asked before it
/// (`Shown::first_axes`) goes, in whatever state the desktop gave it (axes
/// taken back, or a maximise the desktop did not carry out), and axes whose
/// call overtook the tag (NoSuchWindow) are told again.
#[derive(Clone, Copy, Debug)]
struct AxesMark {
    window: Window,
    fence: u32,
}

/// A held self-drag of a synced toplevel (`begin_move`): the window, its
/// number (for its frame callbacks), whether wl_pointer drives it (else a
/// touch point or a tablet tool does) and where the desktop's pointer is.
struct Drag {
    window: Window,
    id: u64,
    wl_pointer: bool,
    pointer: selfdrag::SelfDrag,
}

impl Drag {
    /// wl_pointer's events on `on` are this drag's.
    fn of_pointer(&self, on: Option<Window>) -> bool {
        self.wl_pointer && on == Some(self.window)
    }
}

/// CLOCK_MONOTONIC in nanoseconds (for wp_presentation's timestamps).
fn monotonic_ns() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the timespec it is given.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return None;
    }
    Some((ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64)
}

/// CLOCK_MONOTONIC in milliseconds, wrapping: the clock of the compositor's
/// event times (libinput's, and mutter's own for virtual devices).
fn monotonic_ms() -> Option<u32> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the timespec it is given.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return None;
    }
    Some((ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000) as u32)
}

/// CLOCK_MONOTONIC in milliseconds, absolute: the drag machines' clock.
fn monotonic_millis() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the timespec it is given.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    (ts.tv_sec as u64) * 1000 + (ts.tv_nsec as u64) / 1_000_000
}

/// The clock the engine stamps its events with, as the X server decides it
/// once at its first GetTimeInMillis (os/utils.c). Xwayland (`-engine
/// xwayland`, and GNOME's own Xwayland) forces CLOCK_MONOTONIC in its
/// OsVendorInit (hw/xwayland/xwayland.c, ForceClockId). Xvfb and Xvnc take
/// CLOCK_MONOTONIC_COARSE when clock_getres on it succeeds with
/// `tv_nsec / 1000 <= 1000` (integer division: up to 1 000 999 ns; tv_sec is
/// not looked at) and clock_gettime on it succeeds, else CLOCK_MONOTONIC.
/// `coarse` is COARSE's resolution, `None` when either call failed. (The
/// server's last resort, gettimeofday, is [`server_time_ms`]'s when the
/// clock cannot be read.)
fn event_clock(xwayland: bool, coarse: Option<libc::timespec>) -> libc::clockid_t {
    match coarse {
        Some(res) if !xwayland && res.tv_nsec / 1000 <= 1000 => libc::CLOCK_MONOTONIC_COARSE,
        _ => libc::CLOCK_MONOTONIC,
    }
}

/// CLOCK_MONOTONIC_COARSE's resolution, read once (the server reads it once
/// too), or `None` when clock_getres or clock_gettime on it fails.
fn coarse_resolution() -> Option<libc::timespec> {
    static RES: std::sync::OnceLock<Option<libc::timespec>> = std::sync::OnceLock::new();
    *RES.get_or_init(|| {
        let mut res = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut now = res;
        // SAFETY: clock_getres and clock_gettime write the timespec they are
        // given.
        let ok = unsafe {
            libc::clock_getres(libc::CLOCK_MONOTONIC_COARSE, &mut res) == 0
                && libc::clock_gettime(libc::CLOCK_MONOTONIC_COARSE, &mut now) == 0
        };
        ok.then_some(res)
    })
}

/// The X server's event time in milliseconds on `clock` ([`event_clock`]),
/// wrapping as its CARD32 does: `tv_sec * 1000 + tv_nsec / 1000000`, or
/// gettimeofday's when the clock cannot be read, as GetTimeInMillis falls
/// back. The engine is a local child on the same clock, so a synthetic
/// event's stamp is never earlier than a real event the server stamped
/// before it, nor later than the server time a client's follow-up request
/// (SetInputFocus, SetSelectionOwner) is checked against.
fn server_time_ms(clock: libc::clockid_t) -> u32 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the timespec it is given.
    if unsafe { libc::clock_gettime(clock, &mut ts) } == 0 {
        return ((ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000) & u64::from(u32::MAX))
            as u32;
    }
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    // SAFETY: gettimeofday writes the timeval it is given; no timezone.
    unsafe { libc::gettimeofday(&mut tv, std::ptr::null_mut()) };
    ((tv.tv_sec as u64 * 1000 + tv.tv_usec as u64 / 1000) & u64::from(u32::MAX)) as u32
}

/// Keep the pointer mapping stable while the compositor owns a client drag.
fn mirror_position(moving: Option<Window>, w: Window, buttons: &[u8]) -> bool {
    moving != Some(w) || buttons.is_empty()
}

/// A globally active client (Wine included) needs both focus and its protocol
/// notification. A No Input window still leaves the previous focus alone.
fn focus_actions(input: bool, protocols: &[u32], take_focus: u32) -> (bool, bool) {
    let take = protocols.contains(&take_focus);
    (input || take, take)
}

/// Whether an override-redirect window is a popup of a shown window or a
/// toplevel of its own on the desktop (an override-redirect layer window, as
/// mutter shows every mapped override-redirect X window).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrRole {
    Popup,
    Toplevel,
}

/// The role of an override-redirect window of type `kind` (`window_type`'s
/// name): splash screens, notifications, docks, desktops, toolbars, utility
/// windows, explicitly normal windows and dialogs are never menus of another
/// window, so they are toplevels; the rest (untyped windows, menus, popup and
/// dropdown menus, tooltips, combo lists) are popups when their client has a
/// shown window to put them on, and toplevels when it has none.
fn or_role(kind: &str, has_parent: bool) -> OrRole {
    match kind {
        "splash" | "notification" | "dock" | "desktop" | "toolbar" | "utility" | "normal"
        | "dialog" => OrRole::Toplevel,
        _ if has_parent => OrRole::Popup,
        _ => OrRole::Toplevel,
    }
}

/// Whether an override-redirect window is a toolkit's invisible helper (off
/// the screen, or at most 2x2) rather than something to show.
fn helper_window(x: i32, y: i32, w: i32, h: i32, screen: (u16, u16)) -> bool {
    let (sw, sh) = (i32::from(screen.0), i32::from(screen.1));
    x + w <= 0 || y + h <= 0 || x >= sw || y >= sh || (w <= 2 && h <= 2)
}

/// The name `decor::decide` knows a recalcuated window type by.
fn type_name(kind: wmstate::Type) -> &'static str {
    match kind {
        wmstate::Type::Normal => "normal",
        wmstate::Type::Desktop => "desktop",
        wmstate::Type::Dock => "dock",
        wmstate::Type::Dialog => "dialog",
        wmstate::Type::ModalDialog => "modal_dialog",
        wmstate::Type::Toolbar => "toolbar",
        wmstate::Type::Menu => "menu",
        wmstate::Type::Utility => "utility",
        wmstate::Type::Splashscreen => "splash",
    }
}

/// WM_NORMAL_HINTS (as 32-bit values) -> ((min w, h), (max w, h)), 0 = none;
/// values that are no window size (Qt's 16777215, negative) count as none.
fn size_limits(v: &[u32]) -> ((i32, i32), (i32, i32)) {
    let flags = v.first().copied().unwrap_or(0);
    let ok = |n: u32| {
        if n > 0 && n <= u32::from(MAX_SIDE) {
            n as i32
        } else {
            0
        }
    };
    let min = if flags & (1 << 4) != 0 && v.len() >= 7 {
        (ok(v[5]), ok(v[6]))
    } else {
        (0, 0)
    };
    let max = if flags & (1 << 5) != 0 && v.len() >= 9 {
        (ok(v[7]), ok(v[8]))
    } else {
        (0, 0)
    };
    (min, max)
}

/// WM_SIZE_HINTS flags (ICCCM 4.1.2).
const P_MIN_SIZE: u32 = 1 << 4;
const P_MAX_SIZE: u32 = 1 << 5;
const P_RESIZE_INC: u32 = 1 << 6;
const P_ASPECT: u32 = 1 << 7;
const P_BASE_SIZE: u32 = 1 << 8;

/// A `WM_SIZE_HINTS` value at `i`, as the non-negative int it is meant to be.
fn hint(v: &[u32], i: usize) -> i32 {
    v.get(i)
        .copied()
        .map_or(0, |n| n.min(u32::from(MAX_SIDE)) as i32)
}

/// Which dimensions of a window the user's resize drags: mutter's resize
/// gravity, as far as an aspect ratio goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Dragged {
    /// A corner; also no drag at all, and one the bridge did not start and
    /// so knows no edge of (Super and a button, the keyboard).
    #[default]
    Corner,
    /// The left or the right edge: the height follows the width.
    Width,
    /// The top or the bottom edge: the width follows the height.
    Height,
}

impl Dragged {
    fn by(edge: xdg_toplevel::ResizeEdge) -> Dragged {
        use xdg_toplevel::ResizeEdge;
        match edge {
            ResizeEdge::Left | ResizeEdge::Right => Dragged::Width,
            ResizeEdge::Top | ResizeEdge::Bottom => Dragged::Height,
            _ => Dragged::Corner,
        }
    }
}

/// The side of the resize the bridge asked the desktop for, from the press
/// that asks (`start_resize`) to the end of the desktop's drag.
///
/// mutter ends no drag with a configure: the one it sends at the release
/// still says `resizing` (`meta_window_drag_end` calls `grab_op_ended` while
/// the drag is still the current one). What does end is its grab, which holds
/// the keyboard and the pointer away from every client: the `wl_keyboard`
/// enter or `wl_pointer` enter after the release's configures is the end of
/// the drag. Without it the side would stay for the window's next resize, one
/// the bridge did not start (Super and a button, the keyboard), which has no
/// side the bridge knows and is a corner's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DraggedSide {
    side: Dragged,
    /// The desktop's drag has begun: a `resizing` configure came since the
    /// press. Only then is an enter the end of its grab: the press on a
    /// window without the focus brings an enter of its own, before the grab.
    begun: bool,
}

impl DraggedSide {
    /// The press that asks the desktop for a resize from `edge`.
    fn asked(edge: xdg_toplevel::ResizeEdge) -> DraggedSide {
        DraggedSide {
            side: Dragged::by(edge),
            begun: false,
        }
    }

    /// A configure arrives: the side it is worked with (`Configured::dragged`).
    fn configure(&mut self, resizing: bool) -> Dragged {
        self.begun |= resizing && self.side != Dragged::Corner;
        self.side
    }

    /// The desktop's grab is over (it gave the keyboard or the pointer
    /// back). Whether a side ended with it.
    fn grab_over(&mut self) -> bool {
        let ended = self.begun;
        if ended {
            *self = DraggedSide::default();
        }
        ended
    }
}

/// The X size (X pixels) of a toplevel of size `now` whose user resizes it to
/// `want`: `WM_NORMAL_HINTS` (32-bit values) as mutter constrains an X11
/// window's resize (measured on GNOME 50.1's own Xwayland). With an aspect
/// ratio that is `constrain_aspect`; without one each dimension gets its
/// increments and its limits. `sc`: X pixels to a logical one.
///
/// Under a ratio one dimension can come out larger than the configure's, where
/// xdg-shell calls the size of a `resizing` configure a maximum. mutter takes
/// the size that is committed and keeps the side that is not dragged where it
/// is (`meta_window_wayland_finish_move_resize`). Keeping to the maximum, the
/// bridge left a window whose one side was pulled outwards as it was.
fn snap_resize(
    v: &[u32],
    want: (i32, i32),
    now: (i32, i32),
    sc: i32,
    dragged: Dragged,
) -> (i32, i32) {
    let want = (want.0.max(1), want.1.max(1));
    constrain_aspect(v, want, now, sc, dragged).unwrap_or_else(|| constrain_size(v, want))
}

/// The X content height (border excluded, X pixels) a window whose title
/// bar changed gets for a wanted height `h`, as mutter constrains the client
/// size under its frame (constraints.c, in its order): snapped down to
/// `base + n * increment` (raised by whole increments when that falls below
/// the minimum), then clamped to the minimum and maximum height. A window
/// maximised vertically (`vertical`: tiled side by side, VERT, maximised)
/// gets neither the increments (`constrain_size_increments` returns for a
/// maximised or side-by-side tiled window and zeroes `extra_height` for a
/// vertically maximised one, constraints.c:1507-1526) nor the maximum
/// (`max_size.height = MAX (max, current)`, constraints.c:1600-1604); its
/// minimum still applies. WM_NORMAL_HINTS defaults as mutter reads them:
/// the base is PBaseSize's, else PMinSize's, else 0; the minimum
/// PMinSize's, else the base, at least 1; no maximum without PMaxSize.
fn constrain_height(v: &[u32], h: i32, vertical: bool) -> i32 {
    let flags = v.first().copied().unwrap_or(0);
    let min_h = (flags & P_MIN_SIZE != 0 && v.len() >= 7).then(|| hint(v, 6));
    let base_h = if flags & P_BASE_SIZE != 0 && v.len() >= 17 {
        hint(v, 16)
    } else {
        min_h.unwrap_or(0)
    };
    let min_h = min_h.unwrap_or(base_h).max(1);
    let max_h = (flags & P_MAX_SIZE != 0 && v.len() >= 9)
        .then(|| hint(v, 8))
        .filter(|m| *m > 0)
        .unwrap_or(i32::MAX)
        .max(min_h);
    let inc = if flags & P_RESIZE_INC != 0 && v.len() >= 11 {
        hint(v, 10).max(1)
    } else {
        1
    };
    if vertical {
        return h.max(min_h).max(1);
    }
    let mut h = h;
    if inc > 1 {
        h -= (h - base_h) % inc;
        if h < min_h {
            h += ((min_h - h) / inc + 1) * inc;
        }
    }
    h.clamp(min_h, max_h).max(1)
}

/// The width sibling of `constrain_height`: the X content width (border
/// excluded, X pixels) snapped down to `base + n * increment` (raised by
/// whole increments when that falls below the minimum), then clamped to the
/// minimum and maximum width. mutter constrains both axes together
/// (`constrain_size_increments` and `constrain_size_limits`).
fn constrain_width(v: &[u32], w: i32) -> i32 {
    let flags = v.first().copied().unwrap_or(0);
    let min_w = (flags & P_MIN_SIZE != 0 && v.len() >= 7).then(|| hint(v, 5));
    let base_w = if flags & P_BASE_SIZE != 0 && v.len() >= 17 {
        hint(v, 15)
    } else {
        min_w.unwrap_or(0)
    };
    let min_w = min_w.unwrap_or(base_w).max(1);
    let max_w = (flags & P_MAX_SIZE != 0 && v.len() >= 9)
        .then(|| hint(v, 7))
        .filter(|m| *m > 0)
        .unwrap_or(i32::MAX)
        .max(min_w);
    let inc = if flags & P_RESIZE_INC != 0 && v.len() >= 11 {
        hint(v, 9).max(1)
    } else {
        1
    };
    let mut w = w;
    if inc > 1 {
        w -= (w - base_w) % inc;
        if w < min_w {
            w += ((min_w - w) / inc + 1) * inc;
        }
    }
    w.clamp(min_w, max_w).max(1)
}

/// The size `(w, h)` of a free window under its increments and its limits
/// (`constrain_width`, `constrain_height`).
fn constrain_size(v: &[u32], (w, h): (i32, i32)) -> (i32, i32) {
    (constrain_width(v, w), constrain_height(v, h, false))
}

/// The content size (X pixels) a free window of size `now` gets for `want`
/// under its `WM_NORMAL_HINTS` aspect ratio, at a title bar height change or
/// in a user's resize, as mutter runs its constraints over it
/// (`constrain_size_increments`, `constrain_size_limits` and
/// `constrain_aspect_ratio`, constraints.c:1494-1762; a new title bar's
/// `meta_window_idle_move_resize` starts from the unconstrained rect): both
/// axes get the increments and the limits first, and the aspect ratio is
/// checked on the size they leave. When it does not hold, BOTH dimensions
/// move to the point of the sizes it does allow that is closest to the wanted
/// one (`meta_rectangle_find_linepoint_closest_to_point` of the
/// non-side-gravity branch, constraints.c:1712-1743: a corner, or no drag),
/// or, while one side is `dragged`, the other dimension alone follows
/// (constraints.c:1705-1715; the check then has two pixels of fudge, not one,
/// 1671-1689, and the change is a whole number of pixels on both sides of the
/// window's middle, boxes.c `meta_rectangle_resize_with_gravity`). The move
/// can leave the grid or the limits, and mutter then drops the aspect ratio
/// (it has the lowest priority, constraints.c:1639) and snaps both axes
/// back: the same here. `sc` is the scale: mutter's pixels are logical, so
/// its fudge and its cut to whole numbers are `sc` X pixels. `None`: the
/// hints carry no usable `PAspect`, and the size is the plain
/// `constrain_height` one, the width of the X window kept. Measured on GNOME
/// 50.1's own Xwayland (S = 1): a 16/9 window of 400x225 under a 45 px title
/// bar is 403x226 under a 37 px one, a 4/3..16/9 one of 400x300 is 403x302,
/// and two 16/9 windows with a 10x10 grid are 390x220 and 400x220.
fn constrain_aspect(
    v: &[u32],
    want: (i32, i32),
    now: (i32, i32),
    sc: i32,
    dragged: Dragged,
) -> Option<(i32, i32)> {
    let flags = v.first().copied().unwrap_or(0);
    if flags & P_ASPECT == 0 || v.len() < 15 {
        return None;
    }
    // WM_NORMAL_HINTS 11..14: min_num, min_den, max_num, max_den. Plain
    // ints, not sizes: `hint` would cap them at MAX_SIDE, and GTK 3 writes
    // 16/9 as 65536/36864. A denominator below 1 counts as 1
    // (window.c:8266-8272), so a minimum of 0/0 is no lower bound
    let at = |i: usize| f64::from(v[i] as i32);
    let minr = (at(11) / at(12).max(1.0)).max(0.0);
    let maxr = at(13) / at(14).max(1.0);
    // an empty range is no constraint (constraints.c:1642-1649), nor is a
    // maximum no size can reach (0/0, window.c:8394-8403)
    if minr > maxr || maxr <= 0.0 {
        return None;
    }
    let (mut w, mut h) = constrain_size(v, want);
    let (fw, fh, s) = (f64::from(w), f64::from(h), f64::from(sc));
    // the fudge: one of mutter's pixels, which are logical (S X pixels), two
    // while a side is dragged
    let fudge = if dragged == Dragged::Corner {
        s
    } else {
        2.0 * s
    };
    if fw - fh * minr <= -minr * fudge || fw - fh * maxr >= maxr * fudge {
        let alt_w = fw.clamp(fh * minr, fh * maxr);
        let alt_h = fh.clamp(fw / maxr, fw / minr);
        let (bw, bh) = match dragged {
            Dragged::Width => (fw, alt_h),
            Dragged::Height => (alt_w, fh),
            Dragged::Corner => {
                // the point of the line (alt_w, h)-(w, alt_h) nearest (w, h),
                // in mutter's own terms and order (boxes.c:1010-1019): it is
                // cut to int, and another form of the same formula lands a
                // pixel off where the point is a whole number. `dx` is not 0:
                // w is out of range
                let (dx, dy) = (fw - alt_w, alt_h - fh);
                let den = dx * dx + dy * dy;
                (
                    (fh * dx * dy + fw * dx * dx + alt_h * alt_w * dy - fh * fw * dy) / den,
                    (fw * dx * dy + fh * dy * dy + fw * fh * dx - alt_w * alt_h * dx) / den,
                )
            }
        };
        // cut to a whole logical pixel (and to what a window can have: a ratio
        // can ask for any length), then the grid and the limits again with
        // the ratio dropped (it has mutter's lowest priority)
        let whole = |n: f64| (n as i32).min(i32::from(MAX_SIDE)) / sc * sc;
        let even = |n: i32, now: i32| n - (now / sc - n / sc) % 2 * sc;
        let best = match dragged {
            Dragged::Width => (whole(bw), even(whole(bh), now.1)),
            Dragged::Height => (even(whole(bw), now.0), whole(bh)),
            Dragged::Corner => (whole(bw), whole(bh)),
        };
        (w, h) = constrain_size(v, best);
    }
    let side = |n: i32| n.clamp(1, i32::from(MAX_SIDE));
    Some((side(w), side(h)))
}

/// What an xdg_toplevel configure says about the window's state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TopStates {
    maximized: bool,
    fullscreen: bool,
    /// Snapped against a screen edge: the `TILED_LEFT/RIGHT/TOP/BOTTOM`
    /// states as [`decor::TILE_*`] bits.
    tiles: u8,
    /// The edges that cannot be resized: the `CONSTRAINED_LEFT/RIGHT/TOP/
    /// BOTTOM` states (xdg-shell version 7) as the same bits.
    constrained: u8,
    /// The desktop shows the window focused (`activated`): mutter sets it
    /// exactly when the window appears focused (`meta_window_appears_focused`,
    /// wayland/meta-wayland-xdg-shell.c:728-729), which on its own Xwayland
    /// is `_NET_WM_STATE_FOCUSED` (x11/window-x11.c:2328).
    activated: bool,
    /// The user is interactively resizing the window (`resizing`): while it
    /// is set, a configure may give the X window a smaller size than the
    /// one the compositor asked for (`snap_resize`).
    resizing: bool,
    /// The desktop does not show the window (`suspended`, xdg-shell v6):
    /// minimised, on another workspace or fully occluded.  Its X content is
    /// left alone (damage is held) until a configure without it.
    suspended: bool,
}

/// One xdg_toplevel configure, as it came (`State::configures`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Configured {
    window: Window,
    /// Its size in X pixels. The root's (`-showscreen`) is the size the
    /// screen is shown at, and its states mean nothing.
    size: (i32, i32),
    states: TopStates,
    /// Sent before the compositor read a fullscreen request of the client's
    /// (`Shown::fullscreen_due`).
    before: bool,
    /// It asks for its size (`livescale::Configure::NoSize` or `Request`): a
    /// copy of the configure before it or an echo of a committed geometry
    /// asks for none.
    asks: bool,
    /// The side of the window the user was dragging when it arrived
    /// (`Shown::dragged`): an aspect ratio is kept from that side
    /// (`snap_resize`), also when the configure is worked after the drag
    /// has ended (the release's last step, a step held for a sync request).
    dragged: Dragged,
}

/// xdg_toplevel configure states (`xdg_toplevel_state`, as 32-bit values).
fn toplevel_states(states: &[u8]) -> TopStates {
    let mut out = TopStates::default();
    for c in states.chunks_exact(4) {
        match u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) {
            1 => out.maximized = true,
            2 => out.fullscreen = true,
            3 => out.resizing = true,
            4 => out.activated = true,
            // TILED_LEFT/RIGHT/TOP/BOTTOM: `xdg_toplevel_state` 5..8
            5 => out.tiles |= decor::TILE_LEFT,
            6 => out.tiles |= decor::TILE_RIGHT,
            7 => out.tiles |= decor::TILE_TOP,
            8 => out.tiles |= decor::TILE_BOTTOM,
            // SUSPENDED: `xdg_toplevel_state` 9 (xdg-shell version 6)
            9 => out.suspended = true,
            // CONSTRAINED_LEFT/RIGHT/TOP/BOTTOM: 10..13 (version 7)
            10 => out.constrained |= decor::TILE_LEFT,
            11 => out.constrained |= decor::TILE_RIGHT,
            12 => out.constrained |= decor::TILE_TOP,
            13 => out.constrained |= decor::TILE_BOTTOM,
            _ => {}
        }
    }
    out
}

/// Whether a toplevel configure's states `st` carry the maximise axes
/// `axes` (`Meta.MaximizeFlags`, 1 or 2 or 3; 0 never), and no more, as mutter 50.1
/// sends them: MAXIMIZED only for both axes (meta-wayland-xdg-shell.c:721,
/// `meta_window_is_maximized`), one axis as its tiled edges without
/// MAXIMIZED (window.c:3183-3237 `update_edge_constraints`): vertical
/// TILED_TOP and TILED_BOTTOM, horizontal TILED_LEFT and TILED_RIGHT. So a
/// maximised configure (an at-map `set_maximized`) does not carry a window
/// asked to keep one axis only. (Tiles do not name the axes the other way
/// round: a half tile next to a tile partner has all four edges and is
/// maximised vertically only.)
fn carries_axes(axes: u32, st: TopStates) -> bool {
    let edges = |e: u8| st.tiles & e == e;
    match axes {
        winsync::MAXIMIZE_HORIZONTAL => {
            !st.maximized && edges(decor::TILE_LEFT | decor::TILE_RIGHT)
        }
        winsync::MAXIMIZE_VERTICAL => !st.maximized && edges(decor::TILE_TOP | decor::TILE_BOTTOM),
        winsync::MAXIMIZE_BOTH => st.maximized,
        // no axis: no configure says the request taking them back was
        // carried out (an untiled one can predate it); the extension's
        // answer and one roundtrip after it do (`AxesMark`)
        _ => false,
    }
}

/// Adds `value` pixels of smooth scrolling to `rest` and takes whole
/// `SCROLL_STEP`s out of it as wheel clicks (signed, + = down/right).
fn scroll_steps(rest: &mut f64, value: f64) -> i32 {
    *rest += value;
    let steps = (*rest / SCROLL_STEP).trunc();
    *rest -= steps * SCROLL_STEP;
    steps as i32
}

/// Drops a scroll gesture's carried remainder and frame marks (the pointer
/// entered or left a shown window, or the seat lost its pointer): the next
/// gesture's wheel clicks are measured from nothing, not against the last
/// one's fraction of a step.
fn scroll_forgets(
    rest: &mut (f64, f64),
    source: &mut Option<wl_pointer::AxisSource>,
    discrete_seen: &mut bool,
) {
    *rest = (0.0, 0.0);
    *source = None;
    *discrete_seen = false;
}

/// Whether a cursor image shows nothing (every pixel transparent).
fn blank_cursor(image: &[u32]) -> bool {
    image.iter().all(|p| p >> 24 == 0)
}

/// wl_keyboard.enter: the keyboard is on shown window `w`, and a pending
/// leave is withdrawn (a leave followed by an enter on another of our
/// windows in the same batch keeps the focus where `focus_x` put or left it).
fn on_keyboard_enter(keyboard_left: &mut bool, keyboard_on: &mut Option<Window>, w: Window) {
    *keyboard_left = false;
    *keyboard_on = Some(w);
}

/// wl_keyboard.leave: the desktop took the keyboard from our windows.
fn on_keyboard_leave(keyboard_left: &mut bool, keyboard_on: &mut Option<Window>) {
    *keyboard_left = true;
    *keyboard_on = None;
}

/// Whether the X focus goes with the keyboard after a dispatch batch: the
/// desktop took the keyboard (leave) and, by the end of the batch, gave it to
/// none of our windows.
fn x_focus_clears(keyboard_left: bool, keyboard_on: Option<Window>) -> bool {
    keyboard_left && keyboard_on.is_none()
}

/// How recently the keyboard may have left a window for the window's
/// disappearance to count as "it had the keyboard when it went away".  A
/// transient (a Wine tooltip, a menu) is unmapped and its leave arrives in the
/// same dispatch batch; a user who moved to another window leaves it that
/// state for as long as they stay there, so a short window keeps the focus
/// revert below from pulling them back.
const FOCUS_REVERT: Duration = Duration::from_millis(250);

/// The window that gets the keyboard back when `closed` goes away: its
/// transient parent, which is what an X window manager does when a focused
/// dialog or tooltip unmaps.  Without this, GNOME leaves the keyboard on the
/// desktop when one of our transient toplevels disappears (measured: Wine's
/// Find dialog lost the keyboard to its tooltip, and the tooltip's unmap left
/// no window focused, so Escape and typing went nowhere).  Only a window that
/// had the keyboard when it was taken away, and still has no successor,
/// reverts the focus.
fn focus_after_close(
    closed: Window,
    left: Option<(Window, Instant)>,
    keyboard_on: Option<Window>,
    parent: Option<Window>,
) -> Option<Window> {
    let parent = parent.filter(|p| *p != closed)?;
    if keyboard_on == Some(closed) {
        // the keyboard is still on the window that is disappearing
        return Some(parent);
    }
    if keyboard_on.is_some() {
        // it went to another of our windows
        return None;
    }
    let (w, at) = left?;
    (w == closed && at.elapsed() <= FOCUS_REVERT).then_some(parent)
}

/// wl_touch.down on shown window `w`: whether the first point of a touch
/// sequence starts driving the reverse pointer (Xwayland's pointer emulation
/// for core clients: it moves the pointer and holds button 1 until the
/// lift). A second point down suppresses emulation, as does the cursor
/// surface (window 0). `down` is the count of points down, `id` the new
/// point's.
fn touch_emulation_starts(
    emulating: &mut Option<(i32, Window)>,
    down: u32,
    id: i32,
    w: Window,
) -> Option<Window> {
    if w == 0 || down != 1 {
        return None;
    }
    *emulating = Some((id, w));
    Some(w)
}

/// wl_touch.motion of point `id`: whether it moves the reverse pointer (only
/// the emulating point's motion does).
fn touch_motion_drives(emulating: Option<(i32, Window)>, id: i32) -> bool {
    emulating.is_some_and(|(t, _)| t == id)
}

/// wl_touch.up of point `id`: whether that was the emulating point (button 1
/// goes up and the emulation ends); another point's lift changes nothing.
fn touch_lift_ends(emulating: &mut Option<(i32, Window)>, id: i32) -> bool {
    if emulating.is_some_and(|(t, _)| t == id) {
        *emulating = None;
        true
    } else {
        false
    }
}

/// wl_touch.cancel, or the seat lost its touch capability: every point
/// lifted; button 1 goes up if the emulation held it.
fn touch_emulation_ends(emulating: &mut Option<(i32, Window)>) -> bool {
    emulating.take().is_some()
}

/// The presses of a tablet tool's frame that get injected, in frame order,
/// after updating the buttons the tool holds (BTN_* codes): a press of a
/// button it already holds, or a lift of one it doesn't, is dropped (the
/// frame repeated it, or the tool left proximity in between).
fn tool_frame_presses(buttons: &mut Vec<u32>, presses: &[(u32, bool)]) -> Vec<(u32, bool)> {
    let mut out = Vec::new();
    for &(code, pressed) in presses {
        if pressed {
            if buttons.contains(&code) {
                continue;
            }
            buttons.push(code);
        } else {
            if !buttons.contains(&code) {
                continue;
            }
            buttons.retain(|&c| c != code);
        }
        out.push((code, pressed));
    }
    out
}

/// A tablet tool left proximity (or was removed): everything it holds is
/// released, in the order it was pressed; the reverse pointer's window goes
/// too, unless the mouse's own pointer had entered a shown window (then the
/// pointer stays the mouse's).
fn tool_out_releases(buttons: &[u32], pointer_entered: bool) -> (Vec<u32>, bool) {
    (buttons.to_vec(), !pointer_entered)
}

/// Whether the reverse pointer switches to relative (locked) delivery: no
/// lock is held, the client hid the cursor and a client's pointer grab was
/// seen to confine the pointer to a window (SDL2's relative mode: a core
/// `GrabPointer` with confine-to, hidden cursor, XI2 raw motion, no warps; a
/// grab without confine-to — GTK 4's XI2 grabs, a pop-up grab — does not
/// count, and nothing does without RECORD, which sees the grabs).
fn relative_mode_due(no_lock: bool, blank: bool, confining: bool) -> bool {
    no_lock && blank && confining
}

/// Whether a held pointer lock is released and absolute motion resumes: the
/// cursor is visible again; or the lock was taken for a client's confining
/// grab and the grab is gone (a warp-triggered lock ends only when the
/// cursor shows).
fn relative_mode_ends(locked: bool, blank: bool, grab: bool, confining: bool) -> bool {
    locked && (!blank || (grab && !confining))
}

/// A Linux BTN_* code (Wayland's wl_pointer.button) as an X button, numbered
/// as Xwayland numbers them: left, middle and right are 1, 2, 3; 4-7 are the
/// wheel; every other button goes in order from BTN_SIDE = 8 (BTN_EXTRA 9,
/// BTN_FORWARD 10, BTN_BACK 11, BTN_TASK 12, other BTN_MOUSE codes 13 ...).
/// The formula is Xwayland's, `8 + code - BTN_SIDE`, up to 255 (0x20a is X
/// button 255, the highest the X server accepts); a code below BTN_LEFT or
/// past that has no X button. mutter 50.1 drops every non-tablet code above
/// BTN_TASK before any Wayland client sees it ("Unhandled evdev_button
/// event"), so only 8-12 arrive under GNOME 50.1. Whether
/// the reverse pointer has the button is [`Devices::buttons`];
/// `State::button` sends the ones above that count as core button events
/// (XTest cannot press them on stock Xvfb/Xvnc) and logs codes with no X
/// button once.
fn x_button(code: u32) -> Option<u8> {
    Some(match code {
        0x110 => 1,                                            // BTN_LEFT
        0x112 => 2,                                            // BTN_MIDDLE
        0x111 => 3,                                            // BTN_RIGHT
        0x113..=0x20a => u8::try_from(8 + code - 0x113).ok()?, // BTN_SIDE ... 255
        _ => return None,
    })
}

/// The X button a BTN_* code injects, if the reverse pointer has that many.
fn injectable_button(code: u32, buttons: u8) -> Option<u8> {
    x_button(code).filter(|&b| b <= buttons)
}

/// A synthetic core button event's destination, as X propagates a real one.
#[derive(Clone, Debug)]
struct ButtonTarget {
    window: Window,
    /// The child of `window` on the way down to the pointer, `NONE` when the
    /// pointer is in `window` itself.
    child: Window,
    x: i16,
    y: i16,
    root_x: i16,
    root_y: i16,
    state: u16,
}

/// One window under the pointer and the server's answer for it.
struct PointerPathEntry {
    window: Window,
    reply: QueryPointerReply,
}

/// The windows under the pointer from the root down to the deepest one, with
/// the server's answer for each.
fn pointer_path(conn: &RustConnection, root: Window) -> Option<Vec<PointerPathEntry>> {
    let mut path = Vec::new();
    let mut w = root;
    loop {
        let reply = conn.query_pointer(w).ok()?.reply().ok()?;
        let child = reply.child;
        path.push(PointerPathEntry { window: w, reply });
        if child == x11rb::NONE {
            break;
        }
        w = child;
    }
    Some(path)
}

/// A button event delivered to the pinned window `w`, with the child on the
/// way down and `w`-relative coordinates, from one QueryPointer; `None` when
/// `w` is gone or no longer viewable, since X ends an implicit grab when its
/// window is unmapped (UnrealizeTree's DeleteWindowFromAnyEvents) and the
/// release then propagates normally. Its GetWindowAttributes goes out with
/// the QueryPointer: one round trip.
fn pointer_window_target(conn: &RustConnection, w: Window) -> Option<ButtonTarget> {
    let attrs = conn.get_window_attributes(w).ok()?;
    let pointer = conn.query_pointer(w).ok()?;
    let viewable = attrs.reply().ok()?.map_state == MapState::VIEWABLE;
    let q = pointer.reply().ok()?;
    viewable.then_some(ButtonTarget {
        window: w,
        child: q.child,
        x: q.win_x,
        y: q.win_y,
        root_x: q.root_x,
        root_y: q.root_y,
        state: q.mask.into(),
    })
}

/// Where a core button event the engine's XTest pointer cannot press goes:
/// the first window from the deepest one under the pointer up whose event
/// mask selects `mask`. This is the propagation an X server does for a real
/// press; `do_not_propagate_mask` on a window stops it there, as in X. The
/// path's QueryPointer answers give the target's child and coordinates, and
/// all its GetWindowAttributes requests go out before any answer is read.
fn button_event_target(
    conn: &RustConnection,
    root: Window,
    mask: EventMask,
) -> Option<ButtonTarget> {
    let path = pointer_path(conn, root)?;
    let mut attrs = Vec::with_capacity(path.len());
    for e in &path {
        attrs.push(conn.get_window_attributes(e.window).ok()?);
    }
    let mut replies = Vec::with_capacity(path.len());
    for cookie in attrs {
        replies.push(cookie.reply().ok()?);
    }
    for i in (0..path.len()).rev() {
        if replies[i].all_event_masks.bits() & mask.bits() != 0 {
            let e = &path[i];
            return Some(ButtonTarget {
                window: e.window,
                child: e.reply.child,
                x: e.reply.win_x,
                y: e.reply.win_y,
                root_x: e.reply.root_x,
                root_y: e.reply.root_y,
                state: e.reply.mask.into(),
            });
        }
        if replies[i].do_not_propagate_mask.bits() & mask.bits() != 0 {
            return None;
        }
    }
    None
}

/// A tablet tool button (BTN_STYLUS, BTN_STYLUS2, BTN_STYLUS3) as the BTN_*
/// code of the mouse button Xwayland's stylus device reports: middle, right,
/// and side (8).
fn tool_button(code: u32) -> Option<u32> {
    Some(match code {
        0x14b => 0x112, // BTN_STYLUS -> middle
        0x14c => 0x111, // BTN_STYLUS2 -> right
        0x149 => 0x113, // BTN_STYLUS3 -> 8
        _ => return None,
    })
}

fn find_master(conn: &RustConnection) -> Result<Option<Devices>, AnyError> {
    let infos = conn
        .xinput_xi_query_device(xinput::Device::ALL)?
        .reply()?
        .infos;
    let find = |suffix: &str, ty: xinput::DeviceType| {
        let want = format!("{MASTER_NAME} {suffix}");
        infos
            .iter()
            .find(|i| i.type_ == ty && i.name == want.as_bytes())
            .map(|i| i.deviceid)
    };
    let buttons_of = |id: u16| {
        infos.iter().find(|i| i.deviceid == id).and_then(|i| {
            i.classes.iter().find_map(|c| match &c.data {
                xinput::DeviceClassData::Button(b) => u8::try_from(b.labels.len()).ok(),
                _ => None,
            })
        })
    };
    Ok(
        match (
            find("pointer", xinput::DeviceType::MASTER_POINTER),
            find("keyboard", xinput::DeviceType::MASTER_KEYBOARD),
        ) {
            (Some(pointer), Some(keyboard)) => Some(Devices {
                pointer,
                keyboard,
                // XTest checks the slave attached to the reverse master, so
                // its count is the one a press above 10 is refused by; the
                // master's class, then 10, is the fallback.
                buttons: find("XTEST pointer", xinput::DeviceType::SLAVE_POINTER)
                    .and_then(buttons_of)
                    .or_else(|| buttons_of(pointer))
                    .unwrap_or(10),
            }),
            _ => None,
        },
    )
}

/// The atoms a title is read from.
#[derive(Clone, Copy)]
pub(super) struct TitleAtoms {
    pub net_wm_name: u32,
    pub utf8_string: u32,
    pub wm_client_machine: u32,
    pub net_wm_visible_name: u32,
    pub string: u32,
    pub compound_text: u32,
}

/// `w`'s title as mutter makes an X window's title, with no NUL:
/// `_NET_WM_NAME` when it is valid UTF-8, else `WM_NAME` decoded by its type
/// (`text::decode_wm_name`), cut as mutter's `set_title_text` does
/// (`text::mutter_title`), plus `" (on HOST)"` for a client of another
/// machine. `_NET_WM_VISIBLE_NAME` is published (or removed) as mutter does.
/// The sender cuts the result to what one `xdg_toplevel.set_title` carries.
/// The properties are asked for at once, so this is one round trip; WM_NAME's
/// reply is dropped when `_NET_WM_NAME` wins.
pub(super) fn read_title(x: &RustConnection, a: TitleAtoms, w: Window, local_host: &str) -> String {
    let ask = |prop: u32, ty: u32| {
        x.get_property(false, w, prop, ty, 0, text::TITLE_LONGS)
            .ok()
    };
    let any = u32::from(AtomEnum::ANY);
    let prop = |reply: Option<GetPropertyReply>| match reply {
        Some(r) if r.format == 8 => text::Prop {
            present: true,
            more: r.bytes_after > 0,
            value: r.value,
        },
        _ => text::Prop::default(),
    };
    let net = {
        let reply = ask(a.net_wm_name, a.utf8_string).and_then(|c| c.reply().ok());
        match reply {
            Some(r) if r.format == 8 && r.type_ == a.utf8_string => text::Prop {
                present: true,
                more: r.bytes_after > 0,
                value: r.value,
            },
            _ => text::Prop::default(),
        }
    };
    let wm_reply = ask(AtomEnum::WM_NAME.into(), any).and_then(|c| c.reply().ok());
    let wm = prop(wm_reply.clone());
    let plain = match text::net_wm_name_text(&net) {
        Some(title) => title.to_owned(),
        None => {
            let bytes = wm.value.split(|&b| b == 0).next().unwrap_or_default();
            let ty = wm_reply
                .as_ref()
                .map(|r| title_type_name(x, a, r.type_))
                .unwrap_or_default();
            text::decode_wm_name(&ty, bytes)
        }
    };
    let plain = text::mutter_title(&plain);
    let machine = prop(ask(a.wm_client_machine, any).and_then(|c| c.reply().ok()));
    let host = text::remote_host(&machine.value, local_host);
    let shown = match host {
        Some(host) => format!("{plain} (on {host})"),
        None => plain.clone(),
    };
    if shown == plain {
        let _ = x.delete_property(w, a.net_wm_visible_name);
    } else {
        let _ = x.change_property8(
            PropMode::REPLACE,
            w,
            a.net_wm_visible_name,
            a.utf8_string,
            shown.as_bytes(),
        );
    }
    shown
}

/// The X type atom of a `WM_NAME` as the name `text::decode_wm_name` takes.
fn title_type_name(x: &RustConnection, a: TitleAtoms, atom: u32) -> Vec<u8> {
    if atom == a.string {
        b"STRING".to_vec()
    } else if atom == a.utf8_string {
        b"UTF8_STRING".to_vec()
    } else if atom == a.compound_text {
        b"COMPOUND_TEXT".to_vec()
    } else {
        x.get_atom_name(atom)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.name)
            .unwrap_or_default()
    }
}

// Every string the reverse thread sends to the compositor goes through one of
// these senders (`util::wire`; `clippy.toml` forbids the requests anywhere
// else): one request over 4096 bytes would end the connection, and a NUL
// would panic this thread, and either takes every shown window with it.

/// `xdg_toplevel.set_title`, cut to what the request can carry.
pub(super) fn send_title(toplevel: &xdg_toplevel::XdgToplevel, title: &str) {
    let title = wire::text(title, wire::SET_TITLE);
    // one request over the connection's 4096-byte buffer would end every
    // shown window's connection; this must never be that request
    debug_assert!(title.len() <= wire::SET_TITLE);
    #[allow(clippy::disallowed_methods)] // the guarded sender
    toplevel.set_title(title.to_owned());
}

/// `xdg_toplevel.set_app_id`, cut to what the request can carry.
fn send_app_id(toplevel: &xdg_toplevel::XdgToplevel, app_id: &str) {
    #[allow(clippy::disallowed_methods)] // the guarded sender
    toplevel.set_app_id(wire::text(app_id, wire::SET_APP_ID).to_owned());
}

/// `xdg_toplevel_tag_manager_v1.set_toplevel_tag`, with the whole tag or not
/// at all (a cut tag names another window, or none); whether it was sent.
fn send_tag(
    tags: &xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1,
    toplevel: &xdg_toplevel::XdgToplevel,
    tag: &str,
) -> bool {
    let Some(tag) = wire::ident(tag, wire::SET_TOPLEVEL_TAG) else {
        return false;
    };
    #[allow(clippy::disallowed_methods)] // the guarded sender
    tags.set_toplevel_tag(toplevel, tag.to_owned());
    true
}

/// `xdg_activation_v1.activate`, with the whole token or not at all (a cut
/// token names another activation, or none); whether it was sent.
fn send_activate(
    activation: &xdg_activation_v1::XdgActivationV1,
    token: &str,
    surface: &wl_surface::WlSurface,
) -> bool {
    let Some(token) = wire::ident(token, wire::ACTIVATE_TOKEN) else {
        return false;
    };
    #[allow(clippy::disallowed_methods)] // the guarded sender
    activation.activate(token.to_owned(), surface);
    true
}

/// Gives the client of `w`, a top-level window just created, the reverse
/// master `pointer` as its ClientPointer, over `x`, before the window is mapped
/// and before the client reads its keyboard: some clients pick their XInput
/// devices once, when their window comes up (onboard's XInput event source),
/// and GDK (GTK 3) keeps the keyboard XkbUseCoreKbd names at its first keymap
/// or lock-state read (libX11 keeps the device id of that reply, and the X
/// server resolves an XKB event selection when it is made), so a client
/// adopted only when its window maps types with the core keyboard's keymap
/// (the active layout alone: no Latin shortcuts under a non-Latin source).
///
/// At every top-level, not once per client: the X server gives a new client
/// the resource base of a client that has gone, so a base adopted before says
/// nothing about the client that has it now. XISetClientPointer is
/// idempotent; it is not waited for (an error, such as a window already gone,
/// comes to the event loop), and it is flushed at once, as the client is
/// starting up. The client does not wait either: one that asked for its
/// keyboard's state events before this reached the X server got the master
/// for that (GTK 4, whose first window is override-redirect, always does),
/// and is sent the events (`latekbd`).
///
/// Not to a desktop driver ([`State::adopt_new`]).
fn adopt_at_create(x: &RustConnection, w: Window, pointer: u16) -> Result<(), AnyError> {
    drop(x.xinput_xi_set_client_pointer(w, pointer)?);
    x.flush()?;
    Ok(())
}

/// Creates `w`'s DAMAGE object now, before it is shown: its id.
fn watch_damage(x: &RustConnection, w: Window) -> Result<u32, AnyError> {
    let dmg = x.generate_id()?;
    let created = damage::create(x, dmg, w, damage::ReportLevel::NON_EMPTY)?;
    // DAMAGE Create on an InputOnly window is a BadMatch.  Such a window
    // never draws and is never shown (`consider` takes InputOutput only), so
    // it has nothing to watch: discard the error, and the id is never used on
    // it (no DamageNotify comes, and DamageDestroy already ignores its error).
    created.ignore_error();
    Ok(dmg)
}

pub use early::withdraw_early_entries;

/// Runs the reverse direction on its own thread (own X and Wayland
/// connections) for the life of the process; later calls (agent restarts)
/// do nothing. `report_group` is told the layout the desktop has active
/// whenever the thread hears it change (`Server::desktop_group`).
/// `xwayland`: the engine is Xwayland, which stamps its events with
/// CLOCK_MONOTONIC ([`event_clock`]). `rules`: which programs keep the core
/// pointer and keyboard ([`State::drives_desktop`]).
#[allow(clippy::too_many_arguments)]
pub fn spawn_once(
    display: u32,
    devs: Devices,
    auth: Auth,
    screen: bool,
    decorations: bool,
    windowbuttons: Option<String>,
    hidpi: bool,
    desktop_files: bool,
    xwayland: bool,
    rules: crate::bridge::injectors::Rules,
    report_group: Box<dyn Fn(u32) + Send>,
) {
    if SPAWNED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("xvfb-reverse".into())
        .spawn(move || {
            if let Err(e) = run(
                display,
                devs,
                &auth,
                screen,
                decorations,
                windowbuttons,
                hidpi,
                desktop_files,
                xwayland,
                rules,
                report_group,
            ) {
                crate::warning!("-showwindows: stopped: {e}");
            }
            // our X connection is gone (or never was): its slot is anyone's
            CONNECTION_BASE.store(0, Ordering::Relaxed);
            // and nobody takes the window manager's facts any more: no
            // client's end can be seen, so release what suspends held
            super::wmfacts::unsubscribe();
            super::idle::clear();
        });
}

#[cfg_attr(test, derive(Default))]
struct Atoms {
    wm_protocols: u32,
    wm_delete_window: u32,
    wm_take_focus: u32,
    /// `_NET_WM_PING`: the window takes mutter's check-alive ping (P2).
    net_wm_ping: u32,
    net_wm_name: u32,
    /// ICCCM `WM_CLIENT_MACHINE`: mutter appends " (on HOST)" for a client of
    /// another machine and publishes `_NET_WM_VISIBLE_NAME`.
    wm_client_machine: u32,
    net_wm_visible_name: u32,
    /// The title property types `WM_NAME` may have (A12).
    string: u32,
    compound_text: u32,
    /// `_NET_WM_ICON`: a generated entry's own icon (A10).
    net_wm_icon: u32,
    net_wm_window_type: u32,
    group_types: [u32; GROUP_TYPES.len()],
    group_normal: u32,
    /// The `_NET_WM_WINDOW_TYPE`s the desktop is told about through
    /// `SetInitialState`'s `type` and that the type-forced skips need
    /// (UTILITY, TOOLBAR, DIALOG and MENU are `group_types`).
    type_desktop: u32,
    type_dock: u32,
    /// `_NET_WM_WINDOW_TYPE_SPLASH` (MetaWindowType's SPLASHSCREEN).
    type_splashscreen: u32,
    utf8_string: u32,
    net_wm_state: u32,
    net_wm_state_modal: u32,
    net_wm_state_max_vert: u32,
    net_wm_state_max_horz: u32,
    net_wm_state_fullscreen: u32,
    net_wm_state_hidden: u32,
    net_wm_state_skip_pager: u32,
    net_wm_state_skip_taskbar: u32,
    net_wm_state_below: u32,
    net_wm_state_sticky: u32,
    /// `_NET_WM_STATE_FOCUSED`: the window appears focused on the desktop
    /// (GTK 3 shows `:backdrop` without it once it is announced).
    net_wm_state_focused: u32,
    /// `_NET_WM_ALLOWED_ACTIONS` and the `_NET_WM_ACTION_*` atoms it names
    /// (mutter writes the hint from its features, `wmstate::allowed_actions`).
    net_wm_allowed_actions: u32,
    net_wm_action_move: u32,
    net_wm_action_resize: u32,
    net_wm_action_minimize: u32,
    net_wm_action_maximize_horz: u32,
    net_wm_action_maximize_vert: u32,
    net_wm_action_close: u32,
    net_wm_action_change_desktop: u32,
    net_wm_action_above: u32,
    net_wm_action_below: u32,
    net_wm_action_fullscreen: u32,
    motif_wm_hints: u32,
    wm_change_state: u32,
    net_wm_moveresize: u32,
    /// `_GTK_SHOW_WINDOW_MENU`: a GTK 3 client-side-decorated window's title
    /// bar press asks for the window menu (mutter shows it on Xwayland).
    gtk_show_window_menu: u32,
    net_supported: u32,
    net_supporting_wm_check: u32,
    /// The compositing-manager selection: the bridge is the engine display's
    /// compositor (it redirects and composites every toplevel), so toolkits
    /// may use RGBA visuals and their client-side shadows.
    net_wm_cm_s0: u32,
    /// `_GTK_FRAME_EXTENTS` in `_NET_SUPPORTED`: without it GTK on a
    /// composited X server drops its CSD shadow margins (a window is 50 px
    /// smaller in each direction than on Xwayland).
    gtk_frame_extents: u32,
    /// `_GTK_EDGE_CONSTRAINTS` (`csd`), in `_NET_SUPPORTED` too: GTK takes a
    /// window's tiled state from it only when the window manager lists it,
    /// and else guesses it from the maximised axes.
    gtk_edge_constraints: u32,
    /// A GApplication's identity, as mutter reads it from an X window on
    /// GNOME's own Xwayland and GNOME Shell matches the window's app by
    /// (`gtkshell`).
    gtk_application_id: u32,
    gtk_unique_bus_name: u32,
    gtk_application_object_path: u32,
    gtk_window_object_path: u32,
    gtk_app_menu_object_path: u32,
    gtk_menubar_object_path: u32,
    net_active_window: u32,
    /// EWMH's client lists: the managed shown toplevels in management order
    /// and bottom to top.
    net_client_list: u32,
    net_client_list_stacking: u32,
    /// EWMH pager requests handled by the window manager.
    net_close_window: u32,
    net_restack_window: u32,
    net_wm_state_above: u32,
    net_wm_state_demands_attention: u32,
    net_workarea: u32,
    gtk_workareas: u32,
    gtk_workareas_d0: u32,
    /// The workspace mirror (feature `workspaces`): the root's count, active
    /// index, names, geometry and viewport, and each window's desktop.
    net_number_of_desktops: u32,
    net_current_desktop: u32,
    net_desktop_names: u32,
    net_desktop_geometry: u32,
    net_desktop_viewport: u32,
    /// Marks the tray's containers (`xvfb::tray`), which hold the tray icons.
    tray_container: u32,
    /// `_XWLBRIDGE_EMULATED_MODE` on a fullscreen window whose output's mode
    /// the agent is emulating (the monitor and the client's mode).
    emulated_mode: u32,
    net_frame_extents: u32,
    net_request_frame_extents: u32,
    /// `_NET_WM_SYNC_REQUEST`: the frame-sync request to a client with a
    /// counter, and the counter (`framesync`).
    net_wm_sync_request: u32,
    net_wm_sync_request_counter: u32,
    /// `_NET_WM_FRAME_DRAWN` / `_NET_WM_FRAME_TIMINGS`: an extended counter's
    /// frame messages, after the paint that showed the frame.
    net_wm_frame_drawn: u32,
    net_wm_frame_timings: u32,
    /// ICCCM `WM_STATE` (property and type): the window manager's, Normal
    /// while a toplevel is shown, Withdrawn once its client withdrew it.
    wm_state: u32,
    /// What a window manager cleans off a withdrawn window besides
    /// `_NET_WM_STATE` (mutter's unmanage), so its next map starts afresh.
    net_wm_desktop: u32,
    net_wm_fullscreen_monitors: u32,
    /// A client's announcement that its keyboard grabs may take the
    /// desktop's shortcuts (mutter's, SDL 3 sends it; `grabs`).
    xwayland_may_grab_keyboard: u32,
    /// A window's user-time window, which mutter takes no announcement for
    /// (`grabs`).
    net_wm_user_time_window: u32,
    /// `_NET_WM_USER_TIME`: when the user last touched the window.
    net_wm_user_time: u32,
    /// `_NET_STARTUP_ID`: the launch GNOME Shell is completing (A4).
    net_startup_id: u32,
    /// `WM_CLIENT_LEADER`: where GTK 3 also writes `_NET_STARTUP_ID`.
    wm_client_leader: u32,
    /// `_XEMBED_INFO`: an embed client (a tray icon before it is docked) is
    /// no top-level of its own (V36's early entries).
    xembed_info: u32,
    /// `_NET_WM_WINDOW_OPACITY`: mutter reads it at manage and on every
    /// change (override-redirect windows too) and applies mutter's 8-bit
    /// value to the window's surface.
    net_wm_window_opacity: u32,
    /// E9/W13: the root's `_NET_SHOWING_DESKTOP`, the active workspace's
    /// show-desktop flag (feature `showing-desktop`), and the root client
    /// message that asks to show or unshow the desktop.
    net_showing_desktop: u32,
}

impl Atoms {
    fn titles(&self) -> TitleAtoms {
        TitleAtoms {
            net_wm_name: self.net_wm_name,
            utf8_string: self.utf8_string,
            wm_client_machine: self.wm_client_machine,
            net_wm_visible_name: self.net_wm_visible_name,
            string: self.string,
            compound_text: self.compound_text,
        }
    }

    /// The `_NET_WM_STATE` atoms the window manager knows.
    fn state(&self) -> wmstate::StateAtoms {
        wmstate::StateAtoms {
            modal: self.net_wm_state_modal,
            skip_pager: self.net_wm_state_skip_pager,
            skip_taskbar: self.net_wm_state_skip_taskbar,
            max_horz: self.net_wm_state_max_horz,
            max_vert: self.net_wm_state_max_vert,
            fullscreen: self.net_wm_state_fullscreen,
            hidden: self.net_wm_state_hidden,
            above: self.net_wm_state_above,
            below: self.net_wm_state_below,
            attention: self.net_wm_state_demands_attention,
            sticky: self.net_wm_state_sticky,
            focused: self.net_wm_state_focused,
        }
    }

    /// The atom of an `_NET_WM_ACTION_*` name from
    /// [`wmstate::allowed_actions`].
    fn action(&self, name: &str) -> u32 {
        match name {
            "_NET_WM_ACTION_MOVE" => self.net_wm_action_move,
            "_NET_WM_ACTION_RESIZE" => self.net_wm_action_resize,
            "_NET_WM_ACTION_MINIMIZE" => self.net_wm_action_minimize,
            "_NET_WM_ACTION_MAXIMIZE_HORZ" => self.net_wm_action_maximize_horz,
            "_NET_WM_ACTION_MAXIMIZE_VERT" => self.net_wm_action_maximize_vert,
            "_NET_WM_ACTION_CLOSE" => self.net_wm_action_close,
            "_NET_WM_ACTION_CHANGE_DESKTOP" => self.net_wm_action_change_desktop,
            "_NET_WM_ACTION_ABOVE" => self.net_wm_action_above,
            "_NET_WM_ACTION_BELOW" => self.net_wm_action_below,
            "_NET_WM_ACTION_FULLSCREEN" => self.net_wm_action_fullscreen,
            _ => 0,
        }
    }
}

/// Writes ICCCM `WM_STATE` (`wmstate::wm_state`) on `w`, as the window
/// manager writes it: type `WM_STATE`, format 32, replacing the old value.
fn set_wm_state<'c, C: Connection>(
    x: &'c C,
    w: Window,
    a: &Atoms,
    state: wmstate::Icccm,
) -> Result<x11rb::cookie::VoidCookie<'c, C>, x11rb::errors::ConnectionError> {
    x.change_property32(
        PropMode::REPLACE,
        w,
        a.wm_state,
        a.wm_state,
        &wmstate::wm_state(state),
    )
}

/// Where a framed toplevel's X window goes when its client withdraws it
/// ([`State::unframed`]), root coordinates.
struct Unframed {
    /// Where the bridge last had it.
    known: (i32, i32),
    to: (i32, i32),
}

/// What the window manager does when a client withdraws a window it shows,
/// as mutter's unmanage does (x11/window-x11.c:605-621): cleans the state it
/// keeps off the window (`_NET_WM_DESKTOP`, `_NET_WM_STATE`,
/// `_NET_WM_FULLSCREEN_MONITORS`), so that the next map starts from what the
/// client writes then, and sets `WM_STATE` to Withdrawn, which tells the
/// client the withdraw is done (ICCCM 4.1.4). The window may be gone already
/// (a destroy unmaps too): its BadWindow errors mean nothing. Its id may be
/// another window's by then, so this goes out under a server grab
/// ([`State::withdrawn`]).
fn withdraw<C: Connection>(x: &C, w: Window, a: &Atoms) {
    for p in [
        a.net_wm_desktop,
        a.net_wm_state,
        a.net_wm_fullscreen_monitors,
    ] {
        if let Ok(c) = x.delete_property(w, p) {
            c.ignore_error();
        }
    }
    if let Ok(c) = set_wm_state(x, w, a, wmstate::Icccm::Withdrawn) {
        c.ignore_error();
    }
}

/// A shown window's pixels: a memfd holding two frames, attached to the X
/// server (MIT-SHM) and the compositor (wl_shm) alike.
struct Buffers {
    seg: u32,
    /// The memfd behind `seg` (and the wl_shm pool), kept so the CPU can read
    /// a frame when an emulated mode composes it into the letterbox.
    fd: OwnedFd,
    pool: wl_shm_pool::WlShmPool,
    buffers: [wl_buffer::WlBuffer; 2],
    busy: [bool; 2],
    width: u16,
    height: u16,
    /// The wl_shm format the two buffers were made with; a shaped window
    /// changes it to ARGB8888 (a format change reallocs like a resize).
    format: wl_shm::Format,
    /// The bytes of the current frame (stride * height).
    frame: usize,
    /// The bytes of each of the pool's two slots (>= `frame`).
    capacity: usize,
    /// Offset of the current pair of slots in the pool.  A growth while the
    /// compositor still holds a slot appends the new pair after the old bytes
    /// (`base = old len`); with no slot busy it reuses the start.
    base: usize,
    /// The memfd's mapping, for the framed layout: the X server writes the
    /// content packed (its width, not the surface's), so the rows are moved
    /// to the surface stride here (no second buffer, no second copy into
    /// the compositor).
    map: *mut u8,
    len: usize,
    /// Whether each slot was cleared since the last size change, so a reused
    /// slot does not show a bigger old frame around the new one.
    cleared: [bool; 2],
    /// Whether each slot holds a full frame of the current size (a fresh or
    /// resized slot is filled by a whole-window read before partial damage
    /// updates may use it).
    ready: [bool; 2],
    /// The slot of the last content commit: buffer age 2 keeps the other
    /// slot as the previous frame, whose damage is copied into a reused slot.
    last_slot: Option<usize>,
    /// Damage (buffer coordinates) since each slot was last committed.
    pending: [Vec<frame::DamageRect>; 2],
    /// When the frame first fit a smaller pool (delayed shrink).
    smaller_at: Option<Instant>,
    /// Whether this window's frames go through RENDER Composite into SHM
    /// pixmaps over the slots (chosen at buffer (re)allocation).
    render: bool,
    /// The RENDER destination of each slot, made at first use (a size or
    /// pool change frees them).
    copy_dst: [Option<CopyDst>; 2],
    /// The X-pixel content size and frame geometry the buffers were allocated
    /// for: a change inside the same buffer (same surface size and format)
    /// resets the slots so the next frame is full and both paths agree.  The
    /// frame geometry matters for a tiled-left to tiled-right swap (same size,
    /// same buffer): the margins move from one side to the other.
    content: ((u16, u16), decor::FrameGeom),
    /// The next committed frame must damage the whole buffer, not only the
    /// content rectangle: a frame-geometry change inside the same buffer moves
    /// the margins, and mutter uploads only the damaged region of a same-size
    /// shm texture.  Cleared once that frame has committed; a realloc creates
    /// a new texture and uploads all of it anyway, so both allocation sites
    /// leave it false.
    whole_damage: bool,
}

impl Buffers {
    /// First byte of slot `i` in the pool and its mapping.
    fn slot(&self, i: usize) -> usize {
        self.base + self.capacity * i
    }

    /// The scratch area after the two slots: the X server writes each damaged
    /// rectangle packed (its own width, no surface stride) there, so the copy
    /// into a slot cannot overwrite pixels outside the rectangle.
    fn scratch(&self) -> usize {
        self.base + self.capacity * 2
    }

    /// Whether the pool should be replaced by a smaller one: the frame has fit
    /// a smaller pool continuously for [`POOL_SHRINK_AFTER`].
    fn shrink_due(&mut self, needed: usize, now: Instant) -> bool {
        let target = pool_capacity(needed);
        if target >= self.capacity {
            self.smaller_at = None;
            return false;
        }
        let since = *self.smaller_at.get_or_insert(now);
        if now.duration_since(since) >= POOL_SHRINK_AFTER {
            self.smaller_at = None;
            true
        } else {
            false
        }
    }
}

impl Drop for Buffers {
    fn drop(&mut self) {
        // SAFETY: `map` is the mmap of `len` bytes made in `try_paint`.
        unsafe { libc::munmap(self.map.cast(), self.len) };
    }
}

/// The xdg_toplevel resize edge for a decoration edge.
fn resize_edge(e: decor::Edge) -> xdg_toplevel::ResizeEdge {
    match e {
        decor::Edge::North => xdg_toplevel::ResizeEdge::Top,
        decor::Edge::South => xdg_toplevel::ResizeEdge::Bottom,
        decor::Edge::East => xdg_toplevel::ResizeEdge::Right,
        decor::Edge::West => xdg_toplevel::ResizeEdge::Left,
        decor::Edge::NorthWest => xdg_toplevel::ResizeEdge::TopLeft,
        decor::Edge::NorthEast => xdg_toplevel::ResizeEdge::TopRight,
        decor::Edge::SouthWest => xdg_toplevel::ResizeEdge::BottomLeft,
        decor::Edge::SouthEast => xdg_toplevel::ResizeEdge::BottomRight,
    }
}

/// The wp_cursor_shape_device_v1 edge shapes.
fn cursor_shape(e: decor::Edge) -> wp_cursor_shape_device_v1::Shape {
    use wp_cursor_shape_device_v1::Shape;
    match e {
        decor::Edge::North => Shape::NResize,
        decor::Edge::South => Shape::SResize,
        decor::Edge::East => Shape::EResize,
        decor::Edge::West => Shape::WResize,
        decor::Edge::NorthWest => Shape::NwResize,
        decor::Edge::NorthEast => Shape::NeResize,
        decor::Edge::SouthWest => Shape::SwResize,
        decor::Edge::SouthEast => Shape::SeResize,
    }
}

/// The resize edge of a CSD window's shadow border: `p` is content-local
/// logical, `content` is the X content size, `ext` the `_GTK_FRAME_EXTENTS`
/// in X pixels.  The borders are the four `_GTK_FRAME_EXTENTS` margins; a
/// corner is where two of them meet.
fn csd_edge_at(
    p: (f64, f64),
    content: (u16, u16),
    ext: [i32; 4],
    scale: u32,
) -> Option<decor::Edge> {
    if ext.iter().any(|v| *v <= 0) {
        return None;
    }
    let s = f64::from(scale.max(1));
    // X pixels: the extents and the content size are X; the pointer is
    // logical (X / S).
    let (px, py) = (p.0 * s, p.1 * s);
    let (cw, ch) = (f64::from(content.0), f64::from(content.1));
    let (l, r, t, b) = (
        f64::from(ext[0]),
        f64::from(ext[1]),
        f64::from(ext[2]),
        f64::from(ext[3]),
    );
    let (left, right) = (px < l, px >= cw - r);
    let (top, bottom) = (py < t, py >= ch - b);
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(decor::Edge::NorthWest),
        (_, true, true, _) => Some(decor::Edge::NorthEast),
        (true, _, _, true) => Some(decor::Edge::SouthWest),
        (_, true, _, true) => Some(decor::Edge::SouthEast),
        (true, _, _, _) => Some(decor::Edge::West),
        (_, true, _, _) => Some(decor::Edge::East),
        (_, _, true, _) => Some(decor::Edge::North),
        (_, _, _, true) => Some(decor::Edge::South),
        _ => None,
    }
}

/// A `_GTK_SHOW_WINDOW_MENU` point (X root pixels) in the surface-local
/// logical coordinates `xdg_toplevel.show_window_menu` takes. `origin` is the
/// X content origin (`Shown::x`/`y`); the content sits at `content_origin`
/// inside the surface when the bridge draws a frame there (logical).
fn menu_surface_point(
    origin: (i16, i16),
    content_origin: (i32, i32),
    p: (i32, i32),
    scale: u32,
) -> (f64, f64) {
    let s = f64::from(scale.max(1));
    (
        (f64::from(p.0) - f64::from(origin.0)) / s + f64::from(content_origin.0),
        (f64::from(p.1) - f64::from(origin.1)) / s + f64::from(content_origin.1),
    )
}

/// The xdg_toplevel resize edge for a decor edge (a CSD shadow border or a
/// bridge frame edge).
fn toplevel_edge(e: decor::Edge) -> xdg_toplevel::ResizeEdge {
    use xdg_toplevel::ResizeEdge;
    match e {
        decor::Edge::North => ResizeEdge::Top,
        decor::Edge::South => ResizeEdge::Bottom,
        decor::Edge::East => ResizeEdge::Right,
        decor::Edge::West => ResizeEdge::Left,
        decor::Edge::NorthWest => ResizeEdge::TopLeft,
        decor::Edge::NorthEast => ResizeEdge::TopRight,
        decor::Edge::SouthWest => ResizeEdge::BottomLeft,
        decor::Edge::SouthEast => ResizeEdge::BottomRight,
    }
}

/// The user data of a `wl_surface`/// The user data of a `wl_surface`: the shown window whose X window its
/// pixels are, and whether it is the content or the header. The header is a
/// `wl_subsurface` of the content surface, so its surface-local coordinates
/// start at the surface origin, not the content origin.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Content(Window),
    Header(Window),
    /// The drop shadow below the content: visual only, empty input region.
    /// An invisible first commit's speck too (`frame::Speck`).
    Shadow(Window),
}

/// A header or shadow buffer's release (its user data).
#[derive(Clone, Copy)]
enum BufferMark {
    Header(Window, usize),
    Shadow(Window, usize),
}

enum Role {
    Toplevel(xdg_toplevel::XdgToplevel),
    Popup {
        popup: xdg_popup::XdgPopup,
        parent: Window,
        /// Where it is on the parent's surface (logical): as asked, then as
        /// the compositor's configure places it (`surfaces::popup_touches_parent`).
        at: (i32, i32),
    },
    /// `-showscreen`: the whole X screen.
    Screen {
        toplevel: xdg_toplevel::XdgToplevel,
        viewport: Option<wp_viewport::WpViewport>,
    },
}

/// A fullscreen game window's emulated mode presentation: the parent surface
/// is the monitor (black), and the game's pixels go on a subsurface scaled by
/// wp_viewporter to the largest aspect-correct rectangle, centered (the
/// letterbox).
struct Present {
    monitor: (i32, i32),
    /// The monitor's origin on the X screen: the game window sits there, so
    /// pointer mapping must add it back before XTest (logical = X / S).
    origin: (i32, i32),
    /// The game's own pixels (its RandR mode) in X pixels.  This is the
    /// source aspect the letterbox keeps and the size input maps into; the
    /// fullscreen toplevel may be the monitor's size, which is not the game.
    game: (i32, i32),
    /// Where the game buffer is drawn in the parent (letterbox), X pixels.
    dest: (i32, i32),
    offset: (i32, i32),
    painted: bool,
    /// When the presentation was created (CLOCK_MONOTONIC, ns), to report
    /// the mode-to-first-frame latency.
    enter_ns: u64,
    /// CPU composition time and frames (for the measured fallback).
    cpu_ns: u64,
    comp_frames: u64,
    kind: PresentKind,
}

/// A wl_output the compositor offered: its logical position and (v4) name.
/// The emulated mode's fullscreen goes to the output at its monitor's origin,
/// so GNOME fullscreens the game on the monitor the X CRTC is on.
#[derive(Default)]
struct Output {
    proxy: Option<wl_output::WlOutput>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    name: String,
}

/// One wp_presentation feedback request: the window and the commit time it
/// belongs to (CLOCK_MONOTONIC, ns).
struct FeedbackMark {
    window: Window,
    at_ns: u64,
    /// For the commit-to-presentation statistics (XWLBRIDGE_PRESENT_STATS).
    stats: bool,
    /// The window's commit number for its `_NET_WM_FRAME_TIMINGS`
    /// (`framesync`): the frames it carries get them from this feedback.
    frame: Option<u64>,
}

/// How the game's frame reaches the monitor. The GPU path lets the compositor
/// scale a desktop-sized destination from the game's own buffer (a subsurface
/// with wp_viewporter); the CPU path copies/scales the frame into a
/// monitor-sized shm buffer. The GPU path is preferred when the compositor
/// offers wl_subcompositor and wp_viewporter (measured on real gnome-shell);
/// `XWLBRIDGE_GAME_PRESENT=cpu` forces the fallback.
enum PresentKind {
    /// The monitor-sized buffers, composed on the CPU: the game scaled into
    /// the letterbox, black bars around it.
    Cpu {
        fd: OwnedFd,
        pool: wl_shm_pool::WlShmPool,
        buffers: [wl_buffer::WlBuffer; 2],
        busy: [bool; 2],
        /// The composed pixels (one frame), reused every paint.
        out: Vec<u8>,
        /// Bytes per monitor frame (for the pwrite offset).
        frame: usize,
    },
    /// The game's own buffer on a subsurface, the compositor scaling it.
    Gpu {
        /// The black monitor-sized parent buffer (held so the mapping lives
        /// as long as the buffer; not read after creation).
        #[allow(dead_code)]
        fd: OwnedFd,
        pool: wl_shm_pool::WlShmPool,
        buffers: [wl_buffer::WlBuffer; 2],
        child: wl_surface::WlSurface,
        subsurface: wl_subsurface::WlSubsurface,
        viewport: Option<wp_viewport::WpViewport>,
        /// Parent and child commit together each frame (sync);
        /// otherwise the child commits on its own (desync).
        sync: bool,
    },
}

/// Releases an emulated-mode presentation's Wayland objects.
fn destroy_present(p: Present) {
    match p.kind {
        PresentKind::Cpu { pool, buffers, .. } => {
            for b in &buffers {
                b.destroy();
            }
            pool.destroy();
        }
        PresentKind::Gpu {
            pool,
            buffers,
            child,
            subsurface,
            viewport,
            ..
        } => {
            if let Some(v) = viewport {
                v.destroy();
            }
            subsurface.destroy();
            child.destroy();
            for b in &buffers {
                b.destroy();
            }
            pool.destroy();
        }
    }
}

/// A DAMAGE object made when a top-level is adopted at its CreateNotify, and
/// whether the client drew into the window before it was mapped: that draw
/// must not leave the first commit waiting for damage that will not come.
struct AdoptedDamage {
    object: u32,
    drawn: bool,
}

/// What a compositor bound at xdg-shell v5 says it carries out
/// (`xdg_toplevel.wm_capabilities`): the header's buttons and
/// `_NET_WM_ALLOWED_ACTIONS` follow it. `None` before the event (or on a
/// compositor older than v5): nothing is gated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WmCapabilities {
    window_menu: bool,
    maximize: bool,
    fullscreen: bool,
    minimize: bool,
}

struct Shown {
    /// Where pointer positions on the surface map from (root = this +
    /// surface-local): the outer position as the X server has it, held
    /// during a held-button self-drag (0.1.2); with the window sync, where
    /// the desktop has the window (`winsync::pointer_origin`).
    x: i16,
    y: i16,
    /// Outer size (border included), as the X server has it.
    width: u16,
    height: u16,
    /// The outer position as the X server has it (always).
    at: (i16, i16),
    border: u16,
    /// The sibling below it in its last ConfigureNotify (None: none seen).
    above: Option<Window>,
    depth: u8,
    /// The window's bounding shape in content (pixmap) coordinates, border
    /// included and clipped to the outer size; `None` when unshaped (or when
    /// the shape covers the whole client area, which mutter treats as
    /// unshaped).
    shape: Option<shape::Region>,
    /// The effective input shape (bounding ∩ input, content coordinates);
    /// `None` when neither shape limits input.
    input: Option<shape::Region>,
    /// The client declared an input shape that limits input (not the whole
    /// window). A tooltip/notification without one keeps its empty region.
    input_shaped: bool,
    /// What the surface's input region was made for: the frame, the X
    /// content size and S (`apply_input_region`).  A framed window's region
    /// is its whole surface box, so it is made again when they change.
    input_for: Option<(decor::FrameGeom, (u16, u16), u32)>,
    /// A tooltip or notification popup: empty input unless it declares one.
    auto_empty: bool,
    damage: u32,
    pixmap: Option<u32>,
    /// The RENDER source picture on `pixmap` (made with it, freed with it).
    source_picture: Option<u32>,
    /// The opaque region last set on the surface (None: none or cleared).
    opaque_told: Option<Vec<(i32, i32, i32, i32)>>,
    /// A RENDER setup of this window failed (its source picture, a slot
    /// destination or a corner mask): it keeps the CPU path from then on,
    /// across reallocations, and the failure is logged once.
    render_failed: bool,
    /// The testbed's override of the copy path choice (`render_choice`).
    #[cfg(test)]
    force_render: Option<bool>,
    /// How many RENDER setups of this window failed (testbed only).
    #[cfg(test)]
    render_fallbacks: u32,
    /// How many frames took the RENDER path (testbed only).
    #[cfg(test)]
    render_frames: u64,
    /// How many frames sent at least one corner-mask composite (testbed
    /// only).
    #[cfg(test)]
    mask_frames: u64,
    surface: wl_surface::WlSurface,
    xdg_surface: xdg_surface::XdgSurface,
    /// `wp_viewporter`: the destination is the logical size (X size / S),
    /// while the buffer is in X pixels (design section 4).
    viewport: Option<wp_viewport::WpViewport>,
    /// `wp_fractional_scale_v1` where the compositor offers it (fractional
    /// monitors); the buffer stays at S, the viewport does the scaling.
    /// Kept alive for the surface's lifetime; the preferred-scale event is
    /// informational (S already covers it).
    #[allow(dead_code)]
    fractional: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    role: Role,
    /// An override-redirect X window shown as a borderless toplevel of its
    /// own: never focusable on the desktop, so later code (such as an
    /// input-false click) must not give it the keyboard.
    or_toplevel: bool,
    /// v_tagreuse: the show number in this toplevel's window-sync tag
    /// (`State::tag`; 0 for a popup and the -showscreen toplevel, which the
    /// window sync does not address). The sync keeps its own map of the
    /// current shows (`Sync::shows`); the testbed mirrors this into one it
    /// makes after windows are shown (`set_sync_scale`, which is the `gnome`
    /// tests' helper: only they read this back).
    #[cfg_attr(not(all(test, feature = "gnome")), allow(dead_code))]
    tag_show: winsync::Show,
    /// The last never-focusable value the desktop was told (`SetNoFocus`, E14): a WM_HINTS or
    /// WM_PROTOCOLS change sends it again only when it changes (urgency toggles WM_HINTS too).
    no_focus_told: bool,
    configured: bool,
    buffers: Option<Buffers>,
    dirty: bool,
    /// The X damage rectangles (window coordinates) since the last commit,
    /// coalesced to at most 16 (`frame::coalesce_damage`); empty means the
    /// whole content must be read (a new frame, a resize, a state change).
    damage_rects: Vec<frame::DamageRect>,
    frames: u64,
    /// A wl_surface.frame callback is outstanding: commit at most once per
    /// compositor frame, like Xwayland (games.md finding 1).
    frame_pending: bool,
    /// The compositor says the window is not visible (`suspended`, xdg-shell
    /// v6): while it is set, its X damage is held (counted in
    /// `suspended_damage`) and no frame is copied or committed.
    suspended: bool,
    /// How many DamageNotify events came while `suspended`: the number the
    /// release logs, and a reason to commit the accumulated damage then.
    suspended_damage: u64,
    /// The token of the last `xdg_popup.reposition` sent and not yet
    /// answered by `repositioned` (xdg-shell v3).
    reposition_token: Option<u32>,
    /// When the last frame was committed.
    committed_at: Option<std::time::Instant>,
    /// The X client (resource base) the window belongs to.
    client: u32,
    /// `WM_CLIENT_LEADER` of a toplevel, where GTK 3 writes its startup id.
    client_leader: Option<Window>,
    /// The `xdg_toplevel` app id last sent to the compositor (empty until a
    /// toplevel gets one, and for popups and the screen).
    app_id: String,
    /// Whether an installed application matched the window's `WM_CLASS` at
    /// map: an unmatched window may be grouped under another generated app
    /// until its own entry is loaded (`AppsChanged`).
    app_matched: bool,
    /// The toplevel's `gtk_surface1`, once its GApplication identity has been
    /// sent (`gtkshell`); at most one per `wl_surface`.
    gtk_surface: Option<gtk_surface1::GtkSurface1>,
    /// The six D-Bus values last sent through it, to send only changes.
    gtk_props: gtkshell::Properties,
    /// Asked to start iconic: minimise once the first frame is up.
    iconic: bool,
    /// The desktop was asked to minimise it before its first frame (V26):
    /// the after-first-frame minimise is not done for it.
    initial_minimized: bool,
    /// The transient parent whose first frame ours waits for.
    parent: Option<Window>,
    /// A modal dialog's xdg_dialog_v1 (GNOME attaches it to its parent).
    dialog: Option<xdg_dialog_v1::XdgDialogV1>,
    /// The compositor's last maximised / fullscreen / tiled state, as told to
    /// X.  The tiled states (`TILED_LEFT/RIGHT/TOP/BOTTOM`, as
    /// [`decor::TILE_*`] bits) drop the margin on the tiled edges and square
    /// the corners that touch them, as a native tiled window's frame does;
    /// the header and the shadow stay.
    maximized: bool,
    fullscreen: bool,
    tiles: u8,
    /// The compositor's last `resizing` state: while a resize is under way
    /// (and for its final configure, which no longer says `resizing`) the
    /// X size is snapped to `WM_NORMAL_HINTS` (`snap_resize`).
    resizing: bool,
    /// What the resize the bridge asked the desktop for drags, from its
    /// press (`start_resize`) to the end of that drag: the desktop's grab
    /// gives the keyboard or the pointer back (`resize_grab_over`), or a
    /// configure no longer says `resizing` (`configure_states`: another
    /// compositor's release, the focus lost). A configure is not worked
    /// with this but with the side it arrived under (`Configured::dragged`),
    /// as the enter that ends the drag is read before the release's own
    /// configures of the same dispatch are worked.
    dragged: DraggedSide,
    /// The window manager's state of the window (`_NET_WM_STATE`'s source:
    /// the bridge owns the property, as mutter does on its own Xwayland;
    /// toplevels only).
    wm: wmstate::WinState,
    /// The desktop's `VISIBLE` bit as last reported (`None`: not reported
    /// yet, or the extension has no `hidden` feature). Its negation is
    /// mutter's `iconic`, which `WM_STATE` follows.
    visible: Option<bool>,
    /// The window's opacity as mutter's 8-bit value (`_NET_WM_WINDOW_OPACITY`,
    /// `wmstate::opacity_u8`): 255 opaque. What the extension last should
    /// show; after map its changes are coalesced to one per frame.
    opacity: u8,
    /// Its type, as mutter recalculates it from the declared
    /// `_NET_WM_WINDOW_TYPE`, modality and a transient parent
    /// (`wmstate::recalc_type`).
    kind: wmstate::Type,
    /// The effective skip-taskbar and skip-pager (the client's hints plus
    /// what the type forces, `wmstate::skip_hints`): what the desktop was
    /// told, and what `_NET_WM_STATE` says.
    skip_taskbar: bool,
    skip_pager: bool,
    /// Whether showing the desktop hides it on GNOME's own Xwayland, as the
    /// window extension was last told (`SetShowDesktopHides`, E9b); `None`:
    /// not told (no feature, or the extension came back and is told again).
    desktop_hides: Option<bool>,
    /// The property as last written (`publish_state`).
    property: wmstate::Property,
    /// What it says of the maximised axes and of fullscreen: `wm`'s only
    /// from the configure on that carries them (`told`).
    told: told::Told,
    /// The roundtrip a report of the desktop that says other axes waits for
    /// (`told::ToldMark`).
    told_due: Option<wl_callback::WlCallback>,
    /// `_GTK_EDGE_CONSTRAINTS` as last written, and the compositor's edges.
    edges: csd::EdgeHint,
    /// `_NET_WM_ALLOWED_ACTIONS`: when mutter writes it and what it holds
    /// (`publish_allowed_actions`).
    allowed: wmstate::AllowedHint,
    /// What was asked of the compositor at map (`wmstate::at_map`) and is
    /// still to be answered, each request by its own configure
    /// (`wmstate::configured`).
    answers: wmstate::Answers,
    /// The state the client last asked for, (maximised on both axes,
    /// fullscreen): its pre-map one, then its own requests' (`clientmsg`). A
    /// configure in it before the first frame settles what the client drew
    /// for (v_firsthold, `configure_states`).
    asked: (bool, bool),
    /// The client's fullscreen requests (accepted at once, as mutter's are)
    /// that the compositor has not read yet: a `wl_display.sync` sent right
    /// before each ([`FullscreenMark`]), until its `done`. A configure that
    /// comes meanwhile was sent before the compositor had the request, so it
    /// does not undo it (`wmstate::configured`).
    fullscreen_due: Vec<wl_callback::WlCallback>,
    /// A fullscreen request (on or off) asked while a `SetMaximized` of the
    /// window was unanswered (E10): it goes to the compositor once the
    /// extension answered every one (`axes_answered`), so mutter reads it
    /// after it carried them out, in the order the client asked, as its own
    /// `_NET_WM_STATE` handler does (a fullscreen window cannot be maximised:
    /// window.c:6001-6006 `recalc_features`). The property has `on` at once;
    /// configures meanwhile do not undo it (`Configured::before`).
    fullscreen_after: Option<bool>,
    /// The first frame waits for the X window to have the size the
    /// compositor's first configure gave it (a window that opens maximised
    /// or fullscreen), so the desktop never shows the client's own size
    /// first: set when the bridge resized the X window and read its
    /// geometry back (its ConfigureNotify is then in the event queue),
    /// cleared once the X events are worked (`first_frames_sized`).
    first_size: bool,
    /// A maximise through the extension before the first frame (E10: a
    /// pre-map one-axis maximise, or a request before then): the axes asked
    /// (`Meta.MaximizeFlags`) and since when. The first frame waits, up to
    /// [`FIRST_AXES_HOLD`], for the compositor's configure that carries
    /// exactly those axes (`carries_axes`: one axis as its tiled edges), so
    /// the desktop never paints the client's own size, or a state the
    /// request undoes, first; an untiled configure (the extension's
    /// `set_maximize_flags` not applied yet) leaves it waiting. A request's
    /// wait also ends once the extension answered every `SetMaximized` and
    /// one roundtrip came back after that (`AxesMark`): every configure for
    /// them is in then, so axes no configure carried are not the desktop's
    /// (a request that takes the axes back has none to carry).
    first_axes: Option<(u32, Instant)>,
    /// The maximise axes asked of the desktop (E10, `maximize-axes`) that no
    /// report of the desktop has carried yet (`wmstate::AskedAxes`).
    axes: wmstate::AskedAxes,
    /// The client's own X size (border included, a client-side-decorated
    /// client's own shadow left out: `csd::without_shadow`) of a window that
    /// opened maximised or fullscreen, until a configure in none of the states the
    /// compositor sizes itself (maximised, fullscreen, tiled) was worked:
    /// what its first restore gives it back (`first_restore`).
    own_size: Option<(u16, u16)>,
    /// The compositor's recommended window geometry bounds (logical pixels,
    /// `xdg_toplevel.configure_bounds`, v4): its monitor's work area. Used
    /// once, for a shown window's first configure that asks for no size, as
    /// GNOME's own Xwayland clamps an over-tall window at manage.
    bounds: Option<(i32, i32)>,
    /// Whether the first configure was worked already: later bounds do not
    /// clamp the initial size again.
    bounds_used: bool,
    /// What the compositor carries out (`wm_capabilities`, v5), if it said.
    capabilities: Option<WmCapabilities>,
    /// The X size (border included) the bridge last configured the window
    /// to for a configure of the compositor's, and that request's sequence
    /// number, until the X server's ConfigureNotify for it (or a later one)
    /// is worked: `width`/`height` lag until then, and the next configure
    /// (of the same batch, typically) is compared with what X was told.
    resized: Option<((u16, u16), u64)>,
    /// The compositor's last size for the maximised and the fullscreen
    /// state (`StateSizes`).
    state_sizes: StateSizes,
    /// P1: a panel, toolbar, dialog or menu (or a modal window) that belongs
    /// to its client's main window, and waits for one to be shown.
    p1_grouped: bool,
    p1_waiting: bool,
    /// P2: how many times P2 moved the window back on the X screen.
    p2_moves: u8,
    /// An emulated RandR mode on this window's output: the monitor view.
    present: Option<Present>,
    /// The frame around the content (`NONE` = as 0.2.0), or the shadow a
    /// client-side-decorated window's client draws inside it (`csd`).
    frame: decor::FrameGeom,
    /// The window geometry size (logical) a title bar height change
    /// re-derives the content from (`reheader`): the last size that came
    /// from the desktop or from the client's own resize, never one a
    /// reheader made (`reheaded`), so a font change and its undo give the
    /// window its size back (GNOME's own Xwayland remembers it the same
    /// way). None until the first reheader.
    frame_target: Option<(i32, i32)>,
    /// The window geometry size the last reheader gave the window: a
    /// committed geometry of this size is the reheader's, not a new target.
    reheaded: Option<(i32, i32)>,
    /// What the frame may do (the section 5.1 decision), for the header and
    /// `_NET_FRAME_EXTENTS`.
    decision: decor::Decision,
    /// A client-side-decorated window's `_GTK_FRAME_EXTENTS`, cached: its
    /// shadow margins are the frame's resize border (`csd_edge`).  Cached so
    /// the pointer-motion edge cursor does not make an X round-trip per
    /// motion; refreshed on the property's PropertyNotify.
    csd: Option<[i32; 4]>,
    /// S changed under this client-side-decorated window and its client has
    /// not answered it (`csd`).
    rescaled: Option<csd::Rescaled>,
    /// Its client changed its shadow for a frame it is making: when it is
    /// worked without that frame's end (`csd::State::shadow_changed`).
    shadow_due: Option<Instant>,
    /// The serial of the last wl_pointer button press on this window's
    /// surface: `_GTK_SHOW_WINDOW_MENU` needs the press's input serial.
    press_serial: u32,
    /// The header, when framed (its own `wl_subsurface`).
    chrome: Option<frame::Chrome>,
    /// The window geometry last sent (always the whole parent surface, see
    /// [`geometry_update`]); `None` until the first buffer commit, which
    /// sends it, and always for the `-showscreen` window, which declares
    /// none ([`declares_geometry`]).
    window_geometry: Option<Geometry>,
    /// The client's last `_XWAYLAND_MAY_GRAB_KEYBOARD` (true: its keyboard
    /// grabs may take the desktop's shortcuts; mutter's
    /// `xwayland-may-grab-keyboard`, for as long as the window is shown),
    /// None before the first.
    may_grab_keyboard: Option<bool>,
    /// The keyboard-shortcuts inhibitor on this surface (`grabs`): one per
    /// surface and seat, while a granted active keyboard grab holds it.
    shortcuts: Option<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1>,
    /// The grant last told the extension for this window (`SetShortcutsInhibitGrant`),
    /// while it had the `shortcuts-inhibit` feature.
    grant_told: Option<bool>,
    /// The extension's last `ShortcutsGrant` for this window: `Some(true)` when
    /// the window's own process granted its grabs silently.
    grant_confirmed: Option<bool>,
    /// The extension refused the grant (`Failed` for `SetShortcutsInhibitGrant`):
    /// fall back to GNOME's dialog until it is available again.
    grant_failed: bool,
    /// Its S as committed and as the compositor has it (`livescale`).
    scales: livescale::SurfaceScale,
    /// The configure it has not acked yet (`configack`): a toplevel's ack
    /// goes with the commit that answers it.
    ack: configack::ConfigureAck,
    /// The bounded wait for the client to draw after a size/state configure
    /// (and, for a new window, for its first damage since the map).
    commit_hold: CommitHold,
    /// A toplevel's size limits: its client's or its size, and those the
    /// desktop has (`limits`).
    limits: Limits,
    /// P2: mutter's check-alive state for this toplevel (`ping`).
    ping: ping::Ping,
    /// `_NET_WM_SYNC_REQUEST_COUNTER` of this window and its frame messages
    /// (`framesync`).
    frame_sync: framesync::FrameSync,
    /// The newest drag configure a sync request paces: while the request is
    /// unanswered X is not resized again; the configure goes (with its own
    /// request) at the frame callback of the commit carrying the answered
    /// frame, or at the 1 s timeout (`framesync_frame_done`, `framesync_tick`).
    /// It goes with the side it arrived under (`Configured::dragged`),
    /// whatever ended the drag while it waited: the release, the focus lost.
    deferred_resize: Option<Configured>,
    /// The invisible first commit that places, shows and focuses this
    /// toplevel on the desktop while its sync counter freezes it before its
    /// first frame, as mutter does at map, so its transient can be centred on
    /// it and shown during the freeze (`commit_blank`): the window's real
    /// first frame replaces it.
    blank: Option<frame::Blank>,
}

impl Shown {
    /// The window's X size (border included) as the bridge last told the
    /// X server, where its ConfigureNotify has not been worked yet
    /// (`resized`), else as the X server has it.
    fn x_size(&self) -> (u16, u16) {
        self.resized
            .map_or((self.width, self.height), |(size, _)| size)
    }

    /// Frees the named window pixmap and the RENDER source picture made on
    /// it (the only two places that hold that picture).
    fn free_named(&mut self, x: &RustConnection) {
        if let Some(p) = self.source_picture.take() {
            let _ = x.render_free_picture(p);
        }
        if let Some(p) = self.pixmap.take() {
            let _ = x.free_pixmap(p);
        }
    }
}

/// Frees the RENDER destination pixmaps/pictures of a window's two slots
/// before their segment is detached or replaced.
fn free_copy_dst(x: &RustConnection, b: &mut Buffers) {
    for d in b.copy_dst.iter_mut() {
        if let Some(d) = d.take() {
            let _ = x.render_free_picture(d.picture);
            let _ = x.free_pixmap(d.pixmap);
        }
    }
}

/// `XWLBRIDGE_SHOW_COPY=cpu` forces the CPU copy path; anything else (or
/// unset) lets RENDER be used where the server has it.
fn show_copy_cpu(v: Option<&std::ffi::OsStr>) -> bool {
    v.is_some_and(|v| v.to_str() == Some("cpu"))
}

/// The RENDER formats the SHM copy path needs, or None when the server lacks
/// one of them: direct formats with the wl_shm channel layout (the masks
/// AND the shifts; a8b8g8r8, x8b8g8r8 and b8g8r8a8 have the same masks).
fn copy_formats_from(rf: &render::QueryPictFormatsReply) -> Option<CopyFormats> {
    // an 8-bit channel at `shift`, or (None) no channel: a zero mask
    let channel = |shift: u16, mask: u16, want: Option<u16>| match want {
        Some(want) => shift == want && mask == 0xff,
        None => mask == 0,
    };
    // the first direct format of `depth` with alpha at `alpha` and red,
    // green and blue at `rgb`
    let find = |depth: u8, alpha: Option<u16>, rgb: Option<(u16, u16, u16)>| {
        rf.formats
            .iter()
            .find(|f| {
                let d = &f.direct;
                f.type_ == render::PictType::DIRECT
                    && f.depth == depth
                    && channel(d.alpha_shift, d.alpha_mask, alpha)
                    && channel(d.red_shift, d.red_mask, rgb.map(|c| c.0))
                    && channel(d.green_shift, d.green_mask, rgb.map(|c| c.1))
                    && channel(d.blue_shift, d.blue_mask, rgb.map(|c| c.2))
            })
            .map(|f| f.id)
    };
    Some(CopyFormats {
        argb: find(32, Some(24), Some((16, 8, 0)))?,
        xrgb: find(24, None, Some((16, 8, 0)))?,
        a8: find(8, Some(0), None)?,
    })
}

/// `-showscreen`: a window of the X screen, composited onto the canvas.
struct Member {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    depth: u8,
    format: u32,
    damage: u32,
    pixmap: Option<u32>,
    picture: Option<u32>,
    override_redirect: bool,
    no_input: bool,
    /// As [`Shown::may_grab_keyboard`].
    may_grab_keyboard: Option<bool>,
}

struct Canvas {
    pixmap: u32,
    picture: u32,
    members: HashMap<Window, Member>,
    /// Bottom to top, as last queried.
    order: Vec<Window>,
    restacked: bool,
    /// Picture formats by visual, and the 32-bit one.
    formats: HashMap<u32, u32>,
    /// The X window the reverse keyboard types into.
    focus: Option<Window>,
    /// Surface pixels per X pixel.
    scale: f64,
}

/// The pointer lock of mouse-look.
struct Lock {
    locked: zwp_locked_pointer_v1::ZwpLockedPointerV1,
    window: Window,
    /// The compositor's `locked` came: relative motion is live.
    active: bool,
    /// The lock was asked for and `locked` has not come yet.
    pending: bool,
    /// When the lock was asked for (the pending bound).
    since: Instant,
    /// Taken for a client's confining pointer grab (rather than for a warp
    /// of a hidden pointer): it ends when the grab does.
    grab: bool,
    /// Sub-pixel motion not sent yet.
    rest: (f64, f64),
    /// The X pointer position as last seen or set by a relative step.
    pos: Option<(i16, i16)>,
}

impl Lock {
    fn emulation(&self) -> Emulation {
        if self.active {
            Emulation::Active
        } else if self.pending {
            Emulation::Pending
        } else {
            Emulation::None
        }
    }
}

struct CursorImage {
    surface: wl_surface::WlSurface,
    buffer: Option<(wl_shm_pool::WlShmPool, wl_buffer::WlBuffer)>,
    /// The hotspot in surface (logical) pixels (`cursorimg::Layout::hot`).
    hot: (i32, i32),
    /// The buffer scale of the committed buffer (1 until a scale is sent).
    scale: u32,
    /// The last visible X image, kept to commit it again when S changes.
    image: Option<cursorimg::XCursor>,
    serial: u32,
    blank: bool,
}

/// `-showwindows`' window sync with the desktop, through the bundled GNOME
/// Shell extension `xwlbridge-windows@xwlbridge` (`winsync`;
/// docs/extension.md). Everything it changes
/// happens only while the extension is `available`; otherwise (no
/// extension, an old one, the lock screen, a build without `gnome`, or
/// `XWLBRIDGE_WINDOWS_EXTENSION=off`) the bridge behaves as 0.1.2. Window
/// state syncs whenever it is available; geometry only while the layout
/// fits too (`on`; `winsync::Reach`).
struct Sync {
    client: winsync::bus::Client,
    /// The requests sent, in order (tests: they observe what the bridge
    /// tells the desktop without a bus).
    #[cfg(test)]
    sent: Vec<winsync::Request>,
    /// The show each of `sent` went with (the same length; 0: a request
    /// about no window).
    #[cfg(test)]
    sent_shows: Vec<winsync::Show>,
    /// The requests not sent because their window has no current show
    /// (`tell`).
    #[cfg(test)]
    unsent: Vec<winsync::Request>,
    /// The extension is there and compatible: window state (keep-above,
    /// attention, activation) syncs (`State::state_synced`).
    available: bool,
    /// The geometry sync is on: `available`, and the X screen holds the
    /// desktop's monitor layout one to one (`winsync::layout_fits`;
    /// `State::synced`).
    on: bool,
    /// The desktop's monitors as last reported (None: not yet).
    monitors: Option<Vec<winsync::MonitorInfo>>,
    /// S: X pixels = logical pixels x this (design section 4). 1 with HiDPI
    /// off or an unscaled desktop.
    scale: u32,
    /// The desktop's monitors were asked for (`GetMonitors` sent) and
    /// have not answered yet.
    monitors_asked: bool,
    /// The extension has `GetWorkArea` (its `work-area` feature).
    work_area: bool,
    /// The extension's features (`Features`), as it last came; kept while
    /// it is away (the desktop keeps what it did).
    features: Vec<String>,
    /// The desktop's work area across its monitors, as last reported.
    work_area_value: Option<winsync::Rect>,
    /// The desktop's workspaces, as last reported (`GetWorkspaces`).
    workspaces: Option<winsync::Workspaces>,
    /// They were asked for with a new layout: `workspaces` has the work
    /// areas of the one before.
    workspaces_due: bool,
    /// How many `_GTK_WORKAREAS_D<i>` properties were last published, so a
    /// shrinking workspace list deletes the stale ones.
    workspace_slots: usize,
    /// The mirror as last written, so that nothing is written twice: the
    /// number of workspaces, `_NET_CURRENT_DESKTOP` and the names (None:
    /// nothing is on the root), ...
    workspaces_said: Option<(u32, Option<u32>, Vec<u8>)>,
    /// ... and the work areas, `_NET_WORKAREA` and each `_GTK_WORKAREAS_D<i>`
    /// (None: not on the root).
    workspace_areas: Option<(Vec<u32>, Vec<Vec<u32>>)>,
    /// The workspace mirror published the root's workspace properties, so
    /// the no-feature path retires only what the mirror wrote (and leaves
    /// the single `_NET_WORKAREA` path as it was).
    workspaces_published: bool,
    /// An out-of-range workspace request was logged once (later ones are
    /// ignored silently, as mutter ignores them).
    workspace_refused: bool,
    /// The desktop has published `_NET_CURRENT_DESKTOP`: mutter leaves it
    /// unset until the first workspace switch (measured on GNOME 50.1), so
    /// the mirror writes it only once the active workspace changes.
    current_desktop: bool,
    /// The root's `_NET_SHOWING_DESKTOP` as the mirror last wrote it
    /// (feature `showing-desktop`): written only when it changes, as mutter
    /// writes it only on `showing-desktop-changed`.
    showing_desktop: Option<bool>,
    /// Why the layout keeps the sync off, as last logged.
    layout_why: Option<String>,
    /// The order stamp of the stacking order in `order`.
    order_stamp: Option<u32>,
    geo: winsync::Geometry,
    gate: winsync::RaiseGate,
    layers: winsync::Layers,
    below: winsync::Below,
    attention: winsync::Attention,
    /// The newest state report (`Changed`) taken per window.
    stamps: winsync::StateStamps,
    /// The desktop's stacking order of our shown windows, bottom to top.
    order: Vec<Window>,
    /// The desktop's true stacking order (the extension's `Stacking`),
    /// hidden windows at their real position.
    stacking: Vec<Window>,
    /// The order stamp of the stacking order in `stacking`.
    stacking_stamp: Option<u32>,
    /// Our last restack of each X window, until it is seen back or a later
    /// restack is (window -> the request's sequence number;
    /// `State::own_restack`).
    stack_echo: HashMap<Window, u64>,
    /// When each window's last MoveResize went, and the windows whose next
    /// one waits for its pacing time (`winsync::send_due`).
    sent_at: HashMap<Window, Instant>,
    due: HashMap<Window, Instant>,
    /// The opacity last told the extension per window, when it went, and
    /// the windows whose next one waits for the next frame (one update per
    /// window per frame, `winsync::send_due`).
    opacity_sent: HashMap<Window, u8>,
    opacity_sent_at: HashMap<Window, Instant>,
    opacity_due: HashMap<Window, Instant>,
    /// The desktop's geometry reports that wait for the layout they are in
    /// (after a `MonitorsChanged`, until `GetMonitors` answers).
    layout: winsync::LayoutGate<Held>,
    /// Windows whose state a `NoSuchWindow` failure retold in this burst:
    /// a second failure before the desktop's next word does not retell
    /// them again.
    retried: HashSet<Window>,
    /// What waits for the extension while it is away (`AfterReturn::Waits`),
    /// in the order it is told then.
    waiting: Vec<winsync::Request>,
    /// v_tagreuse: the show number in each shown toplevel's tag
    /// (`State::tag`, `winsync::tag`; removed when the window is hidden,
    /// `State::sync_forget`): every request names its window's current show,
    /// and a report about an earlier show of the same XID is dropped
    /// (`State::current_show_report`).
    shows: HashMap<Window, winsync::Show>,
}

/// A desktop geometry report that waits for its layout
/// (`winsync::LayoutGate`).
enum Held {
    /// A `Changed`'s rectangle (its state bits were taken at once).
    Geometry {
        xid: Window,
        /// The show it is about (v_tagreuse: dropped when the window has
        /// been shown again while it waited, `State::take_held`).
        show: winsync::Show,
        rect: Rect,
        flags: u32,
        wire: u32,
    },
    /// A MoveResize's reply or a resync's rectangles.
    Event(winsync::Event),
}

impl Sync {
    /// Tells the extension `r` (and, in tests, remembers it), addressed to
    /// its window's current show (v_tagreuse). A request about a window with
    /// no current show (hidden, never shown as a toplevel, or a popup, which
    /// the extension never tracks) is not sent: no desktop window is that
    /// window, and nobody waits for its answer (a MoveResize's or
    /// SetMaximized's waiter goes with the window, `sync_forget`). Without
    /// this an earlier show's closing desktop window, or a pending entry that
    /// a later show of the XID would claim, could take it. What only has to be
    /// told once waits while the extension is away, a window's newest of each
    /// kind (`AfterReturn::Waits`).
    fn tell(&mut self, r: winsync::Request) {
        if !self.available && r.after_return() == winsync::AfterReturn::Waits {
            let kind = std::mem::discriminant(&r);
            self.waiting
                .retain(|o| o.xid() != r.xid() || std::mem::discriminant(o) != kind);
            self.waiting.push(r);
            return;
        }
        let show = match r.xid() {
            None => 0,
            Some(x) => match self.shows.get(&x) {
                Some(&show) => show,
                None => {
                    #[cfg(test)]
                    self.unsent.push(r);
                    return;
                }
            },
        };
        #[cfg(test)]
        {
            self.sent.push(r.clone());
            self.sent_shows.push(show);
        }
        self.client.send(r, show);
    }

    /// Whether the extension has `feature` (its `Features`).
    fn has(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    /// The desktop's monitors: the sync follows the layout, on or off (A).
    fn got_monitors(
        &mut self,
        list: Vec<winsync::MonitorInfo>,
        screen: (u16, u16),
        hidpi: bool,
    ) -> Turn {
        let scale = scale_for(&list, hidpi);
        let scale_changed = scale != self.scale;
        if scale_changed {
            crate::log!(
                "-showwindows: HiDPI: X space = logical x {scale} (was {})",
                self.scale
            );
            self.scale = scale;
            self.geo.set_scale(scale);
            // an S change is a screen reconfiguration: even if the sync was
            // on, go through a full turn so every window is resynced
            self.on = false;
        }
        let fits = winsync::layout_fits(&list, screen, scale);
        self.monitors = Some(list);
        self.monitors_asked = false;
        let turn = self.follow(fits);
        if scale_changed && turn == Turn::AsIs {
            // the new layout does not fit yet (the X screen is still being
            // resized): tell the caller to turn the sync off cleanly
            Turn::Off
        } else {
            turn
        }
    }

    /// Asks for the desktop's monitors (one request at a time: the answer
    /// to the first is as new as the layout), and for its workspaces, whose
    /// work areas are the layout's: mutter tells of them only later
    /// (display.c, `set_work_area_later_func`).
    fn ask_monitors(&mut self) {
        if !self.available {
            return;
        }
        if !self.monitors_asked {
            self.monitors_asked = true;
            self.tell(Request::GetMonitors);
        }
        if self.has("workspaces") {
            self.workspaces_due = true;
            self.tell(Request::GetWorkspaces);
        }
        if self.work_area {
            self.tell(Request::GetWorkArea);
        }
    }

    /// `_NET_WORKAREA`'s rectangle (see `work_area`).
    fn work_area(&self, screen: (u16, u16)) -> Option<winsync::Rect> {
        let monitors = self.monitors.as_deref()?;
        let area = match (self.work_area, self.work_area_value) {
            (true, Some(r)) => r,
            _ => monitors.iter().find(|m| m.primary)?.work_area,
        };
        // the layout is logical (the extension's space); the X screen is logical x S
        let logical = self.geo.space().to_desk(winsync::Rect::new(
            0,
            0,
            i32::from(screen.0),
            i32::from(screen.1),
        ));
        Some(work_area(
            monitors,
            Some(area),
            (logical.w as u16, logical.h as u16),
        ))
    }

    /// The layout the desktop's monitors make on the X screen: the sync
    /// goes on or off accordingly (a reason to keep it off is logged when
    /// it changes).
    fn follow(&mut self, fits: Result<(), String>) -> Turn {
        match &fits {
            Ok(()) => self.layout_why = None,
            Err(why) => {
                if self.layout_why.as_ref() != Some(why) {
                    crate::log!(
                        "-showwindows: no geometry sync with the desktop ({why}): window positions and sizes keep the 0.1.2 behaviour; window state still follows the desktop"
                    );
                    self.layout_why = Some(why.clone());
                }
            }
        }
        match (fits.is_ok(), self.on) {
            (true, false) => Turn::On,
            (false, true) => Turn::Off,
            _ => Turn::AsIs,
        }
    }
}

/// S for the desktop's monitors `list`: the largest scale rounded up, or 1
/// with HiDPI off.
fn scale_for(list: &[winsync::MonitorInfo], hidpi: bool) -> u32 {
    if hidpi { winsync::hidpi_scale(list) } else { 1 }
}

/// Whether configure `i` of `resize` (window, size, in the order the
/// compositor sent them in one dispatch) is followed by a newer one of the
/// same window: only the newest counts, as a client answers the last
/// configure. Taking each in turn resized X to the first of a maximise and
/// its restore within a frame, and the restore was then compared with X's
/// size from before the maximise (its ConfigureNotify not read yet), so the
/// X window stayed maximised in size while the desktop restored it.
fn superseded(resize: &[(Window, i32, i32)], i: usize) -> bool {
    resize
        .get(i)
        .is_some_and(|&(w, ..)| resize[i + 1..].iter().any(|&(x, ..)| x == w))
}

/// For each of one batch's toplevel configures (in the order they came),
/// whether it may decide its window's X size: no later configure of the same
/// window asks for a size (`Configured::asks`, [`superseded`] among those
/// that ask). The root's (`-showscreen`) take no part.
fn decides_size(configures: &[Configured], root: Window) -> Vec<bool> {
    let asked: Vec<(Window, i32, i32)> = configures
        .iter()
        .filter(|c| c.asks && c.window != root)
        .map(|c| (c.window, c.size.0, c.size.1))
        .collect();
    let mut k = 0;
    configures
        .iter()
        .map(|c| {
            if c.window == root {
                false
            } else if c.asks {
                k += 1;
                !superseded(&asked, k - 1)
            } else {
                !asked[k..].iter().any(|&(x, ..)| x == c.window)
            }
        })
        .collect()
}

/// `_NET_WORKAREA`: the desktop's work area `area` (what the desktop
/// says, or the primary monitor's), as far as the X screen.
///
/// A work area is one rectangle, and the work areas of two monitors need
/// not make one (the top bar takes a band off one of them: the other's
/// work area sticks out above it). When the area does not hold the work
/// area of every monitor whose work area is not the whole of it, it is the
/// smallest rectangle holding them all instead.
fn work_area(
    monitors: &[winsync::MonitorInfo],
    area: Option<winsync::Rect>,
    screen: (u16, u16),
) -> winsync::Rect {
    let mut r = match area {
        Some(r) => r,
        None => return winsync::Rect::new(0, 0, 0, 0),
    };
    // (every monitor whose work area is not the whole of it: one that is takes nothing off the work area)
    for m in monitors.iter().filter(|m| m.work_area != m.rect) {
        if !covers(r, m.work_area) {
            r = union(r, m.work_area);
        }
    }
    let (sw, sh) = (i32::from(screen.0), i32::from(screen.1));
    let (x, y) = (r.x.clamp(0, sw), r.y.clamp(0, sh));
    let (w, h) = ((r.x + r.w).min(sw) - x, (r.y + r.h).min(sh) - y);
    winsync::Rect::new(x, y, w.max(0), h.max(0))
}

/// `_NET_DESKTOP_NAMES`' bytes: every name as UTF-8 followed by NUL, as
/// mutter writes it (an empty name is one NUL; a non-ASCII name keeps its
/// UTF-8 bytes).
fn desktop_names_bytes(names: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for name in names {
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    out
}

/// A window's `_NET_WM_DESKTOP`: its workspace index, or `0xFFFFFFFF` on
/// every workspace (`ALL_WORKSPACES`, which is that sentinel's `i32` -1).
fn desktop_index(workspace: i32) -> u32 {
    u32::try_from(workspace).unwrap_or(winsync::ALL_WORKSPACES as u32)
}

/// The workspace mirror's X-pixel rectangles: `_NET_WORKAREA` (one per
/// workspace, flattened) and each workspace's `_GTK_WORKAREAS_D<i>` (one per
/// monitor, flattened).
fn workspace_area_properties(
    ws: &winsync::Workspaces,
    space: winsync::Space,
) -> (Vec<u32>, Vec<Vec<u32>>) {
    let mut areas = Vec::with_capacity(ws.list.len() * 4);
    let mut per_workspace = Vec::with_capacity(ws.list.len());
    for w in &ws.list {
        let area = space.to_x(w.area);
        areas.extend_from_slice(&[area.x as u32, area.y as u32, area.w as u32, area.h as u32]);
        let mut per_monitor = Vec::with_capacity(w.monitors.len() * 4);
        for m in &w.monitors {
            let m = space.to_x(*m);
            per_monitor.extend_from_slice(&[m.x as u32, m.y as u32, m.w as u32, m.h as u32]);
        }
        per_workspace.push(per_monitor);
    }
    (areas, per_workspace)
}

/// The `_GTK_WORKAREAS_D<i>` indices to delete: from the new count `n` up to
/// the number published before.
fn stale_workspace_slots(n: usize, published: usize) -> std::ops::Range<usize> {
    n..published.max(n)
}

/// Whether `a` holds the whole of `b`.
fn covers(a: winsync::Rect, b: winsync::Rect) -> bool {
    a.x <= b.x && a.y <= b.y && a.x + a.w >= b.x + b.w && a.y + a.h >= b.y + b.h
}

/// The smallest rectangle holding both.
fn union(a: winsync::Rect, b: winsync::Rect) -> winsync::Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x + a.w).max(b.x + b.w);
    let bottom = (a.y + a.h).max(b.y + b.h);
    winsync::Rect::new(x, y, right - x, bottom - y)
}

/// What the layout asks of the sync.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Turn {
    On,
    Off,
    AsIs,
}

/// What carrying out a hint of `_NET_SUPPORTED` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Needs {
    /// The bridge alone, as the engine display's window manager: what 0.1.2
    /// carries out, xdg-shell's maximise and fullscreen, xdg_dialog_v1's
    /// modal, and the desktop's focus (xdg_toplevel's `activated`).
    Bridge,
    /// The bridge's own decorations (frames).
    Decorations,
    /// Window state with the desktop: the extension is there
    /// (`Reach::state`, whether or not the layout fits: winstate audit C1)
    /// and has this feature.
    Extension(&'static str),
    /// The extension has this feature, or xdg_activation_v1 carries it when
    /// the extension is absent or disabled.
    Activation(&'static str),
    /// The work-area properties, while they are published (geometry:
    /// `publish_work_area` keeps them only while the geometry sync is on).
    WorkArea,
    /// The SYNC extension is on the engine display (`framesync`).
    Sync,
}

/// What the bridge carries out now, for `_NET_SUPPORTED`.
#[derive(Clone, Copy, Debug, Default)]
struct Carries<'a> {
    decorations: bool,
    reach: winsync::Reach,
    /// The extension's features (`Features`), as it last came.
    features: &'a [String],
    work_area: bool,
    /// xdg_activation_v1 is bound.
    activation: bool,
    /// The engine display has the SYNC extension.
    sync: bool,
}

impl Carries<'_> {
    fn carries(&self, needs: Needs) -> bool {
        match needs {
            Needs::Bridge => true,
            Needs::Decorations => self.decorations,
            Needs::Extension(f) => self.reach.state && self.features.iter().any(|x| x == f),
            Needs::Activation(f) => {
                self.activation || (self.reach.state && self.features.iter().any(|x| x == f))
            }
            Needs::WorkArea => self.work_area,
            Needs::Sync => self.sync,
        }
    }
}

/// `_NET_SUPPORTED`'s rows: every hint the bridge announces, with what
/// carrying it out takes. This table is the one owner of the root's
/// `_NET_SUPPORTED`: a change that carries out another hint adds its row
/// here, in the same change as the code that does it, so the property never
/// announces what nothing carries out (an extension feature that is absent,
/// for a 0.4 bridge on an older extension, leaves its hints out).
fn supported_rows(a: &Atoms) -> Vec<(u32, Needs)> {
    use Needs::{Activation, Bridge, Decorations, Extension, Sync, WorkArea};
    vec![
        (a.net_supported, Bridge),
        (a.net_supporting_wm_check, Bridge),
        (a.gtk_frame_extents, Bridge),
        (a.net_wm_name, Bridge),
        (a.net_wm_moveresize, Bridge),
        (a.gtk_show_window_menu, Bridge),
        // the edges of an xdg_toplevel configure (its tiled and constrained
        // states), as mutter lists and writes it (`csd`)
        (a.gtk_edge_constraints, Bridge),
        (a.net_wm_state, Bridge),
        (a.net_wm_state_max_vert, Bridge),
        (a.net_wm_state_max_horz, Bridge),
        (a.net_wm_state_fullscreen, Bridge),
        (a.net_wm_state_modal, Bridge),
        // the desktop's focus is xdg_toplevel's `activated` state, which
        // mutter, KWin, sway and weston all send; a compositor that never
        // sent it would leave every window unfocused here (GTK 3:
        // `:backdrop`)
        (a.net_wm_state_focused, Bridge),
        // W10: the allowed actions follow mutter's features; BELOW and
        // CHANGE_DESKTOP need the extension features that carry them out
        (a.net_wm_allowed_actions, Bridge),
        (a.net_wm_action_move, Bridge),
        (a.net_wm_action_resize, Bridge),
        (a.net_wm_action_minimize, Bridge),
        (a.net_wm_action_maximize_horz, Bridge),
        (a.net_wm_action_maximize_vert, Bridge),
        (a.net_wm_action_fullscreen, Bridge),
        (a.net_wm_action_close, Bridge),
        (a.net_wm_action_change_desktop, Extension("workspace")),
        (a.net_wm_action_above, Bridge),
        (a.net_wm_action_below, Extension("below")),
        // W7: HIDDEN follows the desktop's report (the window extension's
        // `hidden` feature); without it the bridge cannot know a minimise
        (a.net_wm_state_hidden, Extension("hidden")),
        (a.net_frame_extents, Decorations),
        (a.net_request_frame_extents, Decorations),
        // S8: an extended sync counter's frame messages, which mutter lists
        // (a GTK 3 client then waits for FRAME_DRAWN before its next frame);
        // _NET_WM_SYNC_REQUEST and _NET_WM_SYNC_REQUEST_COUNTER are not on
        // its list (atomnames.h, "Oddities"), and so not on the bridge's
        (a.net_wm_frame_drawn, Sync),
        (a.net_wm_frame_timings, Sync),
        (a.net_active_window, Activation("activate")),
        // W12: both lists and the pager's close/restack requests are the
        // bridge's own; the lists are truthful even without the extension
        // (X's own stacking), the restack waits for the desktop's authority
        (a.net_client_list, Bridge),
        (a.net_client_list_stacking, Bridge),
        // P2: the window is pinged and the shell's own "not responding"
        // dialog and Force Quit are carried out by the extension
        (a.net_wm_ping, Extension("not-responding")),
        (a.net_close_window, Bridge),
        (a.net_restack_window, Bridge),
        (a.net_wm_state_above, Extension("above")),
        // E12: keep-below is carried out by the window extension's `SetBelow`
        (a.net_wm_state_below, Extension("below")),
        // E8/W4: STICKY mirrors on_all_workspaces_requested through the
        // window extension's `Stick`
        (a.net_wm_state_sticky, Extension("sticky")),
        // W6/E2: skip-taskbar is carried out by the window extension
        // (`SetSkipTaskbar`, and the initial state); skip-pager alone stays
        // the property's, as the shell ignores it
        (a.net_wm_state_skip_taskbar, Extension("skip-taskbar")),
        (
            a.net_wm_state_demands_attention,
            Activation("demands-attention"),
        ),
        // p2/int publishes the per-monitor D0 variant; keep the old name
        // advertised too (both are work-area atoms)
        (a.net_workarea, WorkArea),
        (a.gtk_workareas, WorkArea),
        (a.gtk_workareas_d0, WorkArea),
        // E7: the workspace mirror's root properties and each window's
        // desktop, carried out by the extension's `GetWorkspaces` mirror
        (a.net_wm_desktop, Extension("workspaces")),
        (a.net_number_of_desktops, Extension("workspaces")),
        (a.net_current_desktop, Extension("workspaces")),
        (a.net_desktop_names, Extension("workspaces")),
        (a.net_desktop_geometry, Extension("workspaces")),
        (a.net_desktop_viewport, Extension("workspaces")),
        // E9/W13: the active workspace's show-desktop flag, carried out by
        // the extension's `GetWorkspaces` (a show-desktop request from an X
        // client is not: mutter 50.1 exports no way to show the desktop)
        (a.net_showing_desktop, Extension("showing-desktop")),
    ]
}

/// `_NET_SUPPORTED` for what the bridge carries out now (`c`): the rows of
/// `supported_rows` whose needs are met.
fn supported(a: &Atoms, c: Carries<'_>) -> Vec<u32> {
    supported_rows(a)
        .into_iter()
        .filter(|(_, needs)| c.carries(*needs))
        .map(|(atom, _)| atom)
        .collect()
}

fn lo32(v: u64) -> u32 {
    framesync::lo(v)
}

fn hi32(v: u64) -> u32 {
    framesync::hi(v)
}

/// `XWLBRIDGE_WINDOWS_EXTENSION=off` (what `xwlbridge-ctl run` exports for
/// the setting `extension=off`) turns the window sync off.
fn sync_turned_off(v: Option<&str>) -> bool {
    v.is_some_and(|v| v.trim().eq_ignore_ascii_case("off"))
}

/// Starts the window sync's D-Bus client, unless it is turned off or cannot
/// work here (each case is logged; the bridge then keeps the 0.1.2
/// behaviour).
fn start_sync(display: u32, tags: bool) -> Option<Sync> {
    let keep = "windows keep the 0.1.2 behaviour";
    if sync_turned_off(std::env::var("XWLBRIDGE_WINDOWS_EXTENSION").ok().as_deref()) {
        crate::log!("-showwindows: window sync with the desktop is off (extension=off): {keep}");
        return None;
    }
    if !tags {
        crate::log!(
            "-showwindows: no window sync with the desktop (the compositor has no xdg_toplevel_tag_manager_v1): {keep}"
        );
        return None;
    }
    match winsync::bus::Client::spawn(display) {
        Ok(client) => Some(Sync {
            client,
            #[cfg(test)]
            sent: Vec::new(),
            #[cfg(test)]
            sent_shows: Vec::new(),
            #[cfg(test)]
            unsent: Vec::new(),
            available: false,
            on: false,
            monitors: None,
            scale: 1,
            monitors_asked: false,
            work_area: false,
            features: Vec::new(),
            work_area_value: None,
            workspaces: None,
            workspaces_due: false,
            workspace_slots: 0,
            workspaces_said: None,
            workspace_areas: None,
            workspaces_published: false,
            workspace_refused: false,
            current_desktop: false,
            showing_desktop: None,
            layout_why: None,
            order_stamp: None,
            geo: winsync::Geometry::new(),
            gate: winsync::RaiseGate::new(),
            layers: winsync::Layers::new(),
            below: winsync::Below::new(),
            attention: winsync::Attention::new(),
            stamps: winsync::StateStamps::new(),
            order: Vec::new(),
            stacking: Vec::new(),
            stacking_stamp: None,
            stack_echo: HashMap::new(),
            sent_at: HashMap::new(),
            due: HashMap::new(),
            opacity_sent: HashMap::new(),
            opacity_sent_at: HashMap::new(),
            opacity_due: HashMap::new(),
            layout: winsync::LayoutGate::new(),
            retried: HashSet::new(),
            waiting: Vec::new(),
            shows: HashMap::new(),
        }),
        Err(e) => {
            crate::log!("-showwindows: no window sync with the desktop ({e}): {keep}");
            None
        }
    }
}

/// The synthetic ConfigureNotify an X window manager sends after moving or
/// resizing a client's window (ICCCM 4.1.5): `w`'s geometry in root
/// coordinates (`x`, `y` the outer corner; `width`, `height` inside the
/// border).
fn synthetic_configure(
    w: Window,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    border: u16,
) -> ConfigureNotifyEvent {
    let i16_of = |v: i32| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    let u16_of = |v: u32| v.min(u32::from(u16::MAX)) as u16;
    ConfigureNotifyEvent {
        response_type: CONFIGURE_NOTIFY_EVENT,
        sequence: 0,
        event: w,
        window: w,
        above_sibling: x11rb::NONE,
        x: i16_of(x),
        y: i16_of(y),
        width: u16_of(width),
        height: u16_of(height),
        border_width: border,
        override_redirect: false,
    }
}

/// The RENDER picture formats the SHM copy path needs, found in the server's
/// `QueryPictFormats` by depth and channel masks.
#[derive(Clone, Copy, Debug)]
struct CopyFormats {
    /// depth 32, eight bits per channel plus alpha (wl_shm ARGB8888).
    argb: render::Pictformat,
    /// depth 24, eight bits per channel, no alpha (wl_shm XRGB8888).
    xrgb: render::Pictformat,
    /// depth 8, alpha only (the corner masks).
    a8: render::Pictformat,
}

/// An SHM pixmap and the picture made on it.
#[derive(Clone, Copy, Debug)]
struct CopyDst {
    pixmap: u32,
    picture: u32,
}

/// The two bottom-corner masks of one radius: bottom left and bottom right.
#[derive(Default, Debug)]
struct CornerMask {
    left: Option<CopyDst>,
    right: Option<CopyDst>,
}

/// Counters for the damage testbed: the X image bytes read, the X and
/// wl_surface damage areas, and the number of GetImage requests.
#[derive(Default, Debug, Clone, Copy)]
struct PaintStats {
    image_bytes: u64,
    image_requests: u64,
    x_damage_area: u64,
    damage_area: u64,
    frames: u64,
    /// Every blocking reply in `try_paint` (image reads, the one RENDER sync,
    /// geometry and mask creation).
    sync_replies: u64,
    /// Slot bytes the CPU path writes (the reallocation clear excluded).
    cpu_bytes: u64,
    /// Corner-mask Composite requests.
    mask_requests: u64,
    /// Time spent in `try_paint`.
    paint_ns: u64,
}

/// An `xdg_activation_token_v1` asked for a shown window: the surface it
/// will activate, and the X window to check is still shown when its `done`
/// comes (a token used on a destroyed surface is a protocol error, and one
/// connection carries every window).
struct ActivationTarget {
    window: Window,
    surface: wl_surface::WlSurface,
}

/// How long a generated entry's icon is trusted before `_NET_WM_ICON` is
/// read again (Electron and Chromium rewrite it for badge counts, and each
/// new icon is a file, an entry and a rescan of GNOME's). The last change
/// within that time is read when it is over (`icon_rechecks`).
const GENERATED_ICON_RECHECK: Duration = Duration::from_secs(60);

/// What [`State::ensure_generated_desktop`] did: the outcome, the entry's
/// path and the contents it has (or would have had) now.
struct GeneratedWrite {
    outcome: identity::WriteOutcome,
    path: PathBuf,
    contents: String,
}

/// A generated entry's icon, as the bridge last wrote it.
struct DesktopIcon {
    /// [`identity::NetWmIcon::hash`] of the pixels, or None when the window
    /// had no icon.
    hash: Option<u64>,
    /// The PNG [`identity::write_icon`] wrote, when there is one.
    path: Option<PathBuf>,
    /// When the icon was last read (a minute passes before the next read).
    checked: Instant,
}

impl DesktopIcon {
    /// Until when it stays, whatever the window's icon is by then (None: there
    /// is none yet, so the first one is taken at once).
    fn kept_until(&self) -> Option<Instant> {
        self.hash.map(|_| self.checked + GENERATED_ICON_RECHECK)
    }
}

struct State {
    x: RustConnection,
    root: Window,
    screen: (u16, u16),
    /// HiDPI (S from the desktop's monitors) is enabled (`-nohidpi` / `hidpi=off` turns it off).
    hidpi: bool,
    devs: Devices,
    atoms: Atoms,
    resource_mask: u32,
    /// The X server offers SHAPE (shaped shown windows are masked; a server
    /// without it shows them as rectangles, as before).
    shape: bool,
    compositor: Option<wl_compositor::WlCompositor>,
    /// How our wl_surfaces are made: each one through it, above the floor
    /// the compositor's globals call for (`surfaces`).
    surfaces: surfaces::Surfaces,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    /// The queue xdg_wm_base's pings are answered on (`spawn_pinger`).
    ping_qh: QueueHandle<Pinger>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// The desktop's keymap on the reverse keyboards (`keymap`).
    keymap: keymap::Keymaps,
    /// The desktop's layout group and lock state on them (`kbdstate`).
    kbd_state: kbdstate::KbdState,
    /// The desktop's key repeat rate and delay on them (`repeat`), as last heard.
    repeat: Option<repeat::Repeat>,
    /// A key-repeat request failed once (warned; later failures are only logged with -verbose).
    repeat_failed: bool,
    /// Where the desktop's active layout goes when it changes (the backend,
    /// whose core keyboard holds that layout alone).
    report_group: Box<dyn Fn(u32) + Send>,
    constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    relative_manager: Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
    /// Mouse-look's relative pointer: it lives with wl_pointer, not with a
    /// lock, so deltas are there before the lock becomes active (Xwayland
    /// keeps one for the whole life of its wl_pointer).
    relative_pointer: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    /// The compositor's outputs, for fullscreening on a specific monitor.
    outputs: Vec<Output>,
    /// wp_presentation, when the compositor offers it: commit-to-presentation
    /// latency of the emulated-mode frames (`XWLBRIDGE_PRESENT_STATS=1`).
    presentation: Option<wp_presentation::WpPresentation>,
    present_stats: bool,
    present_latency: HashMap<Window, Vec<u64>>,
    /// `wp_fractional_scale_manager_v1` (the compositor may not offer it).
    fractional_manager: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    dialogs: Option<xdg_wm_dialog_v1::XdgWmDialogV1>,
    /// zwp_keyboard_shortcuts_inhibit_manager_v1: an active keyboard grab a
    /// shown window is granted makes an inhibitor on its surface (`grabs`).
    shortcuts_manager:
        Option<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1>,
    /// The active keyboard grabs of the X clients, one per client (`grabs`).
    keyboard_grabs: grabs::KeyboardGrabs,
    /// The active confining pointer grabs, one per client (`confine`).
    confines: confine::Confines,
    /// The pointer confinement in force (`confine`).
    confined: Option<confine::Confined>,
    /// The master keyboards, from one XIQueryDevice (`grabs`); None: not asked.
    master_keyboards: Option<std::collections::HashSet<u16>>,
    /// Warned that the compositor has no keyboard-shortcuts-inhibit manager.
    shortcuts_missing_logged: bool,
    /// An X client's `_NET_SHOWING_DESKTOP` request was ignored and logged
    /// (once: later ones are verbose only).
    showing_desktop_ignored: bool,
    /// xdg_toplevel_tag_v1: every shown toplevel is tagged
    /// `xwlbridge:<display>:0x<xid>:<show>` (`winsync::tag`), the name the
    /// desktop side of the window sync finds it by; the show number is new
    /// for every toplevel (`last_show`), so a window shown again, or another
    /// client's window that got a just-freed XID, never shares a tag with
    /// the desktop window of the earlier show (v_tagreuse).
    tags: Option<xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1>,
    /// The last toplevel's show number (`winsync::Show`; 0: none yet). The
    /// reverse thread lives as long as the process (`spawn_once`), so the
    /// numbers never restart within a pid (the extension keys its state by
    /// pid and tag).
    last_show: winsync::Show,
    /// xdg_activation_v1: activation and attention when the window extension
    /// is absent or disabled.
    activation: Option<xdg_activation_v1::XdgActivationV1>,
    /// Tokens asked for but not yet done (kept alive until their `done`).
    activation_tokens: Vec<xdg_activation_token_v1::XdgActivationTokenV1>,
    /// gtk_shell1, when the compositor announces it (mutter): shown
    /// toplevels' GApplication identity goes to GNOME Shell through it.
    gtk_shell: Option<gtk_shell1::GtkShell1>,
    /// The startup ids already handed to the desktop (A4: once per bridge).
    startup_ids: activation::StartupIds,
    /// The engine display's number (for the tags).
    display: u32,
    windows: HashMap<Window, Shown>,
    /// The installed applications' identity index (`identity`), built at the
    /// first toplevel map and rebuilt when it may be stale.
    desktop_index: Option<identity::DesktopIndex>,
    /// When the index was last checked for staleness (rebuilt at most every
    /// two seconds).
    desktop_index_checked: Option<Instant>,
    /// `-showwindows`: write hidden entries for unmatched X apps
    /// (`-nodesktopfiles` turns it off).
    desktop_files: bool,
    /// Where those entries go (the top level of the user's applications
    /// directory, or the old `xwlbridge` subdirectory it is moved out of); a
    /// test may set it to a temporary applications directory.
    desktop_files_dir: Option<PathBuf>,
    /// Files without the generated marker seen already: logged once.
    desktop_files_not_ours: HashSet<PathBuf>,
    /// App ids to send again at a deadline: GNOME Shell rescans its app
    /// directories asynchronously.
    desktop_resends: Vec<(Window, String, Instant)>,
    /// The generated entries of shown windows still to write, with when the
    /// window was shown: written once the window's first frame is committed
    /// or `pending_entry_bound` after the show (`pending_entries_due`).
    pending_entries: Vec<(Window, String, String, Instant)>,
    /// How long a pending entry waits for its window's first frame (a test
    /// may change it).
    pending_entry_bound: Duration,
    /// The thread that writes the generated entries and their icons
    /// (`entryio`): a pending entry's write is its job, and its effects
    /// follow the file (`entry_landed`).
    entry_io: entryio::Writer,
    /// The apps whose `_NET_WM_ICON` changed while their entry was being
    /// written, with the window it changed on: refreshed once the entry
    /// landed (`refresh_generated_icon`).
    entry_refresh: HashMap<String, Window>,
    /// The apps whose `_NET_WM_ICON` changed again within the minute their
    /// entry's icon stays (`GENERATED_ICON_RECHECK`), with the window it
    /// changed on last and when the minute ends: read then
    /// (`icon_rechecks_due`).
    icon_rechecks: HashMap<String, (Window, Instant)>,
    /// When a generated entry was last handed to the writer thread as in use,
    /// by app id (`entry_used`), and when the shown windows' were last gone
    /// over (`shown_entries_used`). Wall-clock times, as the record's file has:
    /// a suspended machine's days count.
    entry_uses: HashMap<String, SystemTime>,
    entry_uses_checked: SystemTime,
    /// The windows whose initial commit show() queued and that are not
    /// flushed yet (`flush_initial_commits`).
    initial_commits_queued: Vec<Window>,
    /// The framed windows shown since the last `flush_initial_commits`,
    /// whose header and shadow it paints right after their initial commit
    /// went (v_firstframe A4).
    chrome_due: Vec<Window>,
    /// The shared 1x1 zeroed ARGB8888 buffer of the invisible first commits
    /// (`commit_blank`), made on first use: its viewport scales it to the
    /// surface's logical size, and a surface without a viewport gets a
    /// zero-filled buffer of its own (`frame::Blank::own`) instead.
    blank_buffer: Option<wl_buffer::WlBuffer>,
    /// Called as a header is about to be painted, with the window and its
    /// parent surface's protocol id (tests: what the compositor had by
    /// then).
    #[cfg(test)]
    on_chrome_paint: Option<Box<dyn FnMut(Window, u32) + Send>>,
    /// The window's `frames` at each pending entry's write (tests).
    #[cfg(test)]
    entry_written_at_frames: Vec<u64>,
    /// V36: unmapped top-levels seen since their CreateNotify, with the
    /// deadline of their early-entry decision when one is armed (`early`).
    early_windows: HashMap<Window, Option<Instant>>,
    /// How long after the last change the early write is decided
    /// ([`early::EARLY_ENTRY_DELAY`]; a test may hold it off).
    early_delay: Duration,
    /// The generated entries written early that no shown window has used yet
    /// (shared with the exit path, which removes them).
    provisional: std::sync::Arc<std::sync::Mutex<early::ProvisionalSet>>,
    /// How many times a generated entry was created or rewritten (tests).
    generated_writes: usize,
    /// The icon of each generated entry (by the entry's file name stem), as
    /// last read from `_NET_WM_ICON`, and when it was last checked: an icon
    /// is reread at most once a minute.
    desktop_icons: HashMap<String, DesktopIcon>,
    /// DAMAGE objects made at a top-level's CreateNotify, before it is
    /// shown: no early damage is missed (`adopt_at_create`).
    adopted_damage: HashMap<Window, AdoptedDamage>,
    /// Whose XTest is the desktop's (`-xtestdrivers`).
    rules: crate::bridge::injectors::Rules,
    /// The top-levels whose client was looked up, and whether it is a desktop
    /// driver ([`drives_desktop`](Self::drives_desktop)), for as long as they
    /// are the root's.
    drivers: HashMap<Window, bool>,
    /// The clients' programs, as the RECORD thread has seen them.
    programs: std::sync::Arc<super::attrib::Programs>,
    /// [`DRIVER_PRESSED`] (the tests' own).
    driver_pressed: Arc<AtomicBool>,
    /// The clients whose XKB state events come from the core keyboard
    /// (`latekbd`).
    late_keyboards: latekbd::LateKeyboards,
    /// Damage-path counters, read by the testbed.
    paint_stats: PaintStats,
    /// `XWLBRIDGE_PAINT_STATS`: log the counters every 120 frames.
    paint_stats_on: bool,
    /// The RENDER formats for the SHM copy path, when it is available and
    /// not disabled by `XWLBRIDGE_SHOW_COPY=cpu`.
    copy_formats: Option<CopyFormats>,
    /// The corner masks made so far, by integer X-pixel radius.
    corner_masks: HashMap<u32, CornerMask>,
    /// X errors the event loop read, checked by the testbed.
    #[cfg(test)]
    x_errors: Vec<String>,
    /// The clock the commit holds and the windows' geometry (`winsync`) read:
    /// real time, or a fake in tests.
    commit_clock: fn() -> Instant,
    /// When the last pass over the dirty windows started (`after_dispatch`,
    /// by `commit_clock`): what was due by then had its try
    /// (`commit_timeout_ms`). None before the first.
    dirty_pass: Option<Instant>,
    /// The engine display's SYNC extension opcode, when it has one (3.1).
    sync_ext: Option<u8>,
    /// The mapped X windows mutter would manage that the bridge does not
    /// show: their sync counters, answered by the frame-message timer
    /// (`unshown`).
    unshown: HashMap<Window, unshown::Unshown>,
    /// The managed state written at a MapNotify, until that map's show() has
    /// run (`manage`).
    managed_at_map: HashMap<Window, manage::ManagedAtMap>,
    /// The map path's steps in order (tests: the early state comes first).
    #[cfg(test)]
    map_steps: Vec<(Window, &'static str)>,
    /// Makes show() fail right after it took the map's state (tests: the
    /// early state's restore).
    #[cfg(test)]
    show_fails: bool,
    /// The compositor's refresh interval in us, as the last presentation with
    /// one said (0: none yet), for the timers of windows with no surface.
    refresh_us: u32,
    /// GNOME's activation tokens from the tray, by X client.
    tray_tokens: std::sync::Arc<tray_tokens::Store>,
    /// Shown popups, oldest first (the last is the topmost).
    popups: Vec<Window>,
    /// Override-redirect windows the compositor dismissed: not shown again
    /// until they are mapped again.
    dismissed: Vec<Window>,
    /// Mapped override-redirect windows that are not shown because that takes
    /// the window extension, which is away: looked at again when it comes
    /// (`show_waiting`).
    want_extension: HashSet<Window>,
    /// The mapped windows on the root, as far as the X server's events have
    /// been worked: those whose MapNotify has, and those that were up when
    /// the bridge began. The server's own answer is ahead of the events that
    /// still wait. Each goes with its UnmapNotify, which comes before the
    /// DestroyNotify or ReparentNotify of a mapped window too.
    mapped: HashSet<Window>,
    /// The popups that `hide`s under way took (a window's popups go with
    /// it), whose X windows may still be up: shown again, on another parent,
    /// once the outermost one is done.
    rehome: surfaces::Rehome,
    /// `-showscreen`'s canvas (the screen itself is `windows[root]`).
    canvas: Option<Canvas>,
    /// The shown window under the desktop's pointer / with keyboard focus.
    pointer_on: Option<Window>,
    keyboard_on: Option<Window>,
    /// P2: the shown toplevels whose geometry changed, whose place on the X
    /// screen is checked before the next wait for events.
    on_screen: Vec<Window>,
    /// The last X window the reverse keyboard was focused on.
    x_focus: Option<Window>,
    /// The desktop took the keyboard from our windows (wl_keyboard.leave)
    /// and, by the end of the dispatch, gave it to none of them: the X
    /// focus goes too (see `after_dispatch`).
    keyboard_left: bool,
    /// The window the keyboard last left, and when: a transient that goes
    /// away just after it had the keyboard gives focus back to its parent
    /// (`focus_after_close`).
    focus_left: Option<(Window, Instant)>,
    /// The desktop's keyboard is on a window that is not ours (a native app):
    /// `keyboard_on` is None then, but it is not "no focus" for activation.
    keyboard_away: bool,
    /// The serial of the desktop keyboard's last enter on a shown surface.
    keyboard_enter_serial: u32,
    enter_serial: u32,
    /// Where the reverse pointer was last put (root coordinates).
    last_pos: Option<(i16, i16)>,
    /// The window it was put on by a guess: the desktop had not said where
    /// that is, and has not since (`placed`).
    guess: Option<Window>,
    /// The X screen's monitors: as one goes away the X server moves the
    /// pointer itself (`client_moved_pointer`).
    screens: ScreenMoves,
    /// The desktop's pointer left our windows, and the X pointer with it
    /// (`away`); the window it stands under then on the stock engines.
    away: Option<away::Away>,
    cover: Window,
    /// X events read ahead of their turn ([`State::destroyed_meanwhile`]).
    x_ahead: VecDeque<(Event, u64)>,
    /// The X cursor is to be read again after the dispatch: the pointer came
    /// back to a window in it.
    cursor_due: bool,
    lock: Option<Lock>,
    cursor: Option<CursorImage>,
    /// The desktop's keys held down, each with the keyboard its press went to (`coreroute`).
    keys_held: coreroute::Held,
    /// The core keyboard as the route for another client's grab of it (`coreroute`).
    core_route: coreroute::CoreRoute,
    /// -engine xwayland: the wlhost seat and its wl_seat's registry name,
    /// whose Xwayland devices this thread keeps on the reverse master
    /// (`seatwiring`).
    engine_seat: Option<(super::wlhost::Seat, u32)>,
    /// -engine xwayland: the pointer's input through that seat (`seatroute`).
    seat_route: Option<seatroute::SeatRoute>,
    /// The time of the desktop's last pointer event (ms), for the seat's.
    pointer_time: u32,
    /// The number of Wayland dispatches worked so far (`-verbose`): the
    /// measurement's event order is per dispatch.
    dispatch_count: u64,
    /// A `-verbose` line of the current dispatch named its number
    /// ([`State::dispatch_tag`]): only then is the dispatch's end logged, so
    /// the main loop's turns that dispatch nothing (its timers) log nothing.
    dispatch_tagged: std::cell::Cell<bool>,
    /// The X keys the bridge pressed to mirror GNOME's drag action, with the
    /// modifier each stands for (release uses the keycode actually pressed).
    injected_keys: Vec<(super::dnd::Modifier, u8)>,
    /// The reverse keyboard's cached XKB modifier map (keycode, real
    /// modifiers), refreshed when the keymap changes: a key or button event
    /// must not cost a synchronous XKB round trip.
    modmap: Vec<(u8, u8)>,
    /// A `wl_keyboard.leave` of the bridge's own drag, deferred until the
    /// drag-ending enter (or the end of the dispatch).
    dnd_deferred_leave: Option<Window>,
    /// A keyboard enter on a shown window carrying KEY_ESC in this dispatch.
    dnd_escape: bool,
    /// The release of that Escape came in the same dispatch after the enter:
    /// the bridge's KeyEscape must press and release at once.
    dnd_escape_release: bool,
    buttons_down: Vec<u8>,
    /// Released buffers to repaint into: (window, buffer index).
    released: Vec<(Window, usize)>,
    /// Windows whose frame callback fired.
    frame_done: Vec<Window>,
    throttle: bool,
    /// Toplevels to close, with the X time for WM_DELETE_WINDOW: None when
    /// the compositor asked (`xdg_toplevel.close` names none), 0 for the
    /// header's close button (mutter's frames client sends no time).
    close: Vec<(Window, Option<u32>)>,
    /// The compositor's xdg_toplevel configures, in the order they came.
    configures: Vec<Configured>,
    /// E10's roundtrips (`AxesMark`) that came back, worked after the
    /// configures that came before them (`axes_fences_done`).
    axes_fenced: Vec<AxesMark>,
    /// The same of the reports' roundtrips (`told::ToldMark`,
    /// `told_reports_due`).
    told_back: Vec<(Window, wl_callback::WlCallback)>,
    /// The next `xdg_popup.reposition` token (xdg-shell v3).
    next_reposition_token: u32,
    /// Popups the compositor dismissed.
    popup_done: Vec<Window>,
    /// Pointer-lock state changes: (window, locked).
    lock_events: Vec<bool>,
    /// The desktop's relative motion, for mouse-look (`relative_motion`).
    relative: Vec<RelMotion>,
    /// Serial of the last button press on a shown window (for an interactive move).
    press_serial: u32,
    /// The buttons down that the frame took (BTN_* codes): no press or
    /// release of theirs reaches X.
    frame_buttons: Vec<u32>,
    /// The header control that mouse buttons hold.
    control_held: Option<headerpress::Held>,
    /// A `wl_pointer.leave` came with a button down and is not carried out
    /// yet (`leave_now`).
    leave_due: bool,
    /// The desktop was asked for a grab of its own (a move, a resize, the
    /// window menu) with the button that is down: a leave is its start then,
    /// and an enter its end (`only_surface_changed`).
    grab_asked: bool,
    /// The last left click on a title bar: (window, when, content x, y), for
    /// the double-click titlebar action.
    last_title_click: Option<(Window, Instant, f64, f64)>,
    /// wp_cursor_shape_v1, if the compositor offers it (edge cursors).
    cursor_shape_manager: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    cursor_shape: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    /// The frame's cursor shape in force (the pointer is on the frame:
    /// `frame_cursor`); None over the content, where the X cursor is.
    edge_cursor: Option<wp_cursor_shape_device_v1::Shape>,
    /// When the last header move/resize press went to mutter, and when a
    /// title change was seen (the latency log, `-verbose`).
    header_press_at: Option<Instant>,
    /// An emulated-mode presentation is re-entering fullscreen: the
    /// compositor's `fullscreen false` configure from the deliberate unset is
    /// not the client leaving its mode (window, when).
    present_entering: Option<(Window, Instant)>,
    title_changed_at: Option<Instant>,
    /// The shown window the first of the held buttons went down on: X is
    /// authoritative for its geometry until the last comes up.
    held_on: Option<Window>,
    /// The desktop's first word on where `held_on` is, which came with the
    /// button down and waits for its release (`placed`).
    first_place: Option<Held>,
    /// While a button is held on a synced toplevel: a relative pointer, and
    /// once the client moves the window itself, the drag (`selfdrag`): the
    /// surface moves under the pointer while the desktop carries out the
    /// client's moves, so which of the window's positions an event is
    /// relative to has to be worked out. The relative pointer's motion picks
    /// it for relative devices.
    drag_rel: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    drag: Option<Drag>,
    /// The current wl_pointer frame's events during a drag.
    drag_parts: selfdrag::Parts,
    /// Drags so far (numbers them).
    drags: u64,
    /// The reverse pointer's fractional desktop positions, a drag's start.
    track: selfdrag::Track,
    /// The last surface-local position wl_pointer gave (mutter sends no
    /// motion when it is unchanged).
    pointer_s: Option<(f64, f64)>,
    /// A window handed to the desktop's interactive move: its X position is
    /// not mirrored into the pointer mapping while a button is held.
    moving: Option<Window>,
    /// Latest X position suppressed during the hand-over, restored on release.
    moving_pos: Option<(i16, i16)>,
    /// The current pointer frame's axis source, and whether it had discrete steps.
    axis_source: Option<wl_pointer::AxisSource>,
    axis_discrete_seen: bool,
    /// Smooth scroll not yet sent as wheel clicks (horizontal, vertical).
    axis_rest: (f64, f64),
    /// value120 not yet sent as wheel clicks (horizontal, vertical): the
    /// XTest path on a seat bound at v8 (`seatroute`) before it is wired.
    axis_v120: (i32, i32),
    /// wl_pointer is entered on a shown surface (as against a pointer_on a
    /// touch point or a tablet tool is driving).
    pointer_entered: bool,
    /// The surface wl_pointer is on: the content or the header subsurface.
    pointer_target: Option<Target>,
    /// The touch screen's device, the touch point that drives the reverse
    /// pointer (pointer emulation, as Xwayland does for core clients:
    /// (id, window)), and how many points are down.
    touch: Option<wl_touch::WlTouch>,
    touch_emulating: Option<(i32, Window)>,
    touch_down: u32,
    /// The tablet manager and seat (a tool's events come only to a client
    /// that has a tablet seat: mutter leaves wl_pointer while a tool is in
    /// proximity).
    tablet_manager: Option<zwp_tablet_manager_v2::ZwpTabletManagerV2>,
    tablet_seat: Option<zwp_tablet_seat_v2::ZwpTabletSeatV2>,
    /// wl_data_device_manager and the one data device of our seat.
    data_device_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    data_device: Option<wl_data_device::WlDataDevice>,
    /// The drag-and-drop machines (`dnd`): every offer, the Wayland -> X
    /// drags from D, and the X -> Wayland ones from P.
    dnd: super::dnd::Dnd,
    /// The atoms XDND uses, and the bridge's XDND source window D (InputOnly,
    /// never mapped).
    dnd_atoms: super::dnd::codec::Atoms,
    dnd_window: Window,
    /// P: the XDND target for an X source's drag that left a shown window
    /// (InputOnly, override-redirect, unmapped until then).
    dnd_proxy: Window,
    /// The bridge's `wl_data_source`s for X -> Wayland drags.
    dnd_sources: HashMap<super::dnd::SourceId, wl_data_source::WlDataSource>,
    /// The fds a `wl_data_source.send` gave us, by the machine's key.
    dnd_sends: HashMap<u64, OwnedFd>,
    /// The key of the next `wl_data_source.send`.
    dnd_send_seq: u64,
    /// Outbound conversions: the engine's read id to the machine's send key.
    dnd_send_reads: HashMap<u64, u64>,
    /// The number of the next property an outbound conversion uses.
    dnd_send_props: u64,
    /// TARGETS conversions of a probed X source's types, by the engine's id.
    dnd_fetches: HashMap<u64, (u32, OwnedFd)>,
    /// When D took XdndSelection, from its XFixes owner notify (the time a
    /// conversion or drop names).
    dnd_owned_at: u32,
    /// When the X source took XdndSelection (an outbound conversion's time).
    dnd_source_owned_at: u32,
    /// The objects behind the offers the compositor gave us.
    dnd_offer_objects: HashMap<super::dnd::OfferId, wl_data_offer::WlDataOffer>,
    /// The surface the current drag's `enter` named.
    dnd_surface: Option<wl_surface::WlSurface>,
    /// The icon of an X app's drag (`dragicon`).
    drag_icon: Option<dragicon::DragIcon>,
    /// The icon surface of the bridge's last `start_drag`.
    desk_icon: Option<dragicon::DeskIcon>,
    /// An enter came with `start_drag` on its way and raised nothing: made up
    /// at the answer, if no drag runs.
    raise_due: bool,
    /// What `x` hears of the root and of the other clients' windows.
    heard: Rc<super::heard::Heard>,
    /// Conversions of `XdndSelection` streaming out of a Wayland offer.
    xsel: super::xsel::Engine,
    /// The SelectionRequests waiting for their `Cmd::Receive`, by request key.
    dnd_requests: HashMap<u64, SelectionRequestEvent>,
    /// The conversions running: the engine's write id to the offer it reads.
    dnd_transfers: HashMap<u64, super::dnd::OfferId>,
    /// The key of the next SelectionRequest on `XdndSelection`.
    dnd_request_seq: u64,
    /// The Wayland connection (to flush an offer's `receive` before its write
    /// end is closed).
    wl: WlConnection,
    /// The tablet tool in proximity of a shown window (one at a time drives
    /// the pointer): its id and window, the buttons it holds (BTN_* codes),
    /// and its frame's motion and presses so far.
    tool_on: Option<(wayland_client::backend::ObjectId, Window)>,
    tool_buttons: Vec<u32>,
    tool_motion: Option<(f64, f64)>,
    tool_presses: Vec<(u32, bool)>,
    /// Buttons the reverse pointer has none for, already logged (one line per code).
    dropped_buttons: HashSet<u32>,
    /// The window a synthetic button's (11+) press went to: its release goes
    /// there too, as X's implicit grab keeps it (one per button).
    synthetic_press: HashMap<u8, Window>,
    /// The clock the engine stamps its events with ([`event_clock`]): a
    /// synthetic button's time is read from it.
    event_clock: libc::clockid_t,
    /// The window sync with the desktop (per-window mode only).
    sync: Option<Sync>,
    /// The bridge's XSETTINGS manager and Xft.dpi (M3), and the title bars'
    /// settings; None when it could not be installed.
    settings: Option<settings::Settings>,
    /// This thread announced itself as the engine's window manager (EWMH).
    wm_announced: bool,
    /// `_NET_CLIENT_LIST`: the managed shown toplevels in management order.
    client_list: winsync::ClientList,
    /// The two client lists as last written to the root (to write only on a
    /// change).
    published_clients: Option<(Vec<Window>, Vec<Window>)>,
    /// `_NET_WORKAREA` and `_GTK_WORKAREAS_D0` are on the root (they
    /// are only while the sync is on).
    work_area: bool,
    /// The compositor time of the latest key or button press on a shown
    /// window (an activation's timestamp).
    input_time: u32,
    /// The last user input the bridge knows of, with its paired X server
    /// time (`activation::Input`): the clock mutter's activation rule uses.
    last_input: Option<activation::Input>,
    /// Demands-attention told through xdg_activation when the window
    /// extension is not there (it cannot be withdrawn once shown).
    xdg_attention: winsync::Attention,
    /// The presses sent to X whose X server time has not come back as a raw
    /// event yet (`presses`).
    pending_x: VecDeque<presses::SentPress>,
    /// Compositor time minus X server time at the last raw press (wrapping).
    x_offset: Option<u32>,
    /// Draw frames (`-nodecorations` turns this off, restoring 0.2.0).
    decorations: bool,
    /// cairo + pango, loaded at start when decorations are on (a missing
    /// library leaves the geometry and input, without titles).
    decor: Option<decor::Painter>,
    /// Why cairo/pango could not be loaded, for the doctor/log.
    decor_error: Option<String>,
    /// The GNOME `button-layout` in force (settings portal in M3; the
    /// default until then).
    button_layout: decor::Layout,
    /// Dark colour scheme (GNOME's live color-scheme).
    dark: bool,
    /// The session's gtk-theme is Yaru (`decor::yaru_theme`): the frame's
    /// Yaru palette, else the upstream one (GNOME's live gtk-theme).
    yaru: bool,
    /// `-windowbuttons`: overrides GNOME's button-layout.
    windowbuttons: Option<String>,
    /// The titlebar click actions in force (GNOME's settings).
    double_action: decor::TitlebarAction,
    middle_action: decor::TitlebarAction,
    right_action: decor::TitlebarAction,
    /// The title's font description: GNOME's system font (`font-name`),
    /// drawn at weight 700 (GNOME's own X11 frame ignores `titlebar-font`).
    title_desc: String,
    /// GNOME's `text-scaling-factor`: the title is laid out at 96 x this dpi.
    text_scale: f64,
    /// The title bar height of an empty title (`header_height_for("")`, what
    /// `show` decides a new frame with) and the font settings it was measured
    /// under (font-name, text-scaling-factor): measured again in
    /// `apply_settings` when either changes, so a map lays out no title line
    /// for its frame decision (`blank_header_height`).
    blank_header: Option<(String, f64, i32)>,
    /// GNOME's accent colour name (doctor/table; Adwaita headerbars do not
    /// paint it).
    accent: String,
    /// The live settings' origin, as last logged.
    settings_origin: Option<&'static str>,
    /// mutter's rules for keyboard grabs (`grabpolicy`): the latest the
    /// watcher sent, and the watcher.
    grab_rules: Option<grabpolicy::Rules>,
    grab_rules_rx: Option<std::sync::mpsc::Receiver<grabpolicy::Rules>>,
    /// `org.gnome.mutter check-alive-timeout` as last read (P2): 0 = pings
    /// off, default 5000. The watcher sends the live value.
    check_alive_ms: u32,
    check_alive_rx: Option<std::sync::mpsc::Receiver<u32>>,
    /// The clock the check-alive state reads (real time, or a fake in tests).
    ping_clock: fn() -> Instant,
    /// How a Force Quit kills a client: libc's SIGKILL, or an injectable one
    /// in tests. True: the kill succeeded.
    killer: Box<dyn Fn(u32) -> bool + Send>,
    /// The engine X server's process id, read when a Force Quit kills (it
    /// must never kill the engine, which may have been restarted since):
    /// `xvfb::engine_pid`, or an injected one in tests.
    engine_pid: fn() -> u32,
    /// The X connection's cookie, for a scratch connection that reads a
    /// fresh server time (the close time of P2).
    auth_cookie: [u8; 16],
    /// How many of those scratch connections were opened (P2's cost: the
    /// last fallback of a close only).
    time_connections: u32,
    /// This thread subscribed to the agent's RECORD facts (`wmfacts`): only
    /// then does it take them from the process-wide queue (a testbed, which
    /// never subscribes, must not take another subscriber's).
    facts_subscribed: bool,
    qh: QueueHandle<State>,
    /// The connection's wl_display (`wl_display.sync` fences, `livescale`).
    wl_display: wl_display::WlDisplay,
    /// The last showing number given to a shown surface (`next_scales`).
    showings: u32,
    /// The desktop pointer's core crossings the X server withholds from the
    /// window under the core pointer's sprite, sent here (`crossing`).
    crossing: super::crossing::Fixer,
}

/// The reverse thread's state on its X connection `x` (screen `screen` of the
/// engine display `display`), with the reverse master `devs`; `qh` is the
/// queue the compositor's globals are announced on (its registry is asked for
/// already) and `ping_qh` the ping thread's. The X server's extensions are
/// checked and the root's events selected here; the globals come with the
/// queue's first roundtrips (`run`).
#[allow(clippy::too_many_arguments)]
fn new_state(
    x: RustConnection,
    screen: usize,
    qh: QueueHandle<State>,
    ping_qh: QueueHandle<Pinger>,
    wl: WlConnection,
    display: u32,
    devs: Devices,
    xauthority: std::path::PathBuf,
    decorations: bool,
    windowbuttons: Option<String>,
    hidpi: bool,
    desktop_files: bool,
    xwayland: bool,
    report_group: Box<dyn Fn(u32) + Send>,
    auth_cookie: [u8; 16],
) -> Result<State, AnyError> {
    let resource_mask = x.setup().resource_id_mask;
    let wl_display = wl.display();
    let heard = Rc::new(super::heard::Heard::default());
    let xsel = super::xsel::Engine::new(super::xsel::Atoms::intern(&x)?, heard.clone());
    let s = &x.setup().roots[screen];
    let (root, sw, sh) = (s.root, s.width_in_pixels, s.height_in_pixels);
    x.xinput_xi_query_version(2, 2)?.reply()?;
    damage::query_version(&x, 1, 1)?.reply()?;
    composite::query_version(&x, 0, 4)?.reply()?;
    x.xfixes_query_version(5, 0)?.reply()?;
    let v = shm::query_version(&x)?.reply()?;
    if (v.major_version, v.minor_version) < (1, 2) {
        return Err("the X server's MIT-SHM can't take a file descriptor (needs 1.2)".into());
    }
    // The frame copy path, decided once for the connection; each window
    // picks RENDER or CPU again when its buffers are (re)allocated.
    let copy_formats = if show_copy_cpu(std::env::var_os("XWLBRIDGE_SHOW_COPY").as_deref()) {
        crate::log!("-showwindows: frame copy path: CPU (XWLBRIDGE_SHOW_COPY=cpu)");
        None
    } else if !v.shared_pixmaps {
        crate::log!("-showwindows: frame copy path: CPU (MIT-SHM has no shared pixmaps)");
        None
    } else if v.pixmap_format != 2 {
        crate::log!(
            "-showwindows: frame copy path: CPU (MIT-SHM pixmap_format {})",
            v.pixmap_format
        );
        None
    } else {
        match x.render_query_pict_formats() {
            Ok(c) => match c.reply() {
                Ok(rf) => match copy_formats_from(&rf) {
                    Some(f) => {
                        crate::log!(
                            "-showwindows: frame copy path: RENDER (MIT-SHM shared pixmaps, a8r8g8b8/x8r8g8b8/a8)"
                        );
                        Some(f)
                    }
                    None => {
                        crate::log!(
                            "-showwindows: frame copy path: CPU (RENDER lacks a8r8g8b8/x8r8g8b8/a8)"
                        );
                        None
                    }
                },
                Err(e) => {
                    crate::log!("-showwindows: frame copy path: CPU (RENDER query failed: {e})");
                    None
                }
            },
            Err(e) => {
                crate::log!("-showwindows: frame copy path: CPU (RENDER query failed: {e})");
                None
            }
        }
    };
    let shape = shape::available(&x)?;
    if shape {
        match shape::query_version(&x) {
            Ok((major, minor)) => {
                crate::vlog!("-showwindows: XShape {major}.{minor} on the engine display")
            }
            Err(e) => crate::vlog!("-showwindows: can't query XShape: {e}"),
        }
    }
    // our XTest goes through the reverse master's XTest devices, and our
    // cursor queries are about its pointer
    x.xinput_xi_set_client_pointer(x11rb::NONE, devs.pointer)?
        .check()?;
    // The reverse master's raw presses, read here so each injected press can
    // be paired with the X server's time (activation timestamps are X time),
    // and its crossings of the root (the root is where the core pointer's
    // sprite is right after the agent's grab: `crossing`).
    x.xinput_xi_select_events(
        root,
        &[
            xinput::EventMask {
                deviceid: devs.pointer,
                mask: vec![
                    xinput::XIEventMask::RAW_BUTTON_PRESS
                        | xinput::XIEventMask::ENTER
                        | xinput::XIEventMask::LEAVE,
                ],
            },
            xinput::EventMask {
                deviceid: devs.keyboard,
                mask: vec![xinput::XIEventMask::RAW_KEY_PRESS],
            },
        ],
    )?;
    // (a client can name the root as its leader, or ask with it for a drag's
    // data: `heard` must know of this)
    heard.keep(
        &x,
        root,
        EventMask::SUBSTRUCTURE_NOTIFY | EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE,
    )?;
    x.xfixes_select_cursor_input(root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)?;
    let screens = ScreenMoves::follow(&x, root);
    let atom =
        |name: &[u8]| -> Result<u32, AnyError> { Ok(x.intern_atom(false, name)?.reply()?.atom) };
    let atoms = Atoms {
        wm_protocols: atom(b"WM_PROTOCOLS")?,
        wm_delete_window: atom(b"WM_DELETE_WINDOW")?,
        net_wm_ping: atom(b"_NET_WM_PING")?,
        wm_take_focus: atom(b"WM_TAKE_FOCUS")?,
        net_wm_name: atom(b"_NET_WM_NAME")?,
        wm_client_machine: atom(b"WM_CLIENT_MACHINE")?,
        net_wm_visible_name: atom(b"_NET_WM_VISIBLE_NAME")?,
        string: atom(b"STRING")?,
        compound_text: atom(b"COMPOUND_TEXT")?,
        net_wm_icon: atom(b"_NET_WM_ICON")?,
        net_wm_window_type: atom(b"_NET_WM_WINDOW_TYPE")?,
        group_types: [
            atom(b"_NET_WM_WINDOW_TYPE_UTILITY")?,
            atom(b"_NET_WM_WINDOW_TYPE_TOOLBAR")?,
            atom(b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            atom(b"_NET_WM_WINDOW_TYPE_MENU")?,
        ],
        group_normal: atom(b"_NET_WM_WINDOW_TYPE_NORMAL")?,
        type_desktop: atom(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
        type_dock: atom(b"_NET_WM_WINDOW_TYPE_DOCK")?,
        type_splashscreen: atom(b"_NET_WM_WINDOW_TYPE_SPLASH")?,
        utf8_string: atom(b"UTF8_STRING")?,
        net_wm_state: atom(b"_NET_WM_STATE")?,
        net_wm_state_modal: atom(b"_NET_WM_STATE_MODAL")?,
        net_wm_state_max_vert: atom(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
        net_wm_state_max_horz: atom(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
        net_wm_state_fullscreen: atom(b"_NET_WM_STATE_FULLSCREEN")?,
        net_wm_state_hidden: atom(b"_NET_WM_STATE_HIDDEN")?,
        net_wm_state_skip_pager: atom(b"_NET_WM_STATE_SKIP_PAGER")?,
        net_wm_state_skip_taskbar: atom(b"_NET_WM_STATE_SKIP_TASKBAR")?,
        net_wm_state_below: atom(b"_NET_WM_STATE_BELOW")?,
        net_wm_state_sticky: atom(b"_NET_WM_STATE_STICKY")?,
        net_wm_state_focused: atom(b"_NET_WM_STATE_FOCUSED")?,
        net_wm_allowed_actions: atom(b"_NET_WM_ALLOWED_ACTIONS")?,
        net_wm_action_move: atom(b"_NET_WM_ACTION_MOVE")?,
        net_wm_action_resize: atom(b"_NET_WM_ACTION_RESIZE")?,
        net_wm_action_minimize: atom(b"_NET_WM_ACTION_MINIMIZE")?,
        net_wm_action_maximize_horz: atom(b"_NET_WM_ACTION_MAXIMIZE_HORZ")?,
        net_wm_action_maximize_vert: atom(b"_NET_WM_ACTION_MAXIMIZE_VERT")?,
        net_wm_action_close: atom(b"_NET_WM_ACTION_CLOSE")?,
        net_wm_action_change_desktop: atom(b"_NET_WM_ACTION_CHANGE_DESKTOP")?,
        net_wm_action_above: atom(b"_NET_WM_ACTION_ABOVE")?,
        net_wm_action_below: atom(b"_NET_WM_ACTION_BELOW")?,
        net_wm_action_fullscreen: atom(b"_NET_WM_ACTION_FULLSCREEN")?,
        motif_wm_hints: atom(b"_MOTIF_WM_HINTS")?,
        wm_change_state: atom(b"WM_CHANGE_STATE")?,
        net_wm_moveresize: atom(b"_NET_WM_MOVERESIZE")?,
        gtk_show_window_menu: atom(b"_GTK_SHOW_WINDOW_MENU")?,
        net_supported: atom(b"_NET_SUPPORTED")?,
        net_supporting_wm_check: atom(b"_NET_SUPPORTING_WM_CHECK")?,
        net_wm_cm_s0: atom(b"_NET_WM_CM_S0")?,
        gtk_frame_extents: atom(b"_GTK_FRAME_EXTENTS")?,
        gtk_edge_constraints: atom(b"_GTK_EDGE_CONSTRAINTS")?,
        gtk_application_id: atom(b"_GTK_APPLICATION_ID")?,
        gtk_unique_bus_name: atom(b"_GTK_UNIQUE_BUS_NAME")?,
        gtk_application_object_path: atom(b"_GTK_APPLICATION_OBJECT_PATH")?,
        gtk_window_object_path: atom(b"_GTK_WINDOW_OBJECT_PATH")?,
        gtk_app_menu_object_path: atom(b"_GTK_APP_MENU_OBJECT_PATH")?,
        gtk_menubar_object_path: atom(b"_GTK_MENUBAR_OBJECT_PATH")?,
        net_active_window: atom(b"_NET_ACTIVE_WINDOW")?,
        net_client_list: atom(b"_NET_CLIENT_LIST")?,
        net_client_list_stacking: atom(b"_NET_CLIENT_LIST_STACKING")?,
        net_close_window: atom(b"_NET_CLOSE_WINDOW")?,
        net_restack_window: atom(b"_NET_RESTACK_WINDOW")?,
        net_wm_state_above: atom(b"_NET_WM_STATE_ABOVE")?,
        net_wm_state_demands_attention: atom(b"_NET_WM_STATE_DEMANDS_ATTENTION")?,
        net_workarea: atom(b"_NET_WORKAREA")?,
        gtk_workareas: atom(b"_GTK_WORKAREAS")?,
        gtk_workareas_d0: atom(b"_GTK_WORKAREAS_D0")?,
        net_number_of_desktops: atom(b"_NET_NUMBER_OF_DESKTOPS")?,
        net_current_desktop: atom(b"_NET_CURRENT_DESKTOP")?,
        net_desktop_names: atom(b"_NET_DESKTOP_NAMES")?,
        net_desktop_geometry: atom(b"_NET_DESKTOP_GEOMETRY")?,
        net_desktop_viewport: atom(b"_NET_DESKTOP_VIEWPORT")?,
        tray_container: atom(crate::xvfb::tray::dock::CONTAINER.as_bytes())?,
        emulated_mode: atom(b"_XWLBRIDGE_EMULATED_MODE")?,
        net_frame_extents: atom(b"_NET_FRAME_EXTENTS")?,
        net_request_frame_extents: atom(b"_NET_REQUEST_FRAME_EXTENTS")?,
        net_wm_sync_request: atom(b"_NET_WM_SYNC_REQUEST")?,
        net_wm_sync_request_counter: atom(b"_NET_WM_SYNC_REQUEST_COUNTER")?,
        net_wm_frame_drawn: atom(b"_NET_WM_FRAME_DRAWN")?,
        net_wm_frame_timings: atom(b"_NET_WM_FRAME_TIMINGS")?,
        wm_state: atom(b"WM_STATE")?,
        net_wm_desktop: atom(b"_NET_WM_DESKTOP")?,
        net_wm_fullscreen_monitors: atom(b"_NET_WM_FULLSCREEN_MONITORS")?,
        xwayland_may_grab_keyboard: atom(b"_XWAYLAND_MAY_GRAB_KEYBOARD")?,
        net_wm_user_time_window: atom(b"_NET_WM_USER_TIME_WINDOW")?,
        net_wm_user_time: atom(b"_NET_WM_USER_TIME")?,
        net_startup_id: atom(b"_NET_STARTUP_ID")?,
        wm_client_leader: atom(b"WM_CLIENT_LEADER")?,
        xembed_info: atom(b"_XEMBED_INFO")?,
        net_wm_window_opacity: atom(b"_NET_WM_WINDOW_OPACITY")?,
        net_showing_desktop: atom(b"_NET_SHOWING_DESKTOP")?,
    };

    // S8: the SYNC extension carries the frame-sync counters (`framesync`).
    // An engine without it keeps V10's bounded damage wait exactly.
    let sync_ext = match x.extension_information(x11rb::protocol::sync::X11_EXTENSION_NAME)? {
        Some(info) => {
            let r = x11rb::protocol::sync::initialize(&x, 3, 1)?.reply()?;
            // mutter's own SYNC priority (meta-x11-display.c): the X server
            // runs the bridge's requests first when it is ready
            let _ = x11rb::protocol::sync::set_priority(&x, x11rb::NONE, 10);
            crate::vlog!(
                "-showwindows: SYNC {}.{} on the engine display",
                r.major_version,
                r.minor_version
            );
            Some(info.major_opcode)
        }
        None => None,
    };

    // The drag-and-drop source window D: InputOnly, override-redirect, never
    // mapped (only ClientMessages and XdndSelection ownership reach it).
    let mut dnd_names = [0u32; 15];
    for (name, value) in super::dnd::codec::Atoms::NAMES
        .iter()
        .zip(dnd_names.iter_mut())
    {
        *value = atom(name.as_bytes())?;
    }
    let dnd_atoms = super::dnd::codec::Atoms::from_interned(dnd_names);
    let dnd_window = x.generate_id()?;
    x.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        dnd_window,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &x11rb::protocol::xproto::CreateWindowAux::new().override_redirect(1),
    )?;
    // P, the proxy target an X source talks to once its drag leaves its shown
    // window: XdndAware 5, unmapped at -1,-1 1x1 until then.
    let dnd_proxy = x.generate_id()?;
    x.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        dnd_proxy,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &x11rb::protocol::xproto::CreateWindowAux::new().override_redirect(1),
    )?;
    x.change_property32(
        PropMode::REPLACE,
        dnd_proxy,
        dnd_atoms.aware,
        AtomEnum::ATOM,
        &[u32::from(super::dnd::codec::VERSION)],
    )?;
    let cover = away::cover(&x, root)?;
    // Owner changes of XdndSelection, the drags' and the X sources' hand-offs
    x.xfixes_select_selection_input(
        dnd_window,
        dnd_atoms.selection,
        xfixes::SelectionEventMask::SET_SELECTION_OWNER
            | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
            | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE,
    )?;

    // XKB on our connection, for the desktop's keymap on the reverse keyboards
    let keymaps = keymap::Keymaps::new(&x, xauthority);
    let mut state = State {
        x,
        root,
        screen: (sw, sh),
        hidpi,
        devs,
        atoms,
        resource_mask,
        shape,
        compositor: None,
        surfaces: surfaces::Surfaces::new(
            std::env::var("XWLBRIDGE_SURFACE_ID_FLOOR").ok().as_deref(),
        ),
        subcompositor: None,
        shm: None,
        wm_base: None,
        ping_qh,
        seat: None,
        pointer: None,
        keyboard: None,
        keymap: keymaps,
        kbd_state: kbdstate::KbdState::default(),
        repeat: None,
        repeat_failed: false,
        report_group,
        constraints: None,
        relative_manager: None,
        relative_pointer: None,
        viewporter: None,
        outputs: Vec::new(),
        presentation: None,
        present_stats: std::env::var_os("XWLBRIDGE_PRESENT_STATS").is_some_and(|v| !v.is_empty()),
        present_latency: HashMap::new(),
        fractional_manager: None,
        dialogs: None,
        shortcuts_manager: None,
        keyboard_grabs: grabs::KeyboardGrabs::default(),
        confines: confine::Confines::default(),
        confined: None,
        master_keyboards: None,
        shortcuts_missing_logged: false,
        showing_desktop_ignored: false,
        tags: None,
        last_show: 0,
        activation: None,
        activation_tokens: Vec::new(),
        gtk_shell: None,
        startup_ids: activation::StartupIds::default(),
        display,
        windows: HashMap::new(),
        desktop_index: None,
        desktop_index_checked: None,
        desktop_files,
        desktop_files_dir: None,
        desktop_files_not_ours: HashSet::new(),
        desktop_resends: Vec::new(),
        pending_entries: Vec::new(),
        pending_entry_bound: early::PENDING_ENTRY_BOUND,
        entry_io: entryio::Writer::new(),
        entry_refresh: HashMap::new(),
        icon_rechecks: HashMap::new(),
        entry_uses: HashMap::new(),
        entry_uses_checked: SystemTime::now(),
        initial_commits_queued: Vec::new(),
        chrome_due: Vec::new(),
        blank_buffer: None,
        #[cfg(test)]
        on_chrome_paint: None,
        #[cfg(test)]
        entry_written_at_frames: Vec::new(),
        early_windows: HashMap::new(),
        early_delay: early::EARLY_ENTRY_DELAY,
        provisional: Default::default(),
        generated_writes: 0,
        desktop_icons: HashMap::new(),
        adopted_damage: HashMap::new(),
        drivers: HashMap::new(),
        // (the command line's, and the RECORD thread's, in `run`)
        rules: Default::default(),
        programs: Default::default(),
        driver_pressed: Default::default(),
        late_keyboards: Default::default(),
        paint_stats: PaintStats::default(),
        paint_stats_on: std::env::var_os("XWLBRIDGE_PAINT_STATS").is_some_and(|v| !v.is_empty()),
        copy_formats,
        corner_masks: HashMap::new(),
        #[cfg(test)]
        x_errors: Vec::new(),
        commit_clock: Instant::now,
        dirty_pass: None,
        sync_ext,
        unshown: HashMap::new(),
        managed_at_map: HashMap::new(),
        #[cfg(test)]
        map_steps: Vec::new(),
        #[cfg(test)]
        show_fails: false,
        refresh_us: 0,
        tray_tokens: tray_tokens::Store::global(),
        popups: Vec::new(),
        dismissed: Vec::new(),
        want_extension: HashSet::new(),
        mapped: HashSet::new(),
        rehome: surfaces::Rehome::default(),
        canvas: None,
        pointer_on: None,
        keyboard_on: None,
        on_screen: Vec::new(),
        x_focus: None,
        keyboard_left: false,
        focus_left: None,
        keyboard_away: false,
        keyboard_enter_serial: 0,
        enter_serial: 0,
        last_pos: None,
        guess: None,
        screens,
        away: None,
        cover,
        x_ahead: VecDeque::new(),
        cursor_due: false,
        lock: None,
        cursor: None,
        keys_held: coreroute::Held::default(),
        core_route: coreroute::CoreRoute::default(),
        engine_seat: None,
        seat_route: None,
        pointer_time: 0,
        dispatch_count: 0,
        dispatch_tagged: std::cell::Cell::new(false),
        injected_keys: Vec::new(),
        modmap: Vec::new(),
        dnd_deferred_leave: None,
        dnd_escape: false,
        dnd_escape_release: false,
        buttons_down: Vec::new(),
        released: Vec::new(),
        frame_done: Vec::new(),
        throttle: std::env::var_os("XWLBRIDGE_SHOW_NOTHROTTLE").is_none_or(|v| v.is_empty()),
        close: Vec::new(),
        configures: Vec::new(),
        axes_fenced: Vec::new(),
        told_back: Vec::new(),
        next_reposition_token: 1,
        popup_done: Vec::new(),
        lock_events: Vec::new(),
        relative: Vec::new(),
        press_serial: 0,
        frame_buttons: Vec::new(),
        control_held: None,
        leave_due: false,
        grab_asked: false,
        last_title_click: None,
        cursor_shape_manager: None,
        cursor_shape: None,
        edge_cursor: None,
        header_press_at: None,
        present_entering: None,
        title_changed_at: None,
        held_on: None,
        first_place: None,
        drag_rel: None,
        drag: None,
        drag_parts: selfdrag::Parts::default(),
        drags: 0,
        track: selfdrag::Track::default(),
        pointer_s: None,
        moving: None,
        moving_pos: None,
        axis_source: None,
        axis_discrete_seen: false,
        axis_rest: (0.0, 0.0),
        axis_v120: (0, 0),
        pointer_entered: false,
        pointer_target: None,
        touch: None,
        touch_emulating: None,
        touch_down: 0,
        tablet_manager: None,
        tablet_seat: None,
        data_device_manager: None,
        data_device: None,
        dnd: super::dnd::Dnd::new(dnd_window, false),
        dnd_atoms,
        dnd_window,
        dnd_proxy,
        dnd_sources: HashMap::new(),
        dnd_sends: HashMap::new(),
        dnd_send_seq: 0,
        dnd_send_reads: HashMap::new(),
        dnd_send_props: 0,
        dnd_fetches: HashMap::new(),
        dnd_owned_at: 0,
        dnd_source_owned_at: 0,
        dnd_offer_objects: HashMap::new(),
        dnd_surface: None,
        drag_icon: None,
        desk_icon: None,
        raise_due: false,
        heard,
        xsel,
        dnd_requests: HashMap::new(),
        dnd_transfers: HashMap::new(),
        dnd_request_seq: 0,
        wl,
        tool_on: None,
        tool_buttons: Vec::new(),
        tool_motion: None,
        tool_presses: Vec::new(),
        dropped_buttons: HashSet::new(),
        synthetic_press: HashMap::new(),
        event_clock: event_clock(xwayland, coarse_resolution()),
        sync: None,
        settings: None,
        wm_announced: false,
        client_list: winsync::ClientList::new(),
        published_clients: None,
        work_area: false,
        input_time: 0,
        last_input: None,
        xdg_attention: winsync::Attention::new(),
        pending_x: VecDeque::new(),
        x_offset: None,
        decorations,
        decor: None,
        decor_error: None,
        button_layout: decor::Layout::parse("appmenu:minimize,maximize,close"),
        dark: std::env::var_os("XWLBRIDGE_DECOR_DARK").is_some_and(|v| !v.is_empty()),
        yaru: decor::yaru_theme(decor::default_gtk_theme(
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        )),
        windowbuttons,
        double_action: decor::TitlebarAction::ToggleMaximize,
        middle_action: decor::TitlebarAction::Lower,
        right_action: decor::TitlebarAction::Menu,
        title_desc: decor::DEFAULT_FONT.into(),
        text_scale: 1.0,
        blank_header: None,
        accent: "blue".into(),
        settings_origin: None,
        grab_rules: None,
        grab_rules_rx: None,
        check_alive_ms: ping::DEFAULT_MS,
        check_alive_rx: None,
        ping_clock: Instant::now,
        killer: Box::new(|pid| unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } == 0),
        engine_pid: super::engine_pid,
        auth_cookie,
        time_connections: 0,
        facts_subscribed: false,
        qh,
        wl_display,
        showings: 0,
        // (on in `run`: the agent's sprite is the process's)
        crossing: super::crossing::Fixer::off(root),
    };
    state.refresh_modmap();
    Ok(state)
}

#[allow(clippy::too_many_arguments)]
fn run(
    display: u32,
    devs: Devices,
    auth: &Auth,
    screen_mode: bool,
    decorations: bool,
    windowbuttons: Option<String>,
    hidpi: bool,
    desktop_files: bool,
    xwayland: bool,
    rules: crate::bridge::injectors::Rules,
    report_group: Box<dyn Fn(u32) + Send>,
) -> Result<(), AnyError> {
    let (x, screen) = super::connect(display, auth)?;
    CONNECTION_BASE.store(x.setup().resource_id_base, Ordering::Relaxed);
    let wl = WlConnection::connect_to_env()
        .map_err(|e| format!("no Wayland display to show windows on: {e}"))?;
    let mut queue: EventQueue<State> = wl.new_event_queue();
    let qh = queue.handle();
    // the ping thread reads this connection too: every wait on this queue
    // also polls its wake-up (wlwait)
    let wake = wlwait::QueueWake::new().map_err(|e| format!("can't make an eventfd: {e}"))?;
    let ping_qh = spawn_pinger(&wl).map_err(|e| format!("can't start the ping thread: {e}"))?;
    wl.display().get_registry(&qh, ());
    let mut state = new_state(
        x,
        screen,
        qh.clone(),
        ping_qh,
        wl.clone(),
        display,
        devs,
        auth.file.clone(),
        decorations,
        windowbuttons,
        hidpi,
        desktop_files,
        xwayland,
        report_group,
        auth.cookie,
    )?;
    state.rules = rules;
    state.programs = super::attrib::Programs::shared();
    state.driver_pressed = DRIVER_PRESSED.clone();
    // (or the first client's lookup would ask for it: `drives_desktop`)
    let _ = (state.x).extension_information(x11rb::protocol::res::X11_EXTENSION_NAME);
    let root = state.root;
    // -engine xwayland: the wlhost seat's devices go on the reverse master,
    // now and after every hierarchy change (seatwiring.rs); until they are,
    // the seat holds its input
    if let Some(seat) = super::engine_seat()
        && let Some(n) = seat.name()
    {
        match super::seatwiring::select_hierarchy(&state.x, root) {
            Ok(()) => {
                // (before the registry's binds: wl_seat goes up to v8 for it)
                state.seat_route = Some(seatroute::SeatRoute::new(seat.clone()));
                state.engine_seat = Some((seat, n));
                state.rewire(None);
            }
            Err(e) => crate::warning!(
                "-showwindows: can't follow the input devices ({e}): the Wayland seat's input stays held"
            ),
        }
    }
    // the core keyboard's route, on a connection of its own whose ClientPointer stays the core pointer
    match super::connect(display, auth) {
        Ok((route, _)) => state.attach_core_route(route),
        Err(e) => crate::warning!(
            "-showwindows: can't open the core keyboard's route ({e}): an X client's grab of the core keyboard \
             (dmenu, rofi) gets no desktop keys"
        ),
    }
    // V36: the early entries a bridge that was killed (or crashed) left are
    // removed before any window is handled (one small list per bridge; a
    // running bridge's is left alone), and a clean exit removes this one's
    if let Some(home) = state.generated_data_home() {
        let n = identity::sweep_early_lists(&home.join(identity::EARLY_LIST_DIR));
        if n > 0 {
            crate::log!(
                "-showwindows: removed {n} early desktop entry(s) a bridge that stopped without exiting left"
            );
        }
    }
    early::register(&state.provisional);
    // the core crossings' oracle: a connection that selects nothing else
    let oracle = match super::connect(display, auth) {
        Ok((c, _)) => Some(c),
        Err(e) => {
            crate::vlog!("-showwindows: no second X connection for the core crossings ({e})");
            None
        }
    };
    state.crossing = super::crossing::Fixer::new(
        &super::crossing::CORE_SPRITE,
        state.devs.pointer,
        state.devs.keyboard,
        root,
        oracle,
    );
    state.crossing.start(&state.x);
    // one background sweep of entries earlier runs wrote: the first window
    // must not wait on the filesystem
    if desktop_files
        && !screen_mode
        && let Some(dir) = state.generated_applications_dir()
    {
        let _ = std::thread::Builder::new()
            .name("xvfb-desktop-clean".into())
            .spawn(move || {
                match identity::migrate_generated(&dir) {
                    Ok(0) => {}
                    Ok(n) => crate::vlog!(
                        "-showwindows: moved {n} generated desktop entry(s) out of {}",
                        dir.join("xwlbridge").display()
                    ),
                    Err(e) => crate::vlog!(
                        "-showwindows: can't move generated desktop entries in {}: {e}",
                        dir.join("xwlbridge").display()
                    ),
                }
                match identity::clean_generated(&dir) {
                    Ok(n) => crate::vlog!(
                        "-showwindows: removed {n} stale generated desktop entry(s) from {}",
                        dir.display()
                    ),
                    Err(e) => crate::vlog!(
                        "-showwindows: can't clean generated desktop entries in {}: {e}",
                        dir.display()
                    ),
                }
            });
    }
    wake.roundtrip(&wl, &mut queue, &mut state, wlwait::SLOW_ROUNDTRIP)?;
    wake.roundtrip(&wl, &mut queue, &mut state, wlwait::SLOW_ROUNDTRIP)?;
    if state.compositor.is_none() || state.shm.is_none() || state.wm_base.is_none() {
        return Err(
            "the compositor lacks wl_compositor, wl_subcompositor, wl_shm or xdg_wm_base".into(),
        );
    }
    // mutter may hand a new surface of ours to its own Xwayland (`surfaces`)
    if state.surfaces.floor() > 0 {
        crate::vlog!(
            "-showwindows: our surfaces are numbered from {} (mutter's Xwayland surface association)",
            state.surfaces.floor()
        );
    }
    crate::log!(
        "-showwindows: showing the engine display's {} on the desktop (reverse master {:?}; pointer lock {}, viewporter {}, fractional scale {}, toplevel tags {})",
        if screen_mode {
            "screen as one window"
        } else {
            "windows"
        },
        state.devs,
        if state.constraints.is_some() && state.relative_manager.is_some() {
            "yes"
        } else {
            "no"
        },
        if state.viewporter.is_some() {
            "yes"
        } else {
            "no"
        },
        if state.fractional_manager.is_some() {
            "yes"
        } else {
            "no"
        },
        if state.tags.is_some() { "yes" } else { "no" },
    );
    match settings::Settings::install(&state.x, state.root, decorations && !screen_mode) {
        Ok(s) => {
            if s.scale != 0 {
                crate::log!(
                    "-showwindows: HiDPI settings published on the engine display (XSETTINGS + Xft.dpi)"
                );
            }
            state.settings = Some(s);
        }
        Err(e) => crate::warning!("-showwindows: can't publish HiDPI settings: {e}"),
    }
    if let Some(c) = state.compositor.as_ref() {
        // user data 0: no window's (the pointer ignores it)
        let none: Window = 0;
        let surface = state.surfaces.create(c, &qh, none);
        state.cursor = Some(CursorImage {
            surface,
            buffer: None,
            hot: (0, 0),
            scale: 1,
            image: None,
            serial: 0,
            blank: false,
        });
    }
    state.update_cursor();

    if decorations && !screen_mode {
        if let Some(layout) = state.windowbuttons.clone() {
            state.button_layout = decor::Layout::parse(&layout);
            crate::log!(
                "-showwindows: decorations: -windowbuttons={layout} overrides GNOME's button-layout"
            );
        }
        if state.subcompositor.is_none() {
            crate::warning!(
                "-showwindows: the compositor has no wl_subcompositor: no decorations (frames need their own header surface)"
            );
        } else {
            match decor::Painter::load(state.yaru, state.dark) {
                Ok(p) => {
                    let (cairo, pango) = p.versions();
                    crate::log!(
                        "-showwindows: decorations on (cairo {cairo}, pango {pango}; header {} px, margin {} px; buttons {:?}/{:?})",
                        decor::HEADER_HEIGHT,
                        decor::RESIZE_MARGIN,
                        state.button_layout.left,
                        state.button_layout.right
                    );
                    state.decor = Some(p);
                    // (the empty title's height, off any map's path)
                    state.blank_header_height();
                }
                Err(e) => {
                    crate::warning!(
                        "-showwindows: cairo/pango not found: frames without titles ({e})"
                    );
                    state.decor_error = Some(e);
                }
            }
        }
    }
    // the title bars' settings, before any window is considered: its first
    // frame has the look and the header height they give
    state.poll_settings();
    // mutter's keyboard grab rules, live (both modes: a grab of a window on
    // the screen window is decided the same way)
    {
        let (tx, rx) = std::sync::mpsc::channel();
        grabpolicy::watch(tx);
        state.grab_rules_rx = Some(rx);
    }
    // mutter's check-alive timeout, live (P2)
    {
        let (tx, rx) = std::sync::mpsc::channel();
        ping::watch(tx);
        state.check_alive_rx = Some(rx);
    }

    if screen_mode {
        state.show_screen(&qh, display)?;
    } else {
        if let Err(e) = state.announce_wm() {
            crate::warning!(
                "-showwindows: can't announce the window-manager requests it carries out: {e}"
            );
        }
        state.sync = start_sync(display, state.tags.is_some());
        let scale = state.scale();
        state.decor_scale(scale);
    }
    state.already_up(&qh)?;

    let xfd = state.x.stream().as_raw_fd();
    let sync_fd = state.sync.as_ref().map(|s| s.client.fd());
    let tray_token_fd = state.tray_tokens.fd();
    // what clients ask of the window manager, from the agent's RECORD
    // thread: its eventfd wakes us (see wmfacts)
    let facts_fd = super::wmfacts::subscribe();
    state.facts_subscribed = true;
    let mut facts_due = true;
    loop {
        // the entries the writer thread finished (the index and the app id's
        // resends follow the file), then the generated entries due: first, so
        // every commit made so far went out with the previous turn's flush (a
        // first commit made from a DamageNotify in the X events below must
        // not wait for the write)
        state.generated_entries_turn();
        // the core pointer's sprite as the agent last saw it
        state.crossing.refresh(&state.x);
        // (with their full sequence numbers: the window sync tells our own
        // configures' notifications from the clients' by them)
        while let Some((ev, seq)) = state.next_x_event()? {
            state.x_event(ev, seq, &qh);
        }
        state.late_keyboards_turn(Instant::now());
        // the initial commits of the windows those events showed
        state.flush_initial_commits();
        state.crossing.flush(&state.x);
        if std::mem::take(&mut facts_due) {
            state.wm_facts();
        }
        // a grab of the core keyboard started or ended (its focus events, RECORD's facts)
        state.core_route_turn();
        // the desktop's reports first: a pointer motion read in the same
        // wake-up is relative to where the desktop has the window now
        if state.sync.is_some() {
            state.sync_poll();
        }
        state.update_settings();
        state.desktop_resends_due();
        state.early_entries_due();
        state.axes_due();
        // (and armed: an event the ping thread reads for this queue from
        // here on wakes the poll below)
        wake.dispatch_pending(&mut queue, &mut state)?;
        state.after_dispatch(&qh);
        // anything the dispatch did may have queued X events (replies we
        // waited for read them in)
        while let Some((ev, seq)) = state.next_x_event()? {
            state.x_event(ev, seq, &qh);
        }
        state.crossing.flush(&state.x);
        // the X sizes the first configures asked for are known now
        state.first_frames_sized();
        state.dnd_tick();
        state.drag_icon_tick(monotonic_millis(), &qh);
        if state.sync.is_some() {
            state.sync_poll();
        }
        // what the reads above pulled in is worked before the poll waits on
        // the socket: the geometry and image replies carry the events queued
        // around them, and in the queue such an event waits for the next
        // wakeup, up to the second the poll sleeps without the sync's own
        // traffic
        while let Some((ev, seq)) = state.next_x_event()? {
            state.x_event(ev, seq, &qh);
        }
        state.late_keyboards_turn(Instant::now());
        // (a map those later reads pulled in: its initial commit, then its
        // chrome, before the poll)
        state.flush_initial_commits();
        state.crossing.flush(&state.x);
        state.x.flush()?;
        match wl.flush() {
            Ok(()) => {}
            // the compositor is slow to read: try again next time (review F7)
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(format!("Wayland connection lost: {e}").into()),
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut pfds = vec![
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            // (poll passes over a negative fd)
            libc::pollfd {
                fd: sync_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: facts_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: tray_token_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            // (its events are read at the top of the loop)
            libc::pollfd {
                fd: state.core_route.fd().unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            // (the writer thread's answers are worked at the top of the loop)
            libc::pollfd {
                fd: state.entry_io.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // the selection engine's transfer fds (a conversion streaming in or
        // out); the fixed ones above keep their places for the checks below
        let xsel_base = pfds.len();
        for (fd, interest) in state.xsel.fds() {
            pfds.push(libc::pollfd {
                fd,
                events: match interest {
                    super::xsel::Interest::Read => libc::POLLIN,
                    super::xsel::Interest::Write => libc::POLLOUT,
                },
                revents: 0,
            });
        }
        let mut timeout = state
            .sync_timeout_ms()
            .into_iter()
            .chain(state.commit_timeout_ms())
            .chain(state.desktop_resend_timeout_ms())
            .chain(state.pending_entry_timeout_ms())
            .chain(state.early_entry_timeout_ms())
            .chain(state.icon_recheck_timeout_ms())
            .chain(state.pending_lock_timeout_ms())
            .chain(state.ping_timeout_ms())
            .chain(state.axes_timeout_ms())
            .chain(state.late_keyboards_timeout_ms())
            .min()
            .unwrap_or(1000);
        if let Some(deadline) = state
            .dnd
            .deadline()
            .into_iter()
            .chain(state.drag_icon_deadline())
            .min()
        {
            let wait = deadline
                .saturating_sub(monotonic_millis())
                .min(u64::try_from(timeout.max(0)).unwrap_or(1000));
            timeout = i32::try_from(wait).unwrap_or(0);
        }
        if let Some(deadline) = state.xsel.next_deadline() {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u128::try_from(timeout.max(0)).unwrap_or(1000));
            timeout = i32::try_from(wait).unwrap_or(0);
        }
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        if n > 0 {
            for p in &pfds[xsel_base..] {
                if p.revents != 0 {
                    state.xsel_ready(p.fd);
                }
            }
        }
        facts_due = n > 0 && pfds[4].revents != 0;
        if n > 0 && pfds[5].revents != 0 {
            state.tray_tokens.drain();
        }
        if n > 0 && pfds[1].revents != 0 {
            if let Err(e) = guard.read()
                && !matches!(&e, wayland_client::backend::WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
            {
                return Err(format!("Wayland connection lost: {e}").into());
            }
        } else {
            drop(guard);
        }
    }
}

impl State {
    fn screen_mode(&self) -> bool {
        self.canvas.is_some()
    }

    fn client_of(&self, w: Window) -> u32 {
        w & !self.resource_mask
    }

    /// Whether `w` is the bridge's own window (see [`bridge_window`]).
    fn bridge_window(&self, w: Window) -> bool {
        bridge_window(w, self.resource_mask, self.x.setup().resource_id_base)
    }

    /// WM_HINTS as 32-bit values (empty: none).
    fn wm_hints(&self, w: Window) -> Vec<u32> {
        self.x
            .get_property(false, w, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, 0, 9)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// `_MOTIF_WM_HINTS` as 32-bit values (empty: none).
    fn motif_hints(&self, w: Window) -> Vec<u32> {
        self.x
            .get_property(false, w, self.atoms.motif_wm_hints, AtomEnum::ANY, 0, 5)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// `_NET_WM_WINDOW_OPACITY` as the CARDINAL the client wrote (`None`:
    /// absent), which mutter reads at manage and on every change.
    fn window_opacity(&self, w: Window) -> Option<u32> {
        let r = self
            .x
            .get_property(
                false,
                w,
                self.atoms.net_wm_window_opacity,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?;
        (r.format == 32).then(|| r.value32()?.next()).flatten()
    }

    /// `_GTK_FRAME_EXTENTS` (left, right, top, bottom) when the client set it:
    /// the toolkit draws its own header bar and shadow.
    fn gtk_frame_extents(&self, w: Window) -> Option<[i32; 4]> {
        let r = self
            .x
            .get_property(
                false,
                w,
                self.atoms.gtk_frame_extents,
                AtomEnum::CARDINAL,
                0,
                4,
            )
            .ok()?
            .reply()
            .ok()?;
        if r.format != 32 {
            return None;
        }
        let v: Vec<u32> = r.value32()?.collect();
        (v.len() == 4).then(|| [v[0] as i32, v[1] as i32, v[2] as i32, v[3] as i32])
    }

    /// The section 5.1 decision for `w`, from the properties it declares.
    fn frame_decision(&self, w: Window, no_input: bool) -> decor::Decision {
        let kind = self.window_type(w);
        let motif = self.motif_hints(w);
        let gtk = self.gtk_frame_extents(w);
        let hints = self.normal_hints(w);
        decor::decide(Some(kind.as_str()), &motif, gtk, no_input, &hints)
    }

    /// The work area in X pixels, or the X screen while the desktop's layout
    /// is not known.
    fn work_area_size(&self) -> (i32, i32) {
        self.sync
            .as_ref()
            .and_then(|s| s.work_area(self.screen))
            .map_or((i32::from(self.screen.0), i32::from(self.screen.1)), |r| {
                (r.w, r.h)
            })
    }

    /// mutter's features for `w` (`wmstate::features`), from what it declares
    /// and the type and skip-taskbar the bridge keeps for it.
    fn mutter_features_for(
        &self,
        w: Window,
        kind: wmstate::Type,
        skip_taskbar: bool,
        fullscreen: bool,
    ) -> wmstate::Features {
        let motif = self.motif_hints(w);
        let ((minw, minh), (maxw, maxh)) = size_limits(&self.normal_hints(w));
        wmstate::features(
            &motif,
            (minw, minh),
            (maxw, maxh),
            self.work_area_size(),
            kind,
            skip_taskbar,
            fullscreen,
        )
    }

    /// What the compositor carries out of features `f` for `w`: xdg-shell v5
    /// says which actions it does (`wm_capabilities`). A request it does not
    /// support is ignored, so its button and allowed action are not shown
    /// either.
    fn carried_features(&self, w: Window, mut f: wmstate::Features) -> wmstate::Features {
        if let Some(c) = self.windows.get(&w).and_then(|s| s.capabilities) {
            f.maximize &= c.maximize;
            f.fullscreen &= c.fullscreen;
            f.minimize &= c.minimize;
        }
        f
    }

    /// mutter's features for `w` as far as the compositor carries them out.
    fn features_for(
        &self,
        w: Window,
        kind: wmstate::Type,
        skip_taskbar: bool,
        fullscreen: bool,
    ) -> wmstate::Features {
        let f = self.mutter_features_for(w, kind, skip_taskbar, fullscreen);
        self.carried_features(w, f)
    }

    /// mutter's features for shown toplevel `w`.
    fn window_features(&self, w: Window) -> wmstate::Features {
        self.windows
            .get(&w)
            .filter(|s| matches!(s.role, Role::Toplevel(_)))
            .map_or_else(wmstate::Features::default, |s| {
                self.features_for(w, s.kind, s.skip_taskbar, s.fullscreen || s.wm.fullscreen)
            })
    }

    /// Re-reads `w`'s features (after `WM_NORMAL_HINTS`, `_MOTIF_WM_HINTS`,
    /// `_NET_WM_WINDOW_TYPE`, skip-taskbar or the extension's features
    /// changed): the header's buttons follow them, and
    /// `_NET_WM_ALLOWED_ACTIONS` is published.
    fn refresh_actions(&mut self, w: Window) {
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        if !matches!(s.role, Role::Toplevel(_)) {
            return;
        }
        let fullscreen = s.fullscreen || s.wm.fullscreen;
        if fullscreen {
            // the header is hidden: only the allowed-actions hint follows
            // (the buttons are worked out again when it leaves fullscreen)
            self.publish_allowed_actions(w);
            return;
        }
        let kind = s.kind;
        let skip_taskbar = s.skip_taskbar;
        let motif = self.motif_hints(w);
        let gtk = self.gtk_frame_extents(w);
        let no_input = self.takes_no_input(w);
        let features = self.features_for(w, kind, skip_taskbar, fullscreen);
        let hints = self.normal_hints(w);
        let decision =
            decor::decide(Some(type_name(kind)), &motif, gtk, no_input, &hints).actions(&features);
        let layout = self.button_layout.clone();
        let mut changed = false;
        if let Some(s) = self.windows.get_mut(&w) {
            if s.decision != decision {
                s.decision = decision;
                changed = true;
            }
            if let Some(c) = s.chrome.as_mut() {
                // the controls GNOME's own X11 frame draws (its frames
                // client's rule, re-run on every _MOTIF_WM_HINTS and
                // WM_NORMAL_HINTS change)
                let shown = layout.shown(&s.decision);
                if c.state.layout != shown {
                    c.state.layout = shown;
                    c.drop_buffers();
                    c.dirty = true;
                    c.shadow_dirty = true;
                    changed = true;
                }
            }
        }
        if changed {
            self.paint_header(w);
        }
        self.publish_allowed_actions(w);
    }

    /// A run of mutter's `meta_window_recalc_features` on shown toplevel `w`
    /// (its construction, or a change of what its features come from), and
    /// the `_NET_WM_ALLOWED_ACTIONS` write that follows it when mutter makes
    /// one: while the window is constructed whenever a property it reads at
    /// manage recalculated its features, and afterwards only when close,
    /// minimise, move or resize changed (`wmstate::AllowedHint`;
    /// core/window.c:6057-6067). A window with every action and no such
    /// property has no hint (measured, S4: a plain probe has none; GTK 3's own
    /// windows write `WM_NORMAL_HINTS` that are mutter's defaults). The
    /// hint names the actions of the run that wrote it, so a later change of
    /// maximise alone leaves it as it was.
    fn publish_allowed_actions(&mut self, w: Window) {
        if !self.wm_announced {
            return;
        }
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        if !matches!(s.role, Role::Toplevel(_)) {
            return;
        }
        let kind = s.kind;
        let features =
            self.mutter_features_for(w, kind, s.skip_taskbar, s.fullscreen || s.wm.fullscreen);
        if let Some(s) = self.windows.get_mut(&w) {
            s.allowed.recalc(features, kind);
        }
        self.write_allowed_actions(w);
    }

    /// Writes `_NET_WM_ALLOWED_ACTIONS` for shown toplevel `w` with the
    /// actions mutter last wrote (none: it wrote none), when that differs from
    /// what was written last. What only the bridge decides changes it at no
    /// run of mutter's: BELOW and CHANGE_DESKTOP are left out when the window
    /// extension lacks the feature that carries them out, and an action the
    /// compositor does not carry out is left out.
    fn write_allowed_actions(&mut self, w: Window) {
        if !self.wm_announced {
            return;
        }
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        if !matches!(s.role, Role::Toplevel(_)) {
            return;
        }
        let Some(features) = s.allowed.features() else {
            return;
        };
        let features = self.carried_features(w, features);
        let (below, workspace) = self.sync.as_ref().map_or((false, false), |sync| {
            (
                self.reach().state && sync.has("below"),
                self.reach().state && sync.has("workspace"),
            )
        });
        let names = wmstate::allowed_actions(features, below, workspace);
        let atoms: Vec<u32> = names.iter().map(|name| self.atoms.action(name)).collect();
        let vlog = names.join(" ");
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if let Some(v) = s.allowed.write(atoms) {
            crate::vlog!("-showwindows: {w:#x}'s _NET_WM_ALLOWED_ACTIONS: [{vlog}]");
            let _ = self.x.change_property32(
                PropMode::REPLACE,
                w,
                self.atoms.net_wm_allowed_actions,
                AtomEnum::ATOM,
                &v,
            );
        }
    }

    /// Publishes `_NET_FRAME_EXTENTS` on a framed client as mutter does: its
    /// title bar on top (X pixels), maximised too (mutter keeps an X11
    /// window's title bar there), and 0,0,0,0 *written* while it is
    /// fullscreen (meta-frame.c / window-x11.c write the property whenever
    /// the borders change, never delete it).  mutter writes it only for
    /// windows with a frame (window-x11.c:1355-1375): an unframed window
    /// keeps whatever it was told (a pre-map request's answer).
    fn publish_frame_extents(&self, w: Window) {
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        let extents = if s.chrome.is_some() && s.fullscreen {
            [0, 0, 0, 0]
        } else if s.frame.is_framed() {
            // EWMH frame extents are X pixels (the client's coordinate space)
            [0, 0, self.frame_x(s.frame).header as u32, 0]
        } else {
            return;
        };
        let _ = self.x.change_property32(
            PropMode::REPLACE,
            w,
            self.atoms.net_frame_extents,
            x11rb::protocol::xproto::AtomEnum::CARDINAL,
            &extents,
        );
    }

    /// Answers `_NET_REQUEST_FRAME_EXTENTS` for a window that is not shown
    /// yet (Java, Qt and GTK read the extents to size their own saved
    /// geometry) as mutter 50.1 does for one it does not manage: 0,0,0,0,
    /// framed later or not (x11/events.c, `process_request_frame_extents`,
    /// called only without a window; measured on GNOME 50.1's own Xwayland).
    /// The real extents are written once the window is framed
    /// (`publish_frame_extents`), and a shown window that asks (mpv, at every
    /// start) keeps what it has: mutter answers nothing then.
    fn answer_frame_extents(&self, w: Window) {
        if !self.decorations || self.subcompositor.is_none() || self.windows.contains_key(&w) {
            return;
        }
        let _ = self.x.change_property32(
            PropMode::REPLACE,
            w,
            self.atoms.net_frame_extents,
            x11rb::protocol::xproto::AtomEnum::CARDINAL,
            &[0, 0, 0, 0],
        );
        crate::vlog!("-showwindows: {w:#x} asked for its frame extents before mapping: 0,0,0,0");
    }

    /// The frame's metrics in force (the painter's, or the theme's before
    /// cairo/pango loaded).
    fn decor_metrics(&self) -> decor::Metrics {
        self.decor.as_ref().map_or_else(
            || decor::Metrics::theme(self.yaru, self.dark),
            |p| p.metrics(),
        )
    }

    /// Applies a GNOME settings snapshot: layout, actions, font, scheme and
    /// accent, then repaints the headers once (not per client frame).
    fn apply_settings(&mut self, s: &decor_settings::Settings) {
        self.dark = s.dark;
        self.yaru = decor::yaru_theme(&s.gtk_theme);
        let (yaru, dark) = (self.yaru, self.dark);
        if let Some(p) = self.decor.as_mut() {
            p.set_theme(yaru, dark);
        }
        self.button_layout = self.windowbuttons.as_deref().map_or_else(
            || decor::Layout::parse(&s.button_layout),
            decor::Layout::parse,
        );
        self.double_action = s.double_click;
        self.middle_action = s.middle_click;
        self.right_action = s.right_click;
        let font_before = (self.title_desc.clone(), self.text_scale);
        self.title_desc = s.font_name.clone();
        self.text_scale = s.text_scale;
        let font_changed = font_before != (self.title_desc.clone(), self.text_scale);
        self.accent = s.accent.clone();
        // the first header painted with a new title font loads its face:
        // done now, off any map's path (v_firstframe A4b)
        if font_changed && let Some(p) = self.decor.as_ref() {
            p.warm(Some(&self.title_desc), self.text_scale);
        }
        // and the empty title's height a new frame is decided with
        if font_changed {
            self.blank_header = None;
            self.blank_header_height();
        }
        if self.settings_origin != Some(s.origin) {
            self.settings_origin = Some(s.origin);
            crate::log!(
                "-showwindows: decorations follow GNOME's settings ({}): button-layout {:?}/{:?}{}, actions {}/{}/{}, font {}, text-scaling-factor {}, gtk-theme {} ({} palette), color-scheme {}, accent {}",
                s.origin,
                self.button_layout.left,
                self.button_layout.right,
                if self.windowbuttons.is_some() {
                    " (-windowbuttons)"
                } else {
                    ""
                },
                self.double_action.as_str(),
                self.middle_action.as_str(),
                self.right_action.as_str(),
                self.title_desc,
                self.text_scale,
                s.gtk_theme,
                if self.yaru { "Yaru" } else { "Adwaita" },
                if self.dark { "prefer-dark" } else { "default" },
                self.accent,
            );
        }
        crate::vlog!(
            "-showwindows: decor settings applied: dark {}, yaru {}, layout {:?}/{:?}, font {:?} x {}",
            self.dark,
            self.yaru,
            self.button_layout.left,
            self.button_layout.right,
            self.title_desc,
            self.text_scale
        );
        let layout = self.button_layout.clone();
        let font = Some(self.title_desc.clone());
        let text_scale = self.text_scale;
        for (_, sh) in self.windows.iter_mut() {
            if let Some(c) = sh.chrome.as_mut() {
                let shown = layout.shown(&sh.decision);
                if c.state.layout != shown
                    || c.state.font != font
                    || c.state.text_scale != text_scale
                    || c.state.dark != dark
                    || c.state.yaru != yaru
                {
                    c.state.layout = shown;
                    c.state.font = font.clone();
                    c.state.text_scale = text_scale;
                    c.state.dark = dark;
                    c.state.yaru = yaru;
                    c.drop_buffers();
                    c.dirty = true;
                    c.shadow_dirty = true;
                }
            }
        }
        // the title line's height follows the font: every framed window's
        // header takes its new height (`reheader`), as GNOME's own X11
        // frames follow font-name and text-scaling-factor live
        if font_changed {
            let framed: Vec<Window> = self
                .windows
                .iter()
                .filter(|(_, s)| s.chrome.is_some())
                .map(|(w, _)| *w)
                .collect();
            for w in framed {
                self.reheader(w);
            }
        }
    }

    /// The title bar's height (logical px) for a window titled `title` under
    /// the font settings in force: GNOME's own X11 frame's
    /// `max(37, max(30, L) + 7)` for the title line L (`Painter::title_line`);
    /// [`decor::HEADER_HEIGHT`] without cairo/pango.
    fn header_height_for(&self, title: &str) -> i32 {
        self.decor.as_ref().map_or(decor::HEADER_HEIGHT, |p| {
            decor::header_height(p.title_line(&self.title_desc, 96.0 * self.text_scale, title))
        })
    }

    /// [`header_height_for`](Self::header_height_for) of an empty title, the
    /// height `show` decides a new frame with: measured once per font
    /// settings (`blank_header`; `apply_settings` measures it when they
    /// change), so the map path lays out no title line for it.
    fn blank_header_height(&mut self) -> i32 {
        match &self.blank_header {
            Some((desc, scale, h))
                if *desc == self.title_desc
                    && *scale == self.text_scale
                    && self.decor.is_some() =>
            {
                *h
            }
            _ => {
                let h = self.header_height_for("");
                if self.decor.is_some() {
                    self.blank_header = Some((self.title_desc.clone(), self.text_scale, h));
                }
                h
            }
        }
    }

    /// Applies the title bars' settings when they are new.
    fn poll_settings(&mut self) {
        let settings = self.settings.as_mut();
        if let Some(s) = settings.and_then(settings::Settings::title_bars) {
            self.apply_settings(&s);
        }
    }

    /// The resize border of a client-side-decorated (CSD) window: the
    /// `_GTK_FRAME_EXTENTS` shadow margins around its content are the frame's
    /// resize border, as a window manager's frame is on Xwayland.  The client
    /// does not treat them as content (GTK's own CSD hit-test is inside the
    /// content), so without this a drag at the frame's bottom-right corner
    /// reaches the client and does nothing.  `p` is content-local logical.
    fn csd_edge(&self, w: Window, p: (f64, f64)) -> Option<decor::Edge> {
        let s = self.windows.get(&w)?;
        if s.frame.is_framed() || !matches!(s.role, Role::Toplevel(_)) {
            return None;
        }
        let ext = s.csd?;
        // (an edge the desktop constrains is no resize border, and the other
        // edge has a corner of the two alone, as GTK 3's own border windows
        // go by `_GTK_EDGE_CONSTRAINTS`: gtkwindow.c `update_border_windows`)
        let edge = csd_edge_at(p, (s.width, s.height), ext, self.scale())?;
        decor::Edge::of_sides(edge.sides() & !s.edges.constrained())
    }

    /// Asks the desktop to resize shown toplevel `w` from `edge` for the press
    /// `serial`, and keeps which dimensions the user drags (an aspect ratio
    /// moves the other one after it: `snap_resize`). Whether it was asked.
    fn start_resize(&mut self, w: Window, serial: u32, edge: xdg_toplevel::ResizeEdge) -> bool {
        let (Some(seat), Some(s)) = (self.seat.as_ref(), self.windows.get_mut(&w)) else {
            return false;
        };
        let Role::Toplevel(t) = &s.role else {
            return false;
        };
        t.resize(seat, serial, edge);
        s.dragged = DraggedSide::asked(edge);
        self.grab_asked = true;
        true
    }

    /// The desktop gave the keyboard or the pointer to a shown window: no
    /// grab of the desktop's holds them, so a resize drag that had begun is
    /// over and its side with it (`DraggedSide`).
    fn resize_grab_over(&mut self) {
        for (w, s) in &mut self.windows {
            let side = s.dragged.side;
            if s.dragged.grab_over() {
                // (a held step keeps the side: `Configured::dragged`)
                let held = if s.deferred_resize.is_some() {
                    ", a step is held"
                } else {
                    ""
                };
                crate::vlog!(
                    "-showwindows: {w:#x} the resize drag is over ({side:?}{held}): its side ends with it"
                );
            }
        }
    }

    /// A press in a CSD window's shadow resize border: starts the desktop's
    /// interactive resize.  The client did not ask for this itself: GTK's CSD
    /// shadow margins are not its content, so it ignores a press there (which
    /// still reaches X, like a press on a window manager's frame window).
    fn csd_press(&mut self, w: Window, button: u32, serial: u32, p: (f64, f64)) -> bool {
        if button != 1 {
            return false;
        }
        let Some(edge) = self.csd_edge(w, p) else {
            return false;
        };
        if !self.start_resize(w, serial, toplevel_edge(edge)) {
            return false;
        }
        crate::log!("-showwindows: {w:#x} CSD shadow border: resize ({edge:?}) from the press");
        // The compositor has the resize grab.  The press also goes to X, as it
        // would on a window manager's frame window: consuming it here left the
        // X button state without the press that the client's later clicks
        // follow (GTK 4 stopped treating the next double-click as one and did
        // not maximise), while the client ignores a press in its own shadow.
        false
    }

    /// The frame under the content-local point `p` (logical) of shown
    /// window `w`: R's zones ([`decor::FrameGeom::hit`]), and none on a
    /// window that cannot be resized: R's frame is not resizable when the
    /// client's WM_NORMAL_HINTS minimum is its maximum (mutter-x11-frames
    /// `frame_sync_wm_normal_hints` calls `gtk_window_set_resizable`), so its
    /// margins take the press and do nothing, under the default cursor
    /// (README-margins.md, the fixed-size table).  `decision.resize` is
    /// mutter's `recalc_features` (`Decision::actions`).
    fn frame_hit(&self, w: Window, p: (f64, f64)) -> decor::Hit {
        let Some(s) = self.windows.get(&w) else {
            return decor::Hit::Outside;
        };
        if !s.frame.is_framed() {
            return decor::Hit::Content;
        }
        // the hit test and the header's button layout are logical; the X
        // content size is X pixels (S times too large at 2x)
        let content = content_logical(i32::from(s.width), i32::from(s.height), self.scale());
        let (ox, oy) = s.frame.content_origin();
        match s
            .frame
            .hit((p.0 + f64::from(ox), p.1 + f64::from(oy)), content)
        {
            decor::Hit::Edge(_) if !s.decision.resize => decor::Hit::Border,
            h => h,
        }
    }

    /// The header button under the content-local point `p`, if any: the
    /// header is the content wide at the left margin (make_chrome), the band
    /// above the content, so its buttons are laid out on the content width
    /// at header-local `(p.0, p.1 + header)`.
    fn header_button_at(&self, w: Window, p: (f64, f64)) -> Option<decor::Button> {
        let s = self.windows.get(&w)?;
        if !s.frame.is_framed() {
            return None;
        }
        let hh = f64::from(s.frame.header.max(0));
        // (the X pixel the pointer is in, as R's frame gets it)
        let px = f64::from(self.scale());
        let hp = ((p.0 * px).floor() / px, ((p.1 + hh) * px).floor() / px);
        let content = content_logical(i32::from(s.width), i32::from(s.height), self.scale());
        if !(hp.1 >= 0.0 && hp.1 < hh && hp.0 >= 0.0 && hp.0 < f64::from(content.0)) {
            return None;
        }
        let layout = s.chrome.as_ref().map(|c| &c.state.layout)?;
        decor::hit_button(
            &self.decor_metrics(),
            f64::from(content.0),
            s.frame.header,
            layout,
            hp,
        )
    }

    /// A press at `p` is the second of a double click on `w`'s title bar.
    fn title_clicked_again(&self, w: Window, p: (f64, f64)) -> bool {
        self.last_title_click.is_some_and(|(lw, t0, x0, y0)| {
            lw == w
                && t0.elapsed().as_millis() < 400
                && (p.0 - x0).abs() < 5.0
                && (p.1 - y0).abs() < 5.0
        })
    }

    /// The header action of a press at content-local `p`: true when the
    /// frame consumed it (the press never reaches X). `serial` is the
    /// wl_pointer press serial, which `move`/`resize`/`show_window_menu`
    /// need.
    fn header_press(&mut self, w: Window, button: u32, serial: u32, p: (f64, f64)) -> bool {
        let Some(s) = self.windows.get(&w) else {
            return false;
        };
        if !s.frame.is_framed() {
            return false;
        }
        let Role::Toplevel(t) = &s.role else {
            return false;
        };
        let t = t.clone();
        let decision = s.decision;
        let maximized = s.maximized;
        // a button first (the whole header band)
        if let Some(b) = self.header_button_at(w, p) {
            let double = button == 1 && self.title_clicked_again(w, p);
            // GTK's title bar takes a click on it and a second one beside
            // it, on a control, as its double click, and the other buttons
            // on a control as on the title
            let action = match (button, self.control_held.is_none()) {
                (1, _) if double => Some(self.double_action),
                (2, true) => Some(self.middle_action),
                (3, true) => Some(self.right_action),
                _ => None,
            };
            if !double {
                let menu = action == Some(decor::TitlebarAction::Menu);
                self.control_pressed(w, b, button, serial, p, menu);
            }
            let Some(action) = action else {
                return true;
            };
            self.last_title_click = None;
            self.titlebar_action(w, &t, action, serial, p, maximized, decision);
            return true;
        }
        match self.frame_hit(w, p) {
            decor::Hit::Title => {
                let (action, double) = if button == 1 {
                    let double = self.title_clicked_again(w, p);
                    self.last_title_click = Some((w, Instant::now(), p.0, p.1));
                    if double {
                        self.last_title_click = None;
                        (self.double_action, true)
                    } else {
                        // the first press moves the window, as on GNOME: the
                        // compositor owns the drag from the press serial
                        if let Some(seat) = self.seat.as_ref() {
                            crate::log!(
                                "-showwindows: {w:#x} header: move at the press (serial {serial})"
                            );
                            self.header_press_at = Some(Instant::now());
                            t._move(seat, serial);
                            self.grab_asked = true;
                        }
                        return true;
                    }
                } else if button == 2 {
                    (self.middle_action, false)
                } else if button == 3 {
                    (self.right_action, false)
                } else {
                    return true;
                };
                crate::log!(
                    "-showwindows: {w:#x} header: {} click action {:?}{}",
                    button,
                    action.as_str(),
                    if double { " (double)" } else { "" }
                );
                self.titlebar_action(w, &t, action, serial, p, maximized, decision);
                true
            }
            decor::Hit::Edge(e) if button == 1 => {
                if self.start_resize(w, serial, resize_edge(e)) {
                    crate::log!(
                        "-showwindows: {w:#x} frame: resize {e:?} at the press (serial {serial})"
                    );
                    self.header_press_at = Some(Instant::now());
                }
                true
            }
            // R's frame takes a press on its other pixels and does nothing:
            // other buttons on a zone, its dead bands, a fixed-size window's
            // margins
            decor::Hit::Edge(_) | decor::Hit::Border => {
                crate::vlog!("-showwindows: {w:#x} frame: press on the frame's border swallowed");
                true
            }
            decor::Hit::Content | decor::Hit::Outside => false,
        }
    }

    /// GNOME's window menu (minimise, maximise, move, resize, always on top,
    /// workspace, close) at the content-local point `p`.  xdg_toplevel's
    /// show_window_menu takes a *surface-local* point (mutter opens the menu
    /// at the surface's buffer rect plus it, meta-wayland-xdg-shell.c
    /// xdg_toplevel_show_window_menu), so the content origin is added; R's
    /// frame sends the pointer's whole root pixel (`_GTK_SHOW_WINDOW_MENU`),
    /// so the menu opens at the pointer's pixel: floored, as R's.
    fn show_window_menu(
        &mut self,
        w: Window,
        t: &xdg_toplevel::XdgToplevel,
        serial: u32,
        p: (f64, f64),
    ) {
        self.show_window_menu_at(t, serial, window_menu_point(self.frame_of(w), p));
    }

    /// GNOME's window menu at the surface-local point `at` (logical).
    pub(super) fn show_window_menu_at(
        &mut self,
        t: &xdg_toplevel::XdgToplevel,
        serial: u32,
        at: (i32, i32),
    ) {
        let Some(seat) = self.seat.as_ref() else {
            return;
        };
        t.show_window_menu(seat, serial, at.0.max(0), at.1.max(0));
        self.grab_asked = true;
    }

    /// Carries out a titlebar click action. `lower` has no xdg_toplevel
    /// request (mutter owns stacking), so it is consumed and logged rather
    /// than emulated.
    #[allow(clippy::too_many_arguments)]
    fn titlebar_action(
        &mut self,
        w: Window,
        t: &xdg_toplevel::XdgToplevel,
        action: decor::TitlebarAction,
        serial: u32,
        p: (f64, f64),
        maximized: bool,
        decision: decor::Decision,
    ) {
        match action {
            // an unmaximise always works (the v_ssdheader spec's F6, as the
            // maximise control's restore in `header_press`): a maximised
            // window whose maximise function went away (its features,
            // Motif functions or size hints changed while it was maximised)
            // is never left without its way back; a maximise only with the
            // function
            decor::TitlebarAction::ToggleMaximize if maximized => t.unset_maximized(),
            decor::TitlebarAction::ToggleMaximize if decision.maximize => t.set_maximized(),
            decor::TitlebarAction::Maximize if decision.maximize => t.set_maximized(),
            decor::TitlebarAction::Minimize if decision.minimize => t.set_minimized(),
            decor::TitlebarAction::Menu => self.show_window_menu(w, t, serial, p),
            decor::TitlebarAction::Lower => {
                crate::vlog!("-showwindows: titlebar lower: mutter owns stacking; nothing to send")
            }
            _ => {}
        }
    }

    /// The cursor of the frame under the pointer: R's frame shows a resize
    /// cursor on its zones and the default cursor everywhere else on it (the
    /// header, its buttons, the dead bands, a fixed-size window's margins);
    /// None over the content, which shows the X client's cursor.  A CSD
    /// client's shadow border has its edge cursors (`csd_edge`).
    fn frame_cursor(&self) -> Option<wp_cursor_shape_device_v1::Shape> {
        let w = self.pointer_on?;
        let s = self.windows.get(&w)?;
        let p = self.pointer_s?;
        if !s.frame.is_framed() {
            return self.csd_edge(w, p).map(cursor_shape);
        }
        match self.frame_hit(w, p) {
            decor::Hit::Edge(e) => Some(cursor_shape(e)),
            decor::Hit::Title | decor::Hit::Border => {
                Some(wp_cursor_shape_device_v1::Shape::Default)
            }
            decor::Hit::Content | decor::Hit::Outside => None,
        }
    }

    /// Sets the frame's cursor through wp_cursor_shape_v1 when the pointer
    /// moves onto the frame or between its zones, and restores the X cursor
    /// when it is back over the content.
    fn update_edge_cursor(&mut self) {
        let shape = self.frame_cursor();
        if shape == self.edge_cursor {
            return;
        }
        self.edge_cursor = shape;
        if let Some(e) = shape
            && let Some(dev) = self.cursor_shape.as_ref()
        {
            dev.set_shape(self.enter_serial, e);
            return;
        }
        // back over the client (or no cursor-shape protocol): the X cursor
        self.apply_cursor();
    }

    /// The content-local point of a pointer event on `surface`: the content
    /// surface's points are surface-local (the content starts at the frame's
    /// origin); the header's own x is the content-local one already (it sits
    /// at the left margin), its y above the content.
    fn surface_point(
        &self,
        surface: &wl_surface::WlSurface,
        x: f64,
        y: f64,
    ) -> Option<(Window, (f64, f64))> {
        let (w, header) = if let Some(&w) = surface.data::<Window>() {
            (w, false)
        } else {
            match *surface.data::<Target>()? {
                Target::Header(w) => (w, true),
                // the shadow has an empty input region: it never gets a point
                Target::Shadow(_) | Target::Content(_) => return None,
            }
        };
        let frame = self.frame_of(w);
        let (ox, oy) = frame.content_origin();
        let p = if header {
            // the header subsurface is at the visible frame's origin, the
            // content wide: its x is the content's, its y a header above it
            (x, y - f64::from(frame.header.max(0)))
        } else {
            (x - f64::from(ox), y - f64::from(oy))
        };
        Some((w, p))
    }

    /// WM_NORMAL_HINTS as 32-bit values (empty: none).
    fn normal_hints(&self, w: Window) -> Vec<u32> {
        self.x
            .get_property(
                false,
                w,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                0,
                18,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// WM_HINTS: (takes input, starts iconic).
    fn hints(&self, w: Window) -> (bool, bool) {
        let v = self.wm_hints(w);
        let flags = v.first().copied().unwrap_or(0);
        let input = if flags & 1 != 0 {
            v.get(1).copied().unwrap_or(1) != 0
        } else {
            true
        };
        let iconic = flags & 2 != 0 && v.get(2).copied() == Some(3);
        (input, iconic)
    }

    fn protocols(&self, w: Window) -> Vec<u32> {
        self.x
            .get_property(false, w, self.atoms.wm_protocols, AtomEnum::ATOM, 0, 64)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect::<Vec<u32>>()))
            .unwrap_or_default()
    }

    /// Whether `w` never takes the keyboard: WM_HINTS input false and no
    /// WM_TAKE_FOCUS (ICCCM's "No Input" model), as on-screen keyboards ask.
    fn takes_no_input(&self, w: Window) -> bool {
        !self.hints(w).0 && !self.protocols(w).contains(&self.atoms.wm_take_focus)
    }

    /// The windows that are up as the bridge begins: no MapNotify comes for
    /// them.
    fn already_up(&mut self, qh: &QueueHandle<State>) -> Result<(), AnyError> {
        let tree = self.x.query_tree(self.root)?.reply()?;
        let mut asked = Vec::with_capacity(tree.children.len());
        for w in &tree.children {
            asked.push(self.x.get_window_attributes(*w)?);
        }
        for (w, attrs) in tree.children.iter().zip(asked) {
            if attrs
                .reply()
                .is_ok_and(|a| a.map_state != MapState::UNMAPPED)
            {
                self.mapped.insert(*w);
            }
        }
        for w in tree.children {
            self.consider(w, qh);
        }
        Ok(())
    }

    /// Shows `w` if it is a mapped top-level InputOutput window.
    fn consider(&mut self, w: Window, qh: &QueueHandle<State>) {
        #[cfg(test)]
        self.map_steps.push((w, "consider"));
        if self.windows.contains_key(&w) || w == self.root || self.bridge_window(w) {
            return;
        }
        if self.tray_icon(w) {
            return;
        }
        let Ok(Ok(attrs)) = self.x.get_window_attributes(w).map(|c| c.reply()) else {
            return;
        };
        if attrs.map_state != MapState::VIEWABLE || attrs.class != WindowClass::INPUT_OUTPUT {
            return;
        }
        if self.screen_mode() {
            if let Err(e) = self.add_member(w, attrs.override_redirect, attrs.visual) {
                crate::vlog!("-showscreen: can't composite {w:#x}: {e}");
            }
            return;
        }
        let result = if attrs.override_redirect {
            if self.dismissed.contains(&w) {
                Ok(())
            } else {
                self.show_popup(w, qh)
            }
        } else {
            self.show(w, qh)
        };
        if let Err(e) = result {
            crate::warning!("-showwindows: can't show {w:#x}: {e}");
        }
        // mutter manages it all the same: its sync counter gets frame
        // messages (`unshown`)
        if !self.windows.contains_key(&w) {
            self.unshown_track(w, attrs.override_redirect);
        }
    }

    /// Whether `w` is a tray container or a tray icon (see [`crate::xvfb::tray`]): a tray icon is
    /// shown in the desktop's top bar (through its StatusNotifierItem), never as a window of its own,
    /// and its container holds it, parked off the screen, for as long as it is docked.
    ///
    /// The property alone is not enough: an undocked icon keeps it (it says where it was), and once its
    /// container is gone the icon is shown like any other window again.
    fn tray_icon(&self, w: Window) -> bool {
        let Ok(cookie) = self.x.query_tree(w) else {
            return false;
        };
        let Ok(tree) = cookie.reply() else {
            return false;
        };
        let in_container = |window: Window| {
            self.x
                .get_property(
                    false,
                    window,
                    self.atoms.tray_container,
                    AtomEnum::WINDOW,
                    0,
                    1,
                )
                .is_ok_and(|c| c.reply().is_ok_and(|r| r.value_len > 0))
        };
        // the icon itself: it has no property to say so, its parent (the container) has
        if tree.parent != self.root && in_container(tree.parent) {
            return true;
        }
        in_container(w)
    }

    /// The X-side part of showing `w`: its geometry, a DAMAGE object, and
    /// property changes. `(x, y, width, height, depth, damage, border,
    /// drawn_before_show)`.
    #[allow(clippy::type_complexity)]
    fn watch(&mut self, w: Window) -> Result<(i16, i16, u16, u16, u8, u32, u16, bool), AnyError> {
        #[cfg(test)]
        self.map_steps.push((w, "watch"));
        let g = self.x.get_geometry(w)?.reply()?;
        let (width, height) = (g.width + 2 * g.border_width, g.height + 2 * g.border_width);
        if frame_bytes(width, height).is_none() {
            return Err(format!("{width}x{height} is too big to show").into());
        }
        // made at CreateNotify when the window was adopted; a window that
        // was up before the bridge saw no CreateNotify makes it now
        let (dmg, drawn) = match self.adopted_damage.remove(&w) {
            Some(a) => (a.object, a.drawn),
            None => (watch_damage(&self.x, w)?, false),
        };
        self.heard.keep(&self.x, w, EventMask::PROPERTY_CHANGE)?;
        if self.shape
            && let Err(e) = shape::select_input(&self.x, w)
        {
            crate::vlog!("-showwindows: can't watch {w:#x}'s shape: {e}");
        }
        Ok((g.x, g.y, width, height, g.depth, dmg, g.border_width, drawn))
    }

    /// The window's bounding shape in content (pixmap) coordinates, or
    /// `None` when it is unshaped. The X server reports the shape relative
    /// to the window origin: the border sits at negative coordinates, so the
    /// region is translated by `+border` into the pixmap the shown buffer
    /// holds, then clipped to the outer size. As mutter does, a shape that
    /// covers the whole client area is no shape at all.
    fn window_shape(&self, w: Window, outer: (u16, u16), border: u16) -> Option<shape::Region> {
        if !self.shape {
            return None;
        }
        match shape::bounding_shaped(&self.x, w) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => {
                crate::vlog!("-showwindows: can't read {w:#x}'s bounding shape: {e}");
                return None;
            }
        }
        match shape::get_rectangles(&self.x, w, xshape::SK::BOUNDING) {
            Ok(r) => {
                let r = r
                    .translate(i32::from(border), i32::from(border))
                    .clip(i32::from(outer.0), i32::from(outer.1));
                (!r.covers(i32::from(outer.0), i32::from(outer.1))).then_some(r)
            }
            Err(e) => {
                crate::vlog!("-showwindows: can't read {w:#x}'s bounding rectangles: {e}");
                None
            }
        }
    }

    /// The window's declared input shape in content (pixmap) coordinates, or
    /// `None` when it does not limit input (not set, or one rectangle equal
    /// to the window). The X server reports it relative to the window origin,
    /// so it is translated by `+border` and clipped like the bounding shape.
    fn window_input_shape(
        &self,
        w: Window,
        outer: (u16, u16),
        border: u16,
    ) -> Option<shape::Region> {
        if !self.shape {
            return None;
        }
        match shape::get_rectangles(&self.x, w, xshape::SK::INPUT) {
            Ok(r) => {
                let r = r
                    .translate(i32::from(border), i32::from(border))
                    .clip(i32::from(outer.0), i32::from(outer.1));
                (!r.covers(i32::from(outer.0), i32::from(outer.1))).then_some(r)
            }
            Err(e) => {
                crate::vlog!("-showwindows: can't read {w:#x}'s input rectangles: {e}");
                None
            }
        }
    }

    /// Re-reads `w`'s input shape and gives its content surface the matching
    /// input region. A surface that already has a frame commits the change at
    /// once, as Xwayland does; otherwise the first frame carries it.
    fn refresh_input_region(&mut self, w: Window, qh: &QueueHandle<State>) {
        let Some((ow, oh, border, scale)) = self
            .windows
            .get(&w)
            .map(|s| (s.width, s.height, s.border, self.scale()))
        else {
            return;
        };
        let declared = self.window_input_shape(w, (ow, oh), border);
        let click_through = self.drag_icon(w);
        let compositor = self.compositor.clone();
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        s.input = shape::effective_input(s.shape.as_ref(), declared.as_ref());
        s.input_shaped = declared.is_some();
        let Some(compositor) = compositor.as_ref() else {
            return;
        };
        apply_input_region(s, click_through, compositor, qh, scale);
        if s.frames > 0 {
            s.surface.commit();
        }
    }

    /// Makes a shown window's input region again when what it was made for
    /// changed (`Shown::input_for`): a framed window's region is its frame's
    /// band plus its shape, the size of its surface box, so after a resize,
    /// a tiling or maximise change or a new S the grown part of the window
    /// was click-through (and a tiled window's content took no press).  No
    /// commit here: the frame being painted, which has the new size, carries
    /// it (the region is double-buffered state).
    pub(super) fn follow_input_region(&mut self, w: Window) {
        let scale = self.scale();
        let (Some(compositor), qh) = (self.compositor.clone(), self.qh.clone()) else {
            return;
        };
        let click_through = self.drag_icon(w);
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if s.input_for == Some((s.frame, (s.width, s.height), scale)) {
            return;
        }
        apply_input_region(s, click_through, &compositor, &qh, scale);
    }

    /// Query rather than use a ConfigureNotify that may still be queued (for
    /// example, the parent's position just after maximising).
    fn shown_origin(&self, w: Window) -> Result<(i32, i32), AnyError> {
        let g = self.x.get_geometry(w)?.reply()?;
        let p = self.x.translate_coordinates(w, self.root, 0, 0)?.reply()?;
        Ok(shown_origin((p.dst_x, p.dst_y), g.border_width))
    }

    /// Whether the client of `w`, a top-level window, is a desktop driver by
    /// name (`-xtestdrivers`). The bridge does not give such a program the
    /// reverse master, whatever windows it has: not for a hidden one (a VNC
    /// server's clipboard window), nor for one that it shows (its question
    /// about a connection). XTest goes to the master pointer and keyboard of
    /// the client that sends it, and with the reverse ones its viewer would
    /// drive the shown X windows and nothing else of the desktop. Its own
    /// windows work with the core ones: the X server delivers every master's
    /// input.
    ///
    /// The X server is asked which process the client is, at its first
    /// top-level (one round trip): it alone knows for sure, as it gives the
    /// resource base of a client that has gone to the next one. A client that
    /// has a top-level already is still the one it was: this connection is told
    /// of a window's end before the next client with that base can make one.
    fn drives_desktop(&mut self, w: Window) -> bool {
        let client = self.client_of(w);
        let drives = self.known_driver(client).unwrap_or_else(|| {
            let names = super::attrib::client_pid(&self.x, client)
                .map_or_else(Vec::new, |pid| self.programs.names(client, pid));
            let drives = self.rules.drives_desktop(&names);
            if drives {
                crate::vlog!(
                    "-showwindows: X client {client:#x} ({}) drives the desktop: it keeps the core pointer and \
                     keyboard, whatever windows it has",
                    names[0]
                );
            }
            drives
        });
        self.drivers.insert(w, drives);
        drives
    }

    /// The answer of [`drives_desktop`](Self::drives_desktop) for a client
    /// that has a top-level it was given for.
    fn known_driver(&self, client: u32) -> Option<bool> {
        self.drivers
            .iter()
            .find(|(w, _)| self.client_of(**w) == client)
            .map(|(_, drives)| *drives)
    }

    /// The answer of [`drives_desktop`](Self::drives_desktop) without a
    /// question to the X server: the one given for a top-level that `client`
    /// has, else what the RECORD thread saw as it connected.
    fn seems_driver(&self, client: u32) -> Option<bool> {
        self.known_driver(client).or_else(|| {
            let names = self.programs.seen(client)?;
            Some(self.rules.drives_desktop(&names))
        })
    }

    /// Gives the client of the new top-level `w` the reverse master
    /// ([`adopt_at_create`]), but not a desktop driver
    /// ([`drives_desktop`](Self::drives_desktop)).
    ///
    /// No app waits for the X server's answer: what the RECORD thread saw as
    /// the client connected says at once that it is one. That is wrong in one
    /// case: a process that is no driver closes its connection and goes on, a
    /// driver gets its slot, and makes a window before the RECORD thread has
    /// read either. The X server's answer puts that right one round trip
    /// later, long before a viewer can be connected to a server that has only
    /// just begun.
    fn adopt_new(&mut self, w: Window) {
        let client = self.client_of(w);
        let app = self.seems_driver(client) == Some(false);
        let give = |s: &Self, pointer| {
            if let Err(e) = adopt_at_create(&s.x, w, pointer) {
                crate::vlog!("-showwindows: can't give {w:#x}'s client pointer {pointer}: {e}");
            }
        };
        if app {
            give(self, self.devs.pointer);
        }
        match (app, self.drives_desktop(w)) {
            (false, false) => give(self, self.devs.pointer),
            (true, true) => give(self, coreroute::CORE_POINTER),
            _ => {}
        }
    }

    /// Gives `w`'s client the reverse master as its ClientPointer, so its
    /// pointer grabs, warps and queries follow the desktop's input on it. (Not
    /// a desktop driver: [`drives_desktop`](Self::drives_desktop).)
    fn adopt_client(&mut self, w: Window) {
        if self.bridge_window(w) || self.drives_desktop(w) {
            return;
        }
        let set = self.x.xinput_xi_set_client_pointer(w, self.devs.pointer);
        if let Err(e) = set
            .map_err(AnyError::from)
            .and_then(|c| c.check().map_err(AnyError::from))
        {
            crate::vlog!("-showwindows: can't give {w:#x}'s client the reverse pointer: {e}")
        }
    }

    /// Tags a new toplevel for the desktop's window sync (before its first
    /// commit, as the protocol asks), if the compositor offers tags, and
    /// returns its show number. v_tagreuse: every toplevel the bridge makes
    /// gets a new show (`winsync::Show`, from 1), numbered even without a
    /// tag manager, and the window sync addresses `w` by it from now on
    /// (`Sync::shows`): a request for this show never reaches the desktop
    /// window of an earlier show of `w` that is still closing.
    fn tag(&mut self, toplevel: &xdg_toplevel::XdgToplevel, w: Window) -> winsync::Show {
        self.last_show = self.last_show.wrapping_add(1).max(1);
        let show = self.last_show;
        if let Some(sync) = self.sync.as_mut() {
            sync.shows.insert(w, show);
        }
        if let Some(tags) = &self.tags
            && !send_tag(tags, toplevel, &winsync::tag(self.display, w, show))
        {
            crate::warning!("-showwindows: {w:#x}'s window-sync tag is too long to send");
        }
        show
    }

    fn show(&mut self, w: Window, qh: &QueueHandle<State>) -> Result<(), AnyError> {
        let (mut x, mut y, width, height, depth, dmg, border, drawn) = self.watch(w)?;
        let shape = self.window_shape(w, (width, height), border);
        // where the client asked for it, before it is fitted on the screen
        let asked = (i32::from(x), i32::from(y));
        // Pointer input can only reach the part of the window on the screen:
        // without a window manager its position is the client's guess and
        // nobody sees it, so move it fully on the screen where it fits.
        let (sw, sh) = (self.screen.0 as i32, self.screen.1 as i32);
        let (fx, fy) = (fit(x, width, sw), fit(y, height, sh));
        if (fx, fy) != (x, y) {
            self.x.configure_window(
                w,
                &ConfigureWindowAux::new().x(i32::from(fx)).y(i32::from(fy)),
            )?;
            (x, y) = (fx, fy);
        }
        let (input, iconic) = self.hints(w);
        let no_input = !input && !self.protocols(w).contains(&self.atoms.wm_take_focus);
        // The window manager's state at map, from the client's pre-map
        // properties read once as mutter reads them at manage (`at_manage`):
        // those the MapNotify's early write read (the property holds the
        // bridge's value since then, `manage_at_map`), else read now (a
        // window up before the bridge started). From here on _NET_WM_STATE
        // is the bridge's (`publish_state`).
        let early = self.managed_at_map.get(&w).map(|m| m.props.clone());
        let props = early.unwrap_or_else(|| self.map_props(w));
        let manage::AtManage {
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
            attention: attention_at_map,
            ..
        } = self.at_manage(w, &props);
        #[cfg(test)]
        if self.show_fails {
            return Err("a test makes show() fail".into());
        }
        let starts_iconic = iconic;
        let workspace_requests = self
            .sync
            .as_ref()
            .is_some_and(|s| s.has("workspace-requests") || s.has("sticky"));
        let initial_workspace = initial_workspace.filter(|_| workspace_requests);
        let has_initial_restore =
            synced_initial_state && self.sync.as_ref().is_some_and(|s| s.has("initial-restore"));
        let has_initial_minimized = synced_initial_state
            && self
                .sync
                .as_ref()
                .is_some_and(|s| s.has("initial-minimized"));
        // (E10's one-axis maximise is in `managed_wm`: `at_manage`)
        let initial_minimized = has_initial_minimized && (starts_iconic || asks.minimize);
        let iconic = iconic || asks.minimize;
        self.adopt_client(w);
        // the section 5.1 decision, from what the client declares; the frame
        // needs wl_subcompositor for its own header surface. Its buttons and
        // drag handles come from mutter's features (W6: a skip-taskbar window
        // has no minimise function, "to prevent users from losing windows")
        let features = self.features_for(w, kind, skip_taskbar, managed_wm.fullscreen);
        let decision = self.frame_decision(w, no_input).actions(&features);
        // the title bar's height is measured before the title is set, as
        // GNOME's own frame is (a title that needs another height reheaders
        // at the end of the show)
        let gtk_extents = self.gtk_frame_extents(w);
        let mut frame = if self.decorations && decision.framed && self.subcompositor.is_some() {
            decor::FrameGeom::framed(self.blank_header_height(), 0)
        } else {
            self.client_side_frame(gtk_extents)
        };
        if frame.is_framed() {
            let (sx, sy) = self.surface_x(frame, (width, height));
            if u32::from(sx) > u32::from(MAX_SIDE) || u32::from(sy) > u32::from(MAX_SIDE) {
                crate::warning!(
                    "-showwindows: {w:#x} with a frame would be {sx}x{sy}, too big to show: not framed"
                );
                frame = decor::FrameGeom::NONE;
            }
        }
        // WM_NORMAL_HINTS win_gravity: where the client asked to open is the
        // reference point of its gravity, as mutter's adjust_for_gravity reads
        // it. NorthWest (the default) names the frame's top-left, so the
        // content goes a header lower; Static names the content's top-left.
        // The visible frame has the header and no side or bottom border (the
        // invisible resize margins are outside it).
        let fx = frame_x(frame, self.scale());
        // A client-side-decorated window has no frame of ours: it opens where
        // it asked to, and its frame is that less its own shadow.
        let hh = i32::from(i16::try_from(fx.header.max(0)).unwrap_or(i16::MAX));
        let (frame_asked, frame_size) = (
            winsync::adjust_for_gravity(
                winsync::win_gravity(&self.normal_hints(w)),
                asked.0,
                asked.1,
                (0, 0, hh, 0),
            ),
            fx.window_size((width, height)),
        );
        let frame_asked = (frame_asked.0 + fx.csd[0], frame_asked.1 + fx.csd[2]);
        let fitted = p2_fit(
            frame_asked,
            (i32::from(frame_size.0), i32::from(frame_size.1)),
            (sw, sh),
        )
        .unwrap_or(frame_asked);
        let (cx, cy, _, _) = fx.window_content_rect(fitted.0, fitted.1, 0, 0);
        if (cx, cy) != (i32::from(x), i32::from(y)) {
            self.x
                .configure_window(w, &ConfigureWindowAux::new().x(cx).y(cy))?;
            (x, y) = (cx as i16, cy as i16);
        }
        let compositor = self.compositor.clone().expect("checked at start");
        let wm_base = self.wm_base.clone().expect("checked at start");
        let surface = self.surfaces.create(&compositor, qh, w);
        let xdg_surface = wm_base.get_xdg_surface(&surface, qh, w);
        let toplevel = xdg_surface.get_toplevel(qh, w);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&surface, qh, ()));
        let fractional = self
            .fractional_manager
            .as_ref()
            .map(|m| m.get_fractional_scale(&surface, qh, ()));
        if let Some(v) = viewport.as_ref() {
            let (sx, sy) = self.surface_x(frame, (width, height));
            let (lw, lh) = self.logical_size(i32::from(sx), i32::from(sy));
            v.set_destination(lw.max(1), lh.max(1));
        }
        let tag_show = self.tag(&toplevel, w);
        let title = self.title(w);
        send_title(&toplevel, &title);
        let (instance, class) = self.wm_class(w);
        let app_id = identity::app_id(self.desktop_index(), &instance, &class);
        let matched = self.desktop_index().resolve(&instance, &class).is_some();
        // no WM_CLASS at all: no app id, as before (GNOME then goes by the pid)
        if !app_id.is_empty() {
            send_app_id(&toplevel, &app_id);
            // An app no entry matches gets its generated entry once the
            // window's first frame is committed (`pending_entries_due`: the
            // write and its fsyncs are off the path to that frame, and off the
            // reverse thread: `entryio`). A matched
            // generated entry is left alone (an earlier run's, or one apps of
            // one class share: a rewrite would make the shell's app stale and
            // swap its shown windows), except this client's own early entry,
            // refreshed for what changed since (rewritten only if it differs).
            // One write per app: a window of an app whose entry is still to be
            // written (another of its windows shown less than the bound ago,
            // or its write still in flight on the writer thread) adds none, as
            // it matched the entry written at that show before the write
            // waited for the first frame (two clients of one class would
            // rewrite it: the stale app above).
            if (!matched || self.own_provisional(&app_id, self.client_of(w)))
                && !self.pending_entries.iter().any(|(_, a, ..)| *a == app_id)
                && !self.entry_io.busy_with(&app_id)
            {
                self.pending_entries
                    .push((w, app_id.clone(), class.clone(), Instant::now()));
            }
            // a shown window has the app id: an early entry is in use now
            self.confirm_provisional(&app_id);
            if matched {
                self.entry_used(&app_id);
            }
        }
        let mut parent = None;
        if let Some(p) = self.transient_for(w)
            && let Some(ps) = self.windows.get(&p)
            && let Role::Toplevel(pt) = &ps.role
        {
            toplevel.set_parent(Some(pt));
            parent = Some(p);
        }
        // P1: a panel, toolbar, menu or dialog (or a modal window) with no
        // WM_TRANSIENT_FOR is its client's main window's child on the
        // desktop, as an X window manager keeps it: above it, and hidden
        // with it
        let (mut grouped, mut waiting) = (false, false);
        if parent.is_none() && self.p1_groups(w, pre_map.modal) {
            grouped = true;
            match self.p1_pick(w) {
                Some(main) => parent = self.p1_parent(w, main, &toplevel),
                None => waiting = true,
            }
        }
        // v_frozendialog: a parent its sync counter froze before its first
        // frame is placed on the desktop now with an invisible first commit,
        // so this transient is centred on it and takes the focus when it
        // shows, as on R (mutter places an X window at map whether or not it
        // drew). It goes ahead of this toplevel's initial commit (queued
        // below, flushed by `flush_initial_commits`). A P1 parent always has
        // a frame (`p1_may_be_main`), so only a WM_TRANSIENT_FOR parent
        // comes here; if it is not configured yet or X is being resized,
        // the child's first paint tries again (try_paint's F4 gate).
        if let Some(p) = parent
            && self
                .windows
                .get(&p)
                .is_some_and(|ps| ps.frames == 0 && ps.blank.is_none() && ps.frame_sync.frozen())
        {
            self.commit_blank(p, Some(w), 0);
        }
        // WM_NORMAL_HINTS' min/max size, as a window manager honours them
        let mut limits = Limits::new(self.client_limits(w));
        let shows = limits::Shows {
            size: (width, height),
            border,
            frame,
            shadow_waits: false,
            scale: self.scale(),
        };
        limits.send(&toplevel, &shows, (self.commit_clock)());
        // a modal dialog (_NET_WM_STATE_MODAL, or Motif's modal input mode)
        // with a parent: GNOME attaches it to the parent, as it does on X -
        // but not one P1 chose (P1.md F7: GNOME then centres it on that
        // parent, which pulls it off its place, and no cell covers it yet)
        let dialog = match (&parent, self.dialogs.as_ref()) {
            (Some(_), Some(d)) if self.is_modal(w, pre_map.modal) && !grouped => {
                let x = d.get_xdg_dialog(&toplevel, qh, ());
                x.set_modal();
                crate::log!("-showwindows: {w:#x} is a modal dialog of its parent");
                Some(x)
            }
            _ => None,
        };
        // with the window sync, a position the client asked for (USPosition,
        // PPosition) is where the desktop opens it: asked before the first
        // commit, applied at the window's first show (no jump). E10: a
        // window maximised on one axis before map opens at its own position
        // too, hints or not: mutter places no window maximised on any axis
        // (constraints.c:572), so the free axis keeps the X window's
        // coordinate at manage
        let hinted = winsync::initial_position(&self.normal_hints(w), asked.0, asked.1);
        if self.synced()
            && let Some((ix, iy)) = hinted.or(maximize_axes.map(|_| asked))
            && let Some(sync) = self.sync.as_mut()
        {
            let space = sync.geo.space();
            let desk = space.to_desk(Rect::new(frame_asked.0, frame_asked.1, 1, 1));
            sync.tell(Request::SetInitialPosition {
                xid: w,
                x: desk.x,
                y: desk.y,
            });
            if hinted.is_some() {
                crate::log!(
                    "-showwindows: {w:#x} asks to open at {ix},{iy}: the desktop places it there"
                );
            } else {
                crate::log!(
                    "-showwindows: {w:#x} opens maximised on one axis: at its own {ix},{iy} on the other, as mutter places no such window"
                );
            }
        } else if grouped {
            // P1: GNOME centres a window on its parent without regard for
            // the screen's edge (place.c); the X window went where the
            // screen's rules put it (show's fit), so the desktop opens it
            // there too
            if let Some(sync) = self.sync.as_mut() {
                let (fx, fy, _, _) = fx.window_rect(
                    i32::from(x),
                    i32::from(y),
                    i32::from(width),
                    i32::from(height),
                );
                let desk = sync.geo.space().to_desk(Rect::new(fx, fy, 1, 1));
                sync.tell(Request::SetInitialPosition {
                    xid: w,
                    x: desk.x,
                    y: desk.y,
                });
            }
        }
        // the window's state at map (keep-above, demands-attention) is asked
        // before the first commit like its initial position, through the
        // extension's pending initial state: mutter applies an X window's
        // initial state at manage, so its first frame already has it and the
        // request cannot race the window's tag (winstate audit C2)
        if synced_initial_state {
            // (what `at_manage` took as told for the value written at map)
            let attention = attention_at_map;
            // E2: the type and skip-taskbar go with the same pending state,
            // before the first show, so the desktop applies them as mutter
            // applies an X window's type at manage (a UTILITY palette opens
            // without taking the keyboard)
            let (has_type, has_skip, map_focus) =
                self.sync.as_ref().map_or((false, false, false), |s| {
                    (
                        s.has("window-type"),
                        s.has("skip-taskbar"),
                        s.has("map-focus"),
                    )
                });
            let map_user_time = map_focus
                .then(|| activation::map_user_time(self.user_time(w), self.last_input))
                .flatten();
            if let Some(sync) = self.sync.as_mut() {
                let space = sync.geo.space();
                // the window geometry whose content is the window's own rectangle: mutter's first
                // unmaximise places the frame there, so the X window comes back to its own geometry
                let desk = space.to_desk(Rect::new(
                    frame_asked.0,
                    frame_asked.1,
                    i32::from(frame_size.0),
                    i32::from(frame_size.1),
                ));
                // (a maximised window that asked for no place has none to
                // come back to: mutter chooses one at its first restore, as
                // it does for its own X windows, window.c:3486-3496)
                let restore_rect = (has_initial_restore
                    && (asks.maximize && hinted.is_some() || maximize_axes.is_some())
                    && !asks.fullscreen)
                    .then_some(desk);
                sync.tell(Request::SetInitialState {
                    xid: w,
                    workspace: initial_workspace,
                    above: pre_map.above,
                    attention,
                    type_: if has_type {
                        wmstate::initial_type(kind)
                    } else {
                        0
                    },
                    skip_taskbar: has_skip.then_some(skip_taskbar),
                    user_time: map_user_time,
                    no_input: map_focus.then_some(no_input),
                    restore_rect,
                    minimized: (has_initial_minimized && (starts_iconic || asks.minimize))
                        .then_some(true),
                    maximize_axes,
                });
                // sync_flags at map finds the window told already: no second
                // SetAbove/SetDemandsAttention for it
                sync.layers.mark_told(w, pre_map.above);
                sync.attention.mark_told(w, attention);
            }
        } else if let Some(index) = initial_workspace
            && !self.state_synced()
        {
            // the extension is away (the lock screen): when it comes
            if let Some(sync) = self.sync.as_mut() {
                sync.tell(if index < 0 {
                    Request::Stick { xid: w, on: true }
                } else {
                    Request::SetWorkspace { xid: w, index }
                });
            }
        } else if let Some(workspace) = initial_workspace {
            // an extension without `initial-state` but with the workspace
            // request still opens the window on the workspace it asked for.
            if let Some(sync) = self.sync.as_mut() {
                sync.tell(Request::SetInitialState {
                    xid: w,
                    workspace: Some(workspace),
                    above: false,
                    attention: false,
                    type_: 0,
                    skip_taskbar: None,
                    user_time: None,
                    no_input: None,
                    restore_rect: None,
                    minimized: None,
                    maximize_axes: None,
                });
            }
        }
        // E14: a window whose WM_HINTS input is false and that has no WM_TAKE_FOCUS is never
        // focusable on GNOME's own Xwayland: a click may raise it, but the keyboard stays where it was
        let no_focus_told = no_input && self.has_no_focus();
        if no_focus_told && let Some(sync) = self.sync.as_mut() {
            sync.tell(Request::SetNoFocus { xid: w, on: true });
        }
        // the header, its own subsurface of the content surface; a window
        // that opens maximised keeps it, square with the restore glyph and
        // without a shadow (its first configure tiles every edge), as GNOME's
        // own Xwayland keeps a maximised X11 window's title bar
        let chrome = if frame.is_framed() {
            self.make_chrome(w, &surface, qh, frame, decision, (width, height))
                .map(|mut c| {
                    if asks.maximize {
                        c.state.tiles = decor::TILE_ALL;
                        c.state.maximized = true;
                        c.shadow_dirty = false;
                    }
                    c
                })
        } else {
            None
        };
        // The initial commit carries no window geometry: the surface has no
        // buffer yet, and mutter cuts the geometry to what the surface
        // covers at the commit that sets it, here nothing (it logged
        // "invalid window geometry ... Working around" for every framed
        // window).  The first buffer commit sends it (`try_paint`,
        // `geometry_update`): while framed the visible frame (header and
        // content), with the resize margins outside it but still in the
        // surface's input region (V5m).  winsync still works in content
        // coordinates; the conversion is at its boundary.
        //
        // maximised under fullscreen when both were asked, as mutter keeps
        // both. The compositor answers each request with its own configure,
        // in this order, which `wmstate::Answers` relies on
        if asks.maximize {
            toplevel.set_maximized();
        }
        if asks.fullscreen {
            toplevel.set_fullscreen(None);
        }
        // `_NET_WM_WINDOW_OPACITY` as mutter reads it at manage: the
        // extension has it before the window's first commit, and so before
        // its first frame
        let opacity = wmstate::opacity_u8(self.window_opacity(w));
        self.opacity_at_map(w, opacity);
        surface.commit();
        // the initial commit goes once the X events read with this map are
        // worked, not at the end of the loop's turn (`flush_initial_commits`)
        self.initial_commits_queued.push(w);
        if chrome.is_none() && frame.is_framed() {
            frame = self.client_side_frame(gtk_extents);
        }
        crate::log!(
            "-showwindows: showing {w:#x} {:?} (class {:?}) {}x{}+{}+{} depth {}{}{}{}{}",
            title,
            class,
            width,
            height,
            x,
            y,
            depth,
            match (asks.maximize, maximize_axes.is_some(), asks.fullscreen) {
                (true, _, true) => ", opens maximised and fullscreen",
                (true, _, false) => ", opens maximised",
                (false, true, true) => ", opens maximised on one axis and fullscreen",
                (false, true, false) => ", opens maximised on one axis",
                (false, false, true) => ", opens fullscreen",
                (false, false, false) => "",
            },
            match (starts_iconic, asks.minimize) {
                (true, _) => ", starts iconic",
                (false, true) => ", starts hidden (_NET_WM_STATE_HIDDEN)",
                (false, false) => "",
            },
            if no_input {
                ", takes no keyboard input"
            } else {
                ""
            },
            if frame.is_framed() {
                format!(
                    ", framed (header {} logical px, margin {}+{} logical px; {}x{} X)",
                    frame.header,
                    frame.left,
                    frame.right,
                    self.frame_x(frame).header,
                    self.frame_x(frame).left + self.frame_x(frame).right
                )
            } else if self.decorations && !decision.framed {
                format!(", not framed ({})", decision.why.as_str())
            } else {
                String::new()
            },
        );
        let commit_now = (self.commit_clock)();
        let client = self.client_of(w);
        let client_leader = self.client_leader(w);
        // the leader's _NET_STARTUP_ID changes; a shown window has it already
        if let Some(leader) = client_leader
            && !self.windows.contains_key(&leader)
        {
            let _ = self.heard.keep(&self.x, leader, EventMask::PROPERTY_CHANGE);
        }
        let csd = if frame.is_framed() { None } else { gtk_extents };
        let scales = self.next_scales();
        let shown = Shown {
            x,
            y,
            width,
            height,
            at: (x, y),
            border,
            above: None,
            depth,
            shape,
            input: None,
            input_shaped: false,
            input_for: None,
            auto_empty: false,
            damage: dmg,
            pixmap: None,
            source_picture: None,
            opaque_told: None,
            render_failed: false,
            #[cfg(test)]
            force_render: None,
            #[cfg(test)]
            render_fallbacks: 0,
            #[cfg(test)]
            render_frames: 0,
            #[cfg(test)]
            mask_frames: 0,
            surface,
            xdg_surface,
            viewport,
            fractional,
            role: Role::Toplevel(toplevel),
            or_toplevel: false,
            tag_show,
            no_focus_told,
            configured: false,
            buffers: None,
            dirty: true,
            damage_rects: Vec::new(),
            frames: 0,
            frame_pending: false,
            suspended: false,
            suspended_damage: 0,
            reposition_token: None,
            committed_at: None,
            client,
            client_leader,
            app_id,
            app_matched: matched,
            gtk_surface: None,
            gtk_props: gtkshell::Properties::default(),
            iconic,
            initial_minimized,
            parent,
            dialog,
            maximized: false,
            fullscreen: false,
            tiles: 0,
            resizing: false,
            dragged: DraggedSide::default(),
            // what the client declared stands, and what was asked at map is
            // taken as accepted until the compositor answers (`wmstate::mapped`);
            // a pre-map HIDDEN is already Iconic (`wmstate::managed`)
            wm: managed_wm,
            visible: None,
            opacity,
            kind,
            skip_taskbar,
            skip_pager,
            desktop_hides: None,
            // the record of the value written at the map, if it was: the
            // end-of-show publish writes nothing unless the state changed
            edges: {
                let mut e = csd::EdgeHint::at_map(if asks.maximize {
                    winsync::MAXIMIZE_BOTH
                } else {
                    maximize_axes.unwrap_or(0)
                });
                e.written = self.managed_at_map.get(&w).map(|_| csd::EDGES_FREE);
                e
            },
            property: self
                .managed_at_map
                .get_mut(&w)
                .map(|m| std::mem::take(&mut m.property))
                .unwrap_or_default(),
            // mutter writes the hint while it constructs the window when a
            // property it reads at manage made it recalculate the features
            allowed: wmstate::AllowedHint::new(wmstate::construction_recalc(
                &props.normal_hints,
                !props.motif.is_empty(),
                props.state_present(),
                kind,
            )),
            answers: wmstate::Answers::new(asks),
            asked: (asks.maximize, asks.fullscreen),
            fullscreen_due: Vec::new(),
            fullscreen_after: None,
            told: told::Told::of(&managed_wm),
            told_due: None,
            first_size: false,
            // a fullscreen first frame is the monitor's whatever the axis
            first_axes: maximize_axes
                .filter(|_| !asks.fullscreen)
                .map(|a| (a, commit_now)),
            axes: {
                let mut axes = wmstate::AskedAxes::default();
                if maximize_axes.is_some() {
                    axes.ask(
                        pre_map.max_horz.then_some(true),
                        pre_map.max_vert.then_some(true),
                        None,
                    );
                }
                axes
            },
            own_size: (asks.maximize || asks.fullscreen)
                .then(|| csd::without_shadow((width, height), frame, self.scale())),
            bounds: None,
            bounds_used: false,
            capabilities: None,
            resized: None,
            state_sizes: StateSizes::default(),
            p1_grouped: grouped,
            p1_waiting: waiting,
            p2_moves: 0,
            present: None,
            frame,
            frame_target: None,
            reheaded: None,
            decision,
            csd,
            rescaled: None,
            shadow_due: None,
            press_serial: 0,
            chrome,
            window_geometry: None,
            may_grab_keyboard: None,
            shortcuts: None,
            grant_told: None,
            grant_confirmed: None,
            grant_failed: false,
            scales,
            ack: configack::ConfigureAck::default(),
            commit_hold: {
                let mut h = CommitHold::default();
                h.hold((width, height), commit_now, true);
                // (X's size at the show: a draw from here on is at it)
                h.sized((width, height));
                if drawn {
                    h.damaged();
                }
                h
            },
            limits,
            ping: ping::Ping::default(),
            frame_sync: framesync::FrameSync::default(),
            deferred_resize: None,
            blank: None,
        };
        if let Some(sync) = self.sync.as_mut() {
            let r = Rect::new(
                i32::from(x),
                i32::from(y),
                i32::from(width),
                i32::from(height),
            );
            sync.geo.track(w, r);
        }
        self.windows.insert(w, shown);
        self.framesync_read(w, true);
        self.gtk_sync(w, qh);
        self.hand_startup_id(w);
        self.refresh_input_region(w, qh);
        self.client_list.shown(w);
        self.publish_client_list();
        self.note_grab_verdict(w);
        self.announce_shortcuts_grant_at_show(w);
        self.resolve_pending_keyboard_grabs();
        if frame.is_framed() {
            self.publish_frame_extents(w);
        }
        if grouped && waiting {
            crate::log!(
                "-showwindows: {w:#x} belongs to a main window: none of its client's is shown yet"
            );
        }
        // (a new window has no frames: this adopts for a window shown again;
        // its first frame adopts for one shown before its main was painted,
        // `p1_first_frame`)
        self.p1_shown(w);
        self.sync_flags(w);
        self.sync_desktop_hides(w);
        // the property is the window manager's from the map on: written now
        // (over the client's pre-map atoms) even when sync_flags had nothing
        // to tell
        self.publish_state(w);
        // and its edges after it (`csd`), unless `manage_at_map` did
        if self.wm_announced
            && let Some(s) = self.windows.get_mut(&w)
            && s.edges.written.is_none()
        {
            s.edges.written = Some(csd::EDGES_FREE);
            self.write_edges(w, csd::EDGES_FREE);
        }
        self.publish_allowed_actions(w);
        // a tray click may make the application show a new window instead of
        // raising one: GNOME's token still activates it
        self.tray_activation(w, "mapped");
        // and the window is managed: ICCCM WM_STATE Normal (Iconic for a
        // pre-map HIDDEN), as mutter sets it at manage (a client that waits
        // for a window manager sees one); written at the map already when
        // the MapNotify wrote the managed state (`manage_at_map`)
        let wrote_at_map = self
            .managed_at_map
            .get(&w)
            .is_some_and(|m| m.icccm == managed_state);
        if self.wm_announced
            && !wrote_at_map
            && let Ok(c) = set_wm_state(&self.x, w, &self.atoms, managed_state)
        {
            // (the window may be gone again already)
            c.ignore_error();
        }
        // A framed window's header and shadow are painted right after its
        // initial commit went (`flush_initial_commits`), so the paint (1-2
        // ms, more at S=2) overlaps mutter's answer, the first configure,
        // instead of coming before the request for it; a window that asked
        // for a maximise gets its square header (its first configure tiles
        // every edge). Not when the show asked for fullscreen, which has no
        // header; a first configure that says so anyway detaches it
        // (`update_header`).
        if frame.is_framed() && !asks.fullscreen {
            self.chrome_due.push(w);
        }
        // a title whose line needs another title bar height than the empty
        // one's (a script with a very tall line, a large font)
        if frame.is_framed() {
            self.reheader(w);
        }
        Ok(())
    }

    /// P1: whether `w` is a panel, toolbar, dialog or menu, or asks to be
    /// modal (`modal`: its `_NET_WM_STATE_MODAL`): a window that belongs to
    /// a main window (`p1_groups`).
    fn p1_groups(&self, w: Window, modal: bool) -> bool {
        p1_groups(
            &self.window_types(w),
            &self.atoms.group_types,
            self.is_modal(w, modal),
        )
    }

    /// P1: the `_NET_WM_WINDOW_TYPE`s of `w`.
    fn window_types(&self, w: Window) -> Vec<u32> {
        self.x
            .get_property(
                false,
                w,
                self.atoms.net_wm_window_type,
                AtomEnum::ATOM,
                0,
                32,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// The type `w` declares (`_NET_WM_WINDOW_TYPE`): the first atom mutter
    /// knows, as EWMH asks ("the Window Manager should use the first type it
    /// understands"); `None` when there is none. mutter then recalculates it
    /// ([`wmstate::recalc_type`]).
    fn declared_kind(&self, w: Window) -> Option<wmstate::Type> {
        self.declared_kind_of(&self.window_types(w))
    }

    /// [`State::declared_kind`] of the `_NET_WM_WINDOW_TYPE` atoms `types`.
    fn declared_kind_of(&self, types: &[u32]) -> Option<wmstate::Type> {
        use wmstate::Type;
        for &a in types {
            let kind = if a == self.atoms.group_normal {
                Some(Type::Normal)
            } else if a == self.atoms.group_types[0] {
                Some(Type::Utility)
            } else if a == self.atoms.group_types[1] {
                Some(Type::Toolbar)
            } else if a == self.atoms.group_types[2] {
                Some(Type::Dialog)
            } else if a == self.atoms.group_types[3] {
                Some(Type::Menu)
            } else if a == self.atoms.type_desktop {
                Some(Type::Desktop)
            } else if a == self.atoms.type_dock {
                Some(Type::Dock)
            } else if a == self.atoms.type_splashscreen {
                Some(Type::Splashscreen)
            } else {
                None
            };
            if kind.is_some() {
                return kind;
            }
        }
        None
    }

    /// Re-evaluates shown toplevel `w`'s type and effective skips (its
    /// declared type, modality, transient parent and hints) after a
    /// `_NET_WM_STATE` SKIP_* request, or a change of
    /// `_NET_WM_WINDOW_TYPE`/`WM_TRANSIENT_FOR`, and tells the desktop when
    /// its skip-taskbar changed. The type itself is not changed after map:
    /// a window keeps the type it was shown with, as the initial state is
    /// the desktop's to apply before the first show.
    fn refresh_skips(&mut self, w: Window) {
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        if !matches!(s.role, Role::Toplevel(_)) {
            return;
        }
        let transient_for = self.transient_for(w).is_some();
        let kind = wmstate::recalc_type(
            self.declared_kind(w),
            self.is_modal(w, s.wm.modal),
            transient_for,
        );
        // an override-redirect window stays out of every window list whatever
        // type it has, as in mutter: GTK writes a menu's type and parent
        // around its map
        let (skip_taskbar, skip_pager) = if s.or_toplevel {
            (true, true)
        } else {
            wmstate::skip_hints(kind, transient_for, s.wm.skip_taskbar, s.wm.skip_pager)
        };
        let changed = (s.kind, s.skip_taskbar, s.skip_pager) != (kind, skip_taskbar, skip_pager);
        if changed {
            let told = self.state_synced_toplevel(w)
                && self.sync.as_ref().is_some_and(|s| s.has("skip-taskbar"));
            if let Some(s) = self.windows.get_mut(&w) {
                s.kind = kind;
                s.skip_taskbar = skip_taskbar;
                s.skip_pager = skip_pager;
            }
            if told && let Some(sync) = self.sync.as_mut() {
                sync.tell(Request::SetSkipTaskbar {
                    xid: w,
                    on: skip_taskbar,
                });
            }
            self.publish_state(w);
        }
        // a new type or parent may change what showing the desktop does to it
        // and to its transients
        self.sync_desktop_hides_all();
        // the type's features (and a skip-taskbar change) may take buttons
        // and allowed actions away even when the effective skips did not move
        self.refresh_actions(w);
    }

    /// The types of `w`'s transient ancestors, parent first, as mutter on
    /// GNOME's own Xwayland walks them (`meta_window_foreach_ancestor`):
    /// each `WM_TRANSIENT_FOR` that names a window the bridge shows as a
    /// managed toplevel (mutter's `transient_for` is a managed window: the
    /// root, an override-redirect or an unknown window is none).
    fn x_ancestor_kinds(&self, w: Window) -> Vec<wmstate::Type> {
        let mut out = Vec::new();
        let mut seen = vec![w];
        let mut at = w;
        while let Some(p) = self.transient_for(at) {
            if seen.contains(&p) || out.len() >= 32 {
                break;
            }
            let Some(s) = self.windows.get(&p) else {
                break;
            };
            if !matches!(s.role, Role::Toplevel(_)) || s.or_toplevel {
                break;
            }
            out.push(s.kind);
            seen.push(p);
            at = p;
        }
        out
    }

    /// E9b: tells the window extension whether showing the desktop hides
    /// shown toplevel `w` on GNOME's own Xwayland (`SetShowDesktopHides`),
    /// when that changed since the last telling: unless mutter counts it as
    /// a desktop component there (`wmstate::show_desktop_hides`, from its
    /// type and its X ancestors'); never an override-redirect window, which
    /// show desktop leaves alone (`queue_windows_showing` recalculates
    /// managed windows only, `META_LIST_DEFAULT`). The extension then keeps
    /// such a window hidden with the desktop although its skip-taskbar makes
    /// it a desktop component for mutter here.
    fn sync_desktop_hides(&mut self, w: Window) {
        if !self.state_synced_toplevel(w)
            || !self
                .sync
                .as_ref()
                .is_some_and(|s| s.has("show-desktop-hides"))
        {
            return;
        }
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        let (or_toplevel, kind, told) = (s.or_toplevel, s.kind, s.desktop_hides);
        let hides = !or_toplevel && wmstate::show_desktop_hides(kind, &self.x_ancestor_kinds(w));
        if told == Some(hides) {
            return;
        }
        if let Some(sync) = self.sync.as_mut() {
            sync.tell(Request::SetShowDesktopHides { xid: w, hides });
        }
        if let Some(s) = self.windows.get_mut(&w) {
            s.desktop_hides = Some(hides);
        }
    }

    /// `sync_desktop_hides` for every shown toplevel.
    fn sync_desktop_hides_all(&mut self) {
        let tops: Vec<Window> = self
            .windows
            .iter()
            .filter(|(_, s)| matches!(s.role, Role::Toplevel(_)))
            .map(|(w, _)| *w)
            .collect();
        for w in tops {
            self.sync_desktop_hides(w);
        }
    }

    /// P1: whether `w` may be a main window: NORMAL or untyped, with no
    /// parent of its own, painted, not minimised.
    fn p1_may_be_main(&self, w: Window, s: &Shown) -> bool {
        if s.iconic || s.frames == 0 || !matches!(s.role, Role::Toplevel(_)) {
            return false;
        }
        if self.transient_for(w).is_some() {
            return false;
        }
        match self.window_types(w).first() {
            None => true,
            Some(t) => *t == self.atoms.group_normal,
        }
    }

    /// P1: the main window among `w`'s client's shown toplevels (see
    /// `p1_main`).
    fn p1_pick(&self, w: Window) -> Option<Window> {
        let client = self.client_of(w);
        let mut candidates = Vec::new();
        for (o, s) in &self.windows {
            if *o == w || s.client != client || !self.p1_may_be_main(*o, s) {
                continue;
            }
            let input = self.keyboard_on == Some(*o) || self.pointer_on == Some(*o);
            let area = u64::from(s.width) * u64::from(s.height);
            candidates.push((*o, s.committed_at.is_some(), input, area));
        }
        p1_main(&candidates)
    }

    /// P1: gives shown window `w` its client's main window `main` as parent,
    /// if `main` is one.
    fn p1_parent(
        &mut self,
        w: Window,
        main: Window,
        toplevel: &xdg_toplevel::XdgToplevel,
    ) -> Option<Window> {
        let Some(Role::Toplevel(main_toplevel)) = self.windows.get(&main).map(|s| &s.role) else {
            return None;
        };
        toplevel.set_parent(Some(main_toplevel));
        crate::log!("-showwindows: {w:#x} belongs to {main:#x}, its client's main window");
        Some(main)
    }

    /// P1: `w`'s first frame is on the desktop (`frames` went 0 -> 1,
    /// `try_paint`): a main window only for now, it takes the panels of its
    /// client that have waited for one since they were shown (a panel mapped
    /// before its main window painted: v_p1adopt). No other order changes:
    /// a panel takes a main window that was painted when it was shown
    /// (`p1_shown`), never one that paints after it.
    pub(super) fn p1_first_frame(&mut self, w: Window) {
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        if s.frames != 1 || !matches!(s.role, Role::Toplevel(_)) {
            return;
        }
        self.p1_shown(w);
    }

    /// P1: `w` is shown (`self.windows` has it): the panels of its client
    /// that waited for their first main window take `w` if it is one, and a
    /// panel without a main window waits for one.
    fn p1_shown(&mut self, w: Window) {
        let mut took: Vec<Window> = Vec::new();
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        if s.frames > 0 && self.p1_may_be_main(w, s) {
            let client = s.client;
            for (o, s) in self.windows.iter_mut() {
                if *o != w && s.client == client && s.p1_waiting && s.parent.is_none() {
                    s.parent = Some(w);
                    s.p1_waiting = false;
                    took.push(*o);
                }
            }
        }
        if took.is_empty() {
            return;
        }
        let Some(Role::Toplevel(t)) = self.windows.get(&w).map(|s| &s.role) else {
            return;
        };
        let t = t.clone();
        for o in took {
            if let Some(Role::Toplevel(c)) = self.windows.get(&o).map(|s| &s.role) {
                c.set_parent(Some(&t));
            }
            crate::log!("-showwindows: {o:#x} belongs to {w:#x}, its client's main window");
        }
    }

    /// P1: shown window `w` went away: the panels that belonged to it look
    /// for a main window again.
    fn p1_gone(&mut self, w: Window) {
        let children: Vec<Window> = self
            .windows
            .iter()
            .filter(|(_, s)| s.parent == Some(w) && s.p1_grouped)
            .map(|(o, _)| *o)
            .collect();
        for c in children {
            // another main window of the client, if it has one
            let main = self.p1_pick(c);
            let Some(s) = self.windows.get_mut(&c) else {
                continue;
            };
            let Role::Toplevel(t) = &s.role else {
                continue;
            };
            t.set_parent(None);
            s.parent = None;
            s.p1_waiting = main.is_none();
            if main.is_none() {
                crate::log!("-showwindows: {c:#x} waits for its client's main window");
            }
        }
    }

    /// The logical size of `s`'s main surface: content and frame, or the
    /// content alone (unframed, maximised, fullscreen), as `try_paint` sets
    /// its viewport destination.
    fn surface_logical(&self, s: &Shown) -> (i32, i32) {
        if s.frame.is_framed() {
            let (sx, sy) = self.surface_x(s.frame, (s.width, s.height));
            self.logical_size(i32::from(sx), i32::from(sy))
        } else {
            self.logical_size(i32::from(s.width), i32::from(s.height))
        }
    }

    /// Where an override-redirect window at `at` (X, outer corner) of outer
    /// size `size` would be on `parent`'s surface (logical) as a popup of it
    /// whose content origin is `origin` (X), if mutter keeps it there
    /// (`surfaces::popup_touches_parent`); None if mutter would dismiss it.
    fn popup_on(
        &self,
        parent: Window,
        origin: (i32, i32),
        at: (i32, i32),
        size: (u16, u16),
    ) -> Option<(i32, i32)> {
        let p = self.windows.get(&parent)?;
        let scale = i32::try_from(self.scale()).unwrap_or(1).max(1);
        // as `show_popup` gives it to the positioner: from the content
        // origin, which is the frame's offset into the surface
        let rel = popup_rel(p.frame.content_origin(), origin, at, scale);
        // a fullscreen game's presentation is the monitor: no rule to keep
        if p.present.is_some() {
            return Some(rel);
        }
        let (lw, lh) = self.logical_size(i32::from(size.0), i32::from(size.1));
        surfaces::popup_touches_parent((rel.0, rel.1, lw, lh), self.surface_logical(p))
            .then_some(rel)
    }

    /// A shown popup's X window moved or resized itself: while it still
    /// touches the same parent, xdg-shell v3 moves it in place with
    /// `xdg_popup.reposition` (no new popup, no new grab, no flicker); the
    /// parent it moved off, or a compositor older than v3, keeps the
    /// hide/show path.
    fn popup_moved(&mut self, w: Window, qh: &QueueHandle<State>) {
        let Some((parent, at, size)) = self.windows.get(&w).and_then(|s| match s.role {
            Role::Popup { parent, .. } => Some((
                parent,
                (i32::from(s.at.0), i32::from(s.at.1)),
                (s.width, s.height),
            )),
            _ => None,
        }) else {
            return;
        };
        let Ok(origin) = self.shown_origin(parent) else {
            return;
        };
        let version = self.wm_base.as_ref().map_or(0, |wm| wm.version());
        if version >= 3 {
            let scale = i32::try_from(self.scale()).unwrap_or(1).max(1);
            let (dx, dy) = (
                (at.0 - origin.0).div_euclid(scale),
                (at.1 - origin.1).div_euclid(scale),
            );
            if self.popup_on(parent, origin, at, size).is_some()
                && let Some(positioner) = self.popup_positioner(parent, dx, dy, size, qh)
            {
                let token = self.next_reposition_token;
                self.next_reposition_token = self.next_reposition_token.wrapping_add(1).max(1);
                if let Some(s) = self.windows.get_mut(&w)
                    && let Role::Popup { popup, .. } = &s.role
                {
                    popup.reposition(&positioner, token);
                    s.reposition_token = Some(token);
                }
                positioner.destroy();
                crate::vlog!(
                    "-showwindows: popup {w:#x} moved to {dx},{dy} on {parent:#x}: repositioned in place"
                );
                return;
            }
        }
        // (a drag's icon on its way to the desktop's drag needs no window)
        if self.drag_icon_waits(w) {
            return;
        }
        // the parent changed, or the compositor has no reposition: hide and
        // show it again where it now fits
        self.rehome.begin();
        self.hide(w, qh);
        let again = self.rehome.end([w]);
        self.show_again(again, qh);
    }

    /// The shown popups that `w`'s new size (a popup's own, or its parent's)
    /// leaves touching no part of their parent go before their next commit,
    /// which mutter would answer by dismissing them (fatal for a popup with
    /// popups of its own, `surfaces`); each is shown again on a window of its
    /// client that it touches, if there is one.
    fn keep_popups_on(&mut self, w: Window, qh: &QueueHandle<State>) {
        let gone: Vec<Window> = self
            .popups
            .iter()
            .copied()
            .filter(|p| {
                let Some(s) = self.windows.get(p) else {
                    return false;
                };
                let Role::Popup { parent, at, .. } = s.role else {
                    return false;
                };
                if *p != w && parent != w {
                    return false;
                }
                let Some(ps) = self.windows.get(&parent) else {
                    return false;
                };
                if ps.present.is_some() {
                    return false;
                }
                let (lw, lh) = self.logical_size(i32::from(s.width), i32::from(s.height));
                !surfaces::popup_touches_parent((at.0, at.1, lw, lh), self.surface_logical(ps))
            })
            .collect();
        for p in gone {
            if !self.windows.contains_key(&p) {
                continue; // went with a popup it was on
            }
            crate::vlog!(
                "-showwindows: popup {p:#x} touches no part of its parent any more: shown again where it fits"
            );
            // shown again before the popups that were on it
            self.rehome.begin();
            self.hide(p, qh);
            let again = self.rehome.end([p]);
            self.show_again(again, qh);
        }
    }

    /// Whether the window extension can carry an override-redirect window as
    /// a toplevel: it has the position, move and resize calls this needs.
    fn or_toplevel_supported(&self) -> bool {
        self.sync
            .as_ref()
            .is_some_and(|s| s.available && s.has("initial-position") && s.has("move-resize"))
    }

    /// The extension is back: the override-redirect windows that came up
    /// without it (an OSD or a splash behind the lock screen) are shown now,
    /// the lowest on the X screen first. Now is the first answer to `GetState`
    /// once the monitors are known: the extension has worked off all it was
    /// told at its return, so what it is told of these windows reaches it
    /// before their first frames reach mutter. Shown at once, a window came up
    /// at mutter's place and with the keyboard.
    fn show_waiting(&mut self) {
        if self.want_extension.is_empty() {
            return;
        }
        let mut waiting = std::mem::take(&mut self.want_extension);
        let Ok(Ok(tree)) = self.x.query_tree(self.root).map(|c| c.reply()) else {
            return;
        };
        let qh = self.qh.clone();
        for w in tree.children {
            if waiting.remove(&w) {
                self.consider(w, &qh);
            }
        }
    }

    /// Says why an override-redirect toplevel cannot be shown as one (the
    /// extension is missing, or lacks a required feature).
    fn log_or_toplevel_unsupported(&self, w: Window) {
        let Some(sync) = self.sync.as_ref() else {
            crate::vlog!(
                "-showwindows: {w:#x} is an override-redirect toplevel but there is no window extension: not shown as a toplevel"
            );
            return;
        };
        let mut missing: Vec<&str> = Vec::new();
        if !sync.has("initial-position") {
            missing.push("initial-position");
        }
        if !sync.has("move-resize") {
            missing.push("move-resize");
        }
        crate::vlog!(
            "-showwindows: {w:#x} is an override-redirect toplevel but the window extension lacks {}: not shown as a toplevel",
            missing.join(" and ")
        );
    }

    /// The xdg_positioner a popup at X offset (`dx`, `dy`) from its
    /// parent's content origin, outer size `size`, is made with: exactly
    /// what `show_popup` and `xdg_popup.reposition` both use.
    fn popup_positioner(
        &self,
        parent: Window,
        dx: i32,
        dy: i32,
        size: (u16, u16),
        qh: &QueueHandle<State>,
    ) -> Option<xdg_positioner::XdgPositioner> {
        let p = self.windows.get(&parent)?;
        // (the anchor lies in the geometry: not in a client's own shadow)
        let [l, _, t, _] = p.frame.csd;
        let (pw, ph) = self.logical_size(i32::from(p.width), i32::from(p.height));
        let (_, _, pw, ph) = decor::FrameGeom::client_side(p.frame.csd).window_rect(0, 0, pw, ph);
        let ((ax, ay), (ox, oy)) = popup_anchor(
            dx - l,
            dy - t,
            u16::try_from(pw.max(1)).unwrap_or(u16::MAX),
            u16::try_from(ph.max(1)).unwrap_or(u16::MAX),
        );
        // xdg_positioner's anchor rectangle is relative to the parent's
        // *logical window geometry* (xdg-shell set_anchor_rect).  A normally
        // framed window's geometry is the visible frame (header and content),
        // so the content origin relative to it is (0, header), not the
        // surface origin; a maximised/fullscreen window has no frame
        // (`p.frame` is NONE) and its geometry is the content, so nothing is
        // (measured: LibreOffice, maximised, menus were 6 px off when the
        // frame's offset was kept).  The geometry's own origin is subtracted;
        // it is the surface origin (`geometry_update`).  Both frame and
        // window_geometry are logical; only the X popup coordinates above
        // needed Space.
        let (fx, fy) = p.frame.content_origin();
        let (gx, gy) = geometry_origin(p.window_geometry);
        let wm_base = self.wm_base.as_ref()?;
        let positioner = wm_base.create_positioner(qh, ());
        let (size_lw, size_lh) = self.logical_size(i32::from(size.0), i32::from(size.1));
        positioner.set_size(size_lw.max(1), size_lh.max(1));
        positioner.set_anchor_rect(ax + l + fx - gx, ay + t + fy - gy, 1, 1);
        positioner.set_offset(ox, oy);
        positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
        positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
        // No constraint adjustment: the X client has already placed the popup
        // to fit the X screen, which is the size of the desktop, so the
        // position that keeps the popup at the parent's shown offset — the
        // invariant the reverse pointer mapping and `place_popup` assume —
        // fits the desktop too. Letting the compositor slide it (a popup
        // taller than the work area: a 720-line menu in a 688-px work area)
        // breaks that invariant: the compositor shows the popup 25 px lower
        // and reports the slid offset, the X window follows there, but the
        // client re-asserts its own position and the mapping is then off by
        // the adjustment — a maximised LibreOffice's Format > Paragraph...
        // click landed one menu row off (Character opened). 0.1.0 showed
        // these popups unadjusted and is correct; a popup that would overflow
        // the desktop is clipped instead of misplaced.
        positioner.set_constraint_adjustment(xdg_positioner::ConstraintAdjustment::empty());
        Some(positioner)
    }

    /// An override-redirect window (menu, tooltip, combo list) as an
    /// xdg_popup on a shown window of the same client: the last popup it has
    /// up (a submenu), else its window under the pointer or with the
    /// keyboard, else its transient parent, else its other popups or any of
    /// its windows; the first of them it touches, where mutter keeps it.
    fn show_popup(&mut self, w: Window, qh: &QueueHandle<State>) -> Result<(), AnyError> {
        // toolkits' invisible helpers (GTK's drag-and-drop IPC window: 1x1 at
        // -99,-99) are not popups: the compositor dismisses such a popup, and
        // the pointer leaving the parent then ends the drag
        let g = self.x.get_geometry(w)?.reply()?;
        let (gw, gh) = (
            i32::from(g.width + 2 * g.border_width),
            i32::from(g.height + 2 * g.border_width),
        );
        if helper_window(i32::from(g.x), i32::from(g.y), gw, gh, self.screen) {
            crate::vlog!(
                "-showwindows: {w:#x} is an override-redirect window off the screen or {gw}x{gh}: not shown"
            );
            return Ok(());
        }
        // a drag-and-drop icon that says it is one is not shown: the desktop's
        // cursor shows the drag (the X cursor is shown) instead. (One without
        // that type, GTK 4's, is, and the pointer goes through it:
        // `dragicon`)
        let kind = self.window_type(w);
        if kind == "dnd" {
            crate::vlog!("-showwindows: {w:#x} is a drag-and-drop icon: not shown");
            return Ok(());
        }
        let client = self.client_of(w);
        let mine = |s: &Window, windows: &HashMap<Window, Shown>| {
            windows
                .get(s)
                .is_some_and(|sh| sh.client == client && sh.frames > 0)
        };
        // in this order: the last popup it has up (a submenu), its window
        // under the pointer or with the keyboard, its transient parent, its
        // other popups (newest first) and its windows
        let mut toplevels: Vec<Window> = self
            .windows
            .iter()
            .filter(|(_, s)| matches!(s.role, Role::Toplevel(_)))
            .map(|(w, _)| *w)
            .collect();
        toplevels.sort_unstable();
        let own_popups: Vec<Window> = self
            .popups
            .iter()
            .rev()
            .filter(|p| mine(p, &self.windows))
            .copied()
            .collect();
        let mut candidates: Vec<Window> = Vec::new();
        for c in own_popups
            .first()
            .copied()
            .into_iter()
            .chain(self.pointer_on)
            .chain(self.keyboard_on)
            .chain(self.transient_for(w))
            .chain(own_popups.iter().skip(1).copied())
            .chain(toplevels)
        {
            if c != w && mine(&c, &self.windows) && !candidates.contains(&c) {
                candidates.push(c);
            }
        }
        let role = or_role(&kind, !candidates.is_empty());
        let toplevel_ok = self.or_toplevel_supported();
        if role == OrRole::Toplevel {
            if toplevel_ok {
                return self.show_or_toplevel(w, qh, &kind);
            }
            self.log_or_toplevel_unsupported(w);
        }
        if candidates.is_empty() {
            if toplevel_ok {
                return self.show_or_toplevel(w, qh, &kind);
            }
            crate::vlog!(
                "-showwindows: {w:#x} is override-redirect with no shown window of its client: not shown"
            );
            self.want_extension.insert(w);
            return Ok(());
        }
        // mutter dismisses a popup that touches no part of its parent, and
        // a popup made on a dismissed one ends the connection
        // (`surfaces::popup_touches_parent`): only a window it touches is
        // its parent
        let at = (i32::from(g.x), i32::from(g.y));
        let size = (g.width + 2 * g.border_width, g.height + 2 * g.border_width);
        let mut parent = None;
        for c in candidates {
            // (a candidate whose X window is already gone is no parent)
            let Ok(origin) = self.shown_origin(c) else {
                continue;
            };
            if let Some(rel) = self.popup_on(c, origin, at, size) {
                parent = Some((c, origin, rel));
                break;
            }
        }
        let Some((parent, origin, rel)) = parent else {
            if self.drag_icon_outside(w, &kind, at) {
                return Ok(());
            }
            if toplevel_ok {
                return self.show_or_toplevel(w, qh, &kind);
            }
            crate::vlog!(
                "-showwindows: {w:#x} (override-redirect, {gw}x{gh}+{}+{}) touches no shown window of its client: not shown",
                g.x,
                g.y
            );
            self.want_extension.insert(w);
            return Ok(());
        };
        let (x, y, width, height, depth, dmg, border, drawn) = self.watch(w)?;
        let shape = self.window_shape(w, (width, height), border);
        let icon = self.takes_drag_icon(w, &kind, (i32::from(x), i32::from(y)));
        let scale = i32::try_from(self.scale()).unwrap_or(1).max(1);
        let (dx, dy) = (
            (i32::from(x) - origin.0).div_euclid(scale),
            (i32::from(y) - origin.1).div_euclid(scale),
        );
        let Some(positioner) = self.popup_positioner(parent, dx, dy, (width, height), qh) else {
            return Ok(());
        };
        let (size_lw, size_lh) = self.logical_size(i32::from(width), i32::from(height));
        let p = self.windows.get(&parent).expect("found above");
        let wm_base = self.wm_base.as_ref().expect("checked at start");
        let compositor = self.compositor.as_ref().expect("checked at start");
        let surface = self.surfaces.create(compositor, qh, w);
        let xdg_surface = wm_base.get_xdg_surface(&surface, qh, w);
        let popup = xdg_surface.get_popup(Some(&p.xdg_surface), &positioner, qh, w);
        positioner.destroy();
        let viewport = self
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&surface, qh, ()));
        let fractional = self
            .fractional_manager
            .as_ref()
            .map(|m| m.get_fractional_scale(&surface, qh, ()));
        if let Some(v) = viewport.as_ref() {
            v.set_destination(size_lw.max(1), size_lh.max(1));
        }
        if kind == "tooltip" || kind == "notification" || icon {
            let region = compositor.create_region(qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();
        }
        surface.commit();
        crate::log!(
            "-showwindows: showing {w:#x} (override-redirect, {}) as a popup of {parent:#x} at {dx},{dy} {}x{}",
            kind,
            width,
            height
        );
        let scales = self.next_scales();
        let commit_now = (self.commit_clock)();
        self.windows.insert(
            w,
            Shown {
                x,
                y,
                width,
                height,
                at: (x, y),
                border,
                above: None,
                depth,
                shape,
                input: None,
                input_shaped: false,
                input_for: None,
                auto_empty: kind == "tooltip" || kind == "notification",
                damage: dmg,
                pixmap: None,
                source_picture: None,
                opaque_told: None,
                render_failed: false,
                #[cfg(test)]
                force_render: None,
                #[cfg(test)]
                render_fallbacks: 0,
                #[cfg(test)]
                render_frames: 0,
                #[cfg(test)]
                mask_frames: 0,
                surface,
                xdg_surface,
                viewport,
                fractional,
                role: Role::Popup {
                    popup,
                    parent,
                    at: rel,
                },
                or_toplevel: false,
                tag_show: 0,
                no_focus_told: false,
                configured: false,
                buffers: None,
                dirty: true,
                damage_rects: Vec::new(),
                frames: 0,
                frame_pending: false,
                suspended: false,
                suspended_damage: 0,
                reposition_token: None,
                committed_at: None,
                client,
                client_leader: None,
                app_id: String::new(),
                app_matched: false,
                gtk_surface: None,
                gtk_props: gtkshell::Properties::default(),
                iconic: false,
                initial_minimized: false,
                parent: None,
                dialog: None,
                maximized: false,
                fullscreen: false,
                tiles: 0,
                resizing: false,
                dragged: DraggedSide::default(),
                wm: wmstate::WinState::default(),
                visible: None,
                opacity: 255,
                kind: wmstate::Type::Normal,
                skip_taskbar: false,
                skip_pager: false,
                desktop_hides: None,
                property: wmstate::Property::default(),
                edges: csd::EdgeHint::default(),
                allowed: wmstate::AllowedHint::default(),
                answers: wmstate::Answers::default(),
                asked: (false, false),
                fullscreen_due: Vec::new(),
                fullscreen_after: None,
                told: told::Told::default(),
                told_due: None,
                first_size: false,
                first_axes: None,
                axes: wmstate::AskedAxes::default(),
                own_size: None,
                bounds: None,
                bounds_used: false,
                capabilities: None,
                resized: None,
                state_sizes: StateSizes::default(),
                p1_grouped: false,
                p1_waiting: false,
                p2_moves: 0,
                present: None,
                frame: decor::FrameGeom::NONE,
                frame_target: None,
                reheaded: None,
                decision: decor::Decision::NONE,
                csd: None,
                rescaled: None,
                shadow_due: None,
                press_serial: 0,
                chrome: None,
                window_geometry: None,
                may_grab_keyboard: None,
                shortcuts: None,
                grant_told: None,
                grant_confirmed: None,
                grant_failed: false,
                scales,
                ack: configack::ConfigureAck::default(),
                commit_hold: {
                    let mut h = CommitHold::default();
                    h.hold((width, height), commit_now, true);
                    if drawn {
                        h.damaged();
                    }
                    h
                },
                limits: Limits::default(),
                ping: ping::Ping::default(),
                frame_sync: framesync::FrameSync::default(),
                deferred_resize: None,
                blank: None,
            },
        );
        self.refresh_input_region(w, qh);
        self.framesync_read(w, true);
        self.popups.push(w);
        self.resolve_pending_keyboard_grabs();
        // it is on top on the X screen too, where the reverse pointer goes
        self.raise_x(w);
        Ok(())
    }

    /// An override-redirect window as a borderless xdg_toplevel of its own:
    /// at its exact X position, above normal windows, on every workspace,
    /// never in the taskbar and never given the keyboard, as mutter shows an
    /// override-redirect X window.
    fn show_or_toplevel(
        &mut self,
        w: Window,
        qh: &QueueHandle<State>,
        kind: &str,
    ) -> Result<(), AnyError> {
        let (x, y, width, height, depth, dmg, border, drawn) = self.watch(w)?;
        let shape = self.window_shape(w, (width, height), border);
        let frame = decor::FrameGeom::NONE;
        let decision = self.frame_decision(w, true);
        let auto_empty = kind == "tooltip" || kind == "notification";
        let icon = self.takes_drag_icon(w, kind, (i32::from(x), i32::from(y)));
        let declared = self.declared_kind(w);
        let type_ = declared.map_or(0, wmstate::initial_type);
        let (has_state, has_type, has_skip, has_focus, has_stick, has_unconstrained, has_workspace) =
            self.sync
                .as_ref()
                .map_or((false, false, false, false, false, false, false), |s| {
                    (
                        s.has("initial-state"),
                        s.has("window-type"),
                        s.has("skip-taskbar"),
                        s.has("map-focus"),
                        s.has("stick"),
                        s.has("or-unconstrained"),
                        s.has("workspace-requests") || s.has("sticky"),
                    )
                });
        // on every workspace, as an override-redirect window is part of none
        // on GNOME's own Xwayland: asked with the initial state where the
        // extension has its workspace key, which waits for the window (a
        // `Stick` sent now reaches an extension that does not know the window
        // yet: NoSuchWindow); else `Stick`, as before
        let sticky_at_map = has_state && has_workspace;
        let compositor = self.compositor.clone().expect("checked at start");
        let wm_base = self.wm_base.clone().expect("checked at start");
        let surface = self.surfaces.create(&compositor, qh, w);
        let xdg_surface = wm_base.get_xdg_surface(&surface, qh, w);
        let toplevel = xdg_surface.get_toplevel(qh, w);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&surface, qh, ()));
        let fractional = self
            .fractional_manager
            .as_ref()
            .map(|m| m.get_fractional_scale(&surface, qh, ()));
        let (lw, lh) = self.logical_size(i32::from(width), i32::from(height));
        let (lw, lh) = (lw.max(1), lh.max(1));
        if let Some(v) = viewport.as_ref() {
            v.set_destination(lw, lh);
        }
        // mutter neither resizes nor tiles it: its size is the X window's, at
        // every commit (`limits`)
        let mut limits = Limits::of_its_size();
        let shows = limits::Shows {
            size: (width, height),
            border,
            frame,
            shadow_waits: false,
            scale: self.scale(),
        };
        limits.send(&toplevel, &shows, (self.commit_clock)());
        let tag_show = self.tag(&toplevel, w);
        let title = self.title(w);
        send_title(&toplevel, &title);
        if auto_empty || icon {
            let region = compositor.create_region(qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();
        }
        // what the desktop is told before the first frame, as mutter applies
        // an X window's initial state at manage
        if let Some(sync) = self.sync.as_mut() {
            let desk = sync
                .geo
                .space()
                .to_desk(Rect::new(i32::from(x), i32::from(y), 1, 1));
            // V35: a user move is not kept out of the top bar by the
            // work-area constraint, so an override-redirect window at y < the
            // top bar's height stays at its exact X position, as on GNOME's
            // own Xwayland.
            if has_unconstrained {
                sync.tell(Request::SetInitialPositionUnconstrained {
                    xid: w,
                    x: desk.x,
                    y: desk.y,
                });
            } else {
                sync.tell(Request::SetInitialPosition {
                    xid: w,
                    x: desk.x,
                    y: desk.y,
                });
            }
            if has_state {
                sync.tell(Request::SetInitialState {
                    xid: w,
                    workspace: sticky_at_map.then_some(-1),
                    above: true,
                    attention: false,
                    type_: if has_type { type_ } else { 0 },
                    skip_taskbar: has_skip.then_some(true),
                    user_time: None,
                    no_input: has_focus.then_some(true),
                    restore_rect: None,
                    minimized: None,
                    maximize_axes: None,
                });
            }
            if has_stick && !sticky_at_map {
                sync.tell(Request::Stick { xid: w, on: true });
            }
        }
        // E14: mutter never focuses an override-redirect window: a click raises it, but the
        // keyboard stays where it was
        let no_focus_told = self.has_no_focus();
        if no_focus_told && let Some(sync) = self.sync.as_mut() {
            sync.tell(Request::SetNoFocus { xid: w, on: true });
        }
        // `_NET_WM_WINDOW_OPACITY` as mutter reads it at manage: the
        // extension has it before the window's first commit, and so before
        // its first frame
        let opacity = wmstate::opacity_u8(self.window_opacity(w));
        self.opacity_at_map(w, opacity);
        surface.commit();
        let scales = self.next_scales();
        let commit_now = (self.commit_clock)();
        let client = self.client_of(w);
        self.windows.insert(
            w,
            Shown {
                x,
                y,
                width,
                height,
                at: (x, y),
                border,
                above: None,
                depth,
                shape,
                input: None,
                input_shaped: false,
                input_for: None,
                auto_empty,
                damage: dmg,
                pixmap: None,
                source_picture: None,
                opaque_told: None,
                render_failed: false,
                #[cfg(test)]
                force_render: None,
                #[cfg(test)]
                render_fallbacks: 0,
                #[cfg(test)]
                render_frames: 0,
                #[cfg(test)]
                mask_frames: 0,
                surface,
                xdg_surface,
                viewport,
                fractional,
                role: Role::Toplevel(toplevel),
                or_toplevel: true,
                tag_show,
                no_focus_told,
                configured: false,
                buffers: None,
                dirty: true,
                damage_rects: Vec::new(),
                frames: 0,
                frame_pending: false,
                suspended: false,
                suspended_damage: 0,
                reposition_token: None,
                committed_at: None,
                client,
                client_leader: None,
                app_id: String::new(),
                app_matched: false,
                gtk_surface: None,
                gtk_props: gtkshell::Properties::default(),
                iconic: false,
                initial_minimized: false,
                parent: None,
                dialog: None,
                maximized: false,
                fullscreen: false,
                tiles: 0,
                resizing: false,
                dragged: DraggedSide::default(),
                wm: wmstate::WinState::default(),
                visible: None,
                opacity,
                kind: declared.unwrap_or(wmstate::Type::Normal),
                skip_taskbar: true,
                skip_pager: true,
                desktop_hides: None,
                property: wmstate::Property::default(),
                edges: csd::EdgeHint::default(),
                allowed: wmstate::AllowedHint::default(),
                answers: wmstate::Answers::default(),
                asked: (false, false),
                fullscreen_due: Vec::new(),
                fullscreen_after: None,
                told: told::Told::default(),
                told_due: None,
                first_size: false,
                first_axes: None,
                axes: wmstate::AskedAxes::default(),
                own_size: None,
                bounds: None,
                bounds_used: false,
                capabilities: None,
                resized: None,
                state_sizes: StateSizes::default(),
                p1_grouped: false,
                p1_waiting: false,
                p2_moves: 0,
                present: None,
                frame,
                frame_target: None,
                reheaded: None,
                decision,
                csd: None,
                rescaled: None,
                shadow_due: None,
                press_serial: 0,
                chrome: None,
                window_geometry: None,
                may_grab_keyboard: None,
                shortcuts: None,
                grant_told: None,
                grant_confirmed: None,
                grant_failed: false,
                scales,
                ack: configack::ConfigureAck::default(),
                commit_hold: {
                    let mut h = CommitHold::default();
                    h.hold((width, height), commit_now, true);
                    if drawn {
                        h.damaged();
                    }
                    h
                },
                limits,
                ping: ping::Ping::default(),
                frame_sync: framesync::FrameSync::default(),
                deferred_resize: None,
                blank: None,
            },
        );
        // mutter loads _NET_WM_SYNC_REQUEST_COUNTER for override-redirect
        // windows too (INCLUDE_OR) and sends them FRAME_DRAWN: a GTK 3 one
        // with an extended counter waits for it before its next frame
        self.framesync_read(w, true);
        if let Some(sync) = self.sync.as_mut() {
            let r = Rect::new(
                i32::from(x),
                i32::from(y),
                i32::from(width),
                i32::from(height),
            );
            sync.geo.track(w, r);
            sync.geo.set_free(w, true);
        }
        self.refresh_input_region(w, qh);
        self.resolve_pending_keyboard_grabs();
        self.sync_desktop_hides(w);
        crate::log!(
            "-showwindows: showing {w:#x} (override-redirect {kind}) as a borderless toplevel at {x},{y} {width}x{height}"
        );
        Ok(())
    }

    /// `_NET_WM_WINDOW_TYPE`'s first atom's name, for the log.
    fn window_type(&self, w: Window) -> String {
        self.x
            .get_property(
                false,
                w,
                self.atoms.net_wm_window_type,
                AtomEnum::ATOM,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .and_then(|a| self.x.get_atom_name(a).ok()?.reply().ok())
            .map(|r| {
                String::from_utf8_lossy(&r.name)
                    .trim_start_matches("_NET_WM_WINDOW_TYPE_")
                    .to_lowercase()
            })
            .unwrap_or_else(|| "untyped".into())
    }

    /// `w` is no longer shown, nor are the popups on it. Those whose X
    /// windows are still up come back on another parent, but only once
    /// every window this hide takes is gone: a popup shown again while its
    /// old parent's own parent is still going would be put on that window,
    /// whose destruction then leaves a popup under it ("destroyed popup not
    /// top most popup", which ends the connection).
    fn hide(&mut self, w: Window, qh: &QueueHandle<State>) {
        self.rehome.begin();
        let back = self.hide_one(w, qh);
        let again = self.rehome.end(back);
        self.show_again(again, qh);
    }

    /// v_withdrawpos: where the X window of framed toplevel `w` goes when its
    /// client withdraws it, and where the bridge last had it (asked before
    /// `hide`): the visible frame's top-left, as mutter's unframe puts
    /// a withdrawn window (`meta_window_destroy_frame` reparents it to the
    /// root at the visible frame's position, meta-x11-frame.c:248-268, after
    /// `send_configure_notify` said so, window-x11.c:682-688 and 340-358).
    /// A client that maps it again where it is (USPosition or PPosition,
    /// NorthWest gravity) then opens where it was, not one header lower
    /// every time (`show` takes the position as the frame's). The frame's
    /// top-left is the content's minus the header in X pixels (the visible
    /// frame has no side border).
    fn unframed(&self, w: Window) -> Option<Unframed> {
        let s = self.windows.get(&w)?;
        if !matches!(s.role, Role::Toplevel(_)) {
            return None;
        }
        let hh = frame_x(s.frame, self.scale()).header;
        if hh <= 0 {
            return None; // not framed, or fullscreen (a maximised window keeps its header)
        }
        // where the bridge last had the X window: its own last configure
        // (the sync's) or the last ConfigureNotify
        let known = self
            .sync
            .as_ref()
            .and_then(|sync| sync.geo.x_rect(w))
            .map_or((i32::from(s.at.0), i32::from(s.at.1)), |r| (r.x, r.y));
        Some(Unframed {
            known,
            to: (known.0, known.1.saturating_sub(hh)),
        })
    }

    /// The client withdrew toplevel `w` (its UnmapNotify, after `hide`): its X
    /// window goes where mutter's unframe puts it, with the synthetic
    /// ConfigureNotify ([`unframed`](Self::unframed)), and the window
    /// manager's state goes off it ([`withdraw`]). The move only while the X
    /// window is where the bridge last knew it: a client that moved its
    /// withdrawn window (before its map, as GTK's gtk_window_move does) keeps
    /// its own position, as mutter applies that ConfigureRequest after the
    /// unframe.
    ///
    /// The window may be gone by now, and its id another window's, which the
    /// client has given its own state before its map (a program ended and
    /// another one started: the X server gives the next client the same ids).
    /// So the X server is held for the look and the requests, and they are
    /// sent only if no DestroyNotify of `w` has come by then. (mutter has no
    /// such care: its XDeleteProperty takes the next window's state,
    /// window-x11.c:595-621.)
    fn withdrawn(&mut self, w: Window, unframed: Option<Unframed>) {
        let grabbed = self.x.grab_server().is_ok();
        let at = self.x.get_geometry(w).ok().and_then(|c| c.reply().ok());
        match at {
            Some(g) if !self.destroyed_meanwhile(w) => {
                if let Some(Unframed { known, to: (x, y) }) = unframed
                    && (i32::from(g.x), i32::from(g.y)) == known
                    && self
                        .x
                        .configure_window(w, &ConfigureWindowAux::new().x(x).y(y))
                        .is_ok()
                {
                    let ev = synthetic_configure(
                        w,
                        x,
                        y,
                        u32::from(g.width),
                        u32::from(g.height),
                        g.border_width,
                    );
                    let _ = self.x.send_event(false, w, EventMask::STRUCTURE_NOTIFY, ev);
                    crate::vlog!(
                        "-showwindows: {w:#x} withdrawn: its X window goes to its frame's top-left {x},{y}"
                    );
                }
                withdraw(&self.x, w, &self.atoms);
            }
            _ => crate::vlog!(
                "-showwindows: {w:#x} withdrawn and destroyed: no state to clean off it"
            ),
        }
        if grabbed {
            let _ = self.x.ungrab_server();
            let _ = self.x.flush();
        }
    }

    /// Whether window `w`, whose event is being worked, has been destroyed
    /// since: its DestroyNotify is among the events the X server sent before
    /// its last answer. They are read here and keep their turn
    /// ([`next_x_event`](Self::next_x_event)).
    fn destroyed_meanwhile(&mut self, w: Window) -> bool {
        // (an error comes again at the loop's own read)
        while let Ok(Some(e)) = self.x.poll_for_event_with_sequence() {
            self.x_ahead.push_back(e);
        }
        self.x_ahead
            .iter()
            .any(|(e, _)| matches!(e, Event::DestroyNotify(d) if d.window == w))
    }

    /// The next X event, with its full sequence number.
    fn next_x_event(&mut self) -> Result<Option<(Event, u64)>, x11rb::errors::ConnectionError> {
        match self.x_ahead.pop_front() {
            Some(e) => Ok(Some(e)),
            None => self.x.poll_for_event_with_sequence(),
        }
    }

    /// Shows the popups `hide`s took again (`surfaces::Rehome::end`: none
    /// while a hide is under way), each where it fits.
    fn show_again(&mut self, popups: Vec<Window>, qh: &QueueHandle<State>) {
        for c in popups {
            self.consider(c, qh);
        }
    }

    /// `hide`'s work for `w` and the popups on it; the popups to show again.
    fn hide_one(&mut self, w: Window, qh: &QueueHandle<State>) -> Vec<Window> {
        // before its surfaces are destroyed: the compositor's leave of one
        // under a drag must not destroy the offer (the dnd machines' contract)
        let gone = self.dnd.window_gone(w, monotonic_millis());
        self.dnd_apply(gone);
        self.keyboard_grab_window_gone(w);
        self.confine_window_hiding(w);
        if self.screen_mode() {
            self.remove_member(w);
            return Vec::new();
        }
        if !self.windows.contains_key(&w) {
            return Vec::new();
        }
        // popups on it go first (xdg-shell: children before parents), and
        // come back on another parent if their X windows are still up
        let children: Vec<Window> = self
            .popups
            .iter()
            .rev()
            .filter(|p| matches!(self.windows.get(*p).map(|s| &s.role), Some(Role::Popup { parent, .. }) if *parent == w))
            .copied()
            .collect();
        for c in &children {
            self.hide(*c, qh);
        }
        let Some(mut s) = self.windows.remove(&w) else {
            return children;
        };
        if let Some(alarm) = s.frame_sync.alarm() {
            self.sync_destroy_alarm(alarm);
        }
        // (a window that was unmapped has it cleaned off with the rest,
        // `withdrawn`: its id may be another window's by now)
        if matches!(s.role, Role::Toplevel(_))
            && self.mapped.contains(&w)
            && self.wm_announced
            && self.sync.as_ref().is_some_and(|x| x.has("workspaces"))
        {
            let _ = self.x.delete_property(w, self.atoms.net_wm_desktop);
        }
        if self.client_list.gone(w) {
            self.publish_client_list();
        }
        if let Some(p) = s.present.take() {
            destroy_present(p);
        }
        // what is left of its invisible first commit (the shared buffer stays)
        if let Some(b) = s.blank.take() {
            b.destroy();
        }
        // A transient that had the keyboard and goes away gives it back to its
        // parent, as an X window manager does; GNOME alone leaves it nowhere
        // (a Wine tooltip over the Find dialog did, measured).  `parent` is
        // the xdg_toplevel's set_parent, so only our own windows are involved.
        let parent = s.parent;
        let revert = focus_after_close(w, self.focus_left, self.keyboard_on, parent);
        if self.focus_left.is_some_and(|(f, _)| f == w) {
            self.focus_left = None;
        }
        self.popups.retain(|p| *p != w);
        self.sync_forget(w);
        self.p1_gone(w);
        crate::log!("-showwindows: {w:#x} went away after {} frame(s)", s.frames);
        // the window may be gone already, and its Damage with it
        super::destroy_damage(&self.x, s.damage);
        s.free_named(&self.x);
        if let Some(mut b) = s.buffers {
            free_copy_dst(&self.x, &mut b);
            let _ = shm::detach(&self.x, b.seg);
            for buf in &b.buffers {
                buf.destroy();
            }
            b.pool.destroy();
        }
        if self.lock.as_ref().is_some_and(|l| l.window == w) {
            self.unlock();
        }
        if let Some(d) = s.dialog {
            d.destroy();
        }
        // The gtk_surface1 goes before the wl_surface it is for (version 4's
        // release; an older compositor has no release, the object goes with
        // the surface): a request on it after that is a protocol error that
        // would end every shown window's one connection.
        if let Some(g) = s.gtk_surface.take()
            && g.version() >= 4
        {
            g.release();
        }
        // The toplevel role goes first, the chrome after it: GNOME's close
        // animation plays on the role and keeps the header (a subsurface of
        // the wl_surface, not of the role) in its last frames. The
        // wl_surfaces stay until the role's destruction is committed, then
        // the subsurfaces and their surfaces follow.
        match s.role {
            Role::Toplevel(t) | Role::Screen { toplevel: t, .. } => t.destroy(),
            Role::Popup { popup, .. } => popup.destroy(),
        }
        s.surface.commit();
        if let Some(c) = s.chrome {
            c.destroy();
        }
        s.xdg_surface.destroy();
        s.surface.destroy();
        if self.pointer_on == Some(w) {
            self.release_buttons();
            self.pointer_on = None;
        }
        if self.keyboard_on == Some(w) {
            // -engine xwayland: after what the pointer sent the seat, as
            // for the keyboard's leave (`keyboard.rs`)
            self.x_input_follows();
            self.release_keys();
            self.keyboard_on = None;
        }
        self.update_confine();
        if let Some(p) = revert
            && self.state_synced_toplevel(p)
            && let Some(sync) = self.sync.as_mut()
        {
            sync.tell(Request::Activate {
                xid: p,
                timestamp: self.input_time,
            });
            crate::vlog!(
                "-showwindows: {w:#x} had the keyboard and went away: focus back to its parent {p:#x}"
            );
        }
        children
    }

    /// Wires the wlhost seat's devices onto the reverse master (at start,
    /// `flags` None, and on every hierarchy change) and tells the seat
    /// whether they all are: until then it holds its input.
    fn rewire(&mut self, flags: Option<xinput::HierarchyMask>) {
        let Some((seat, n)) = &self.engine_seat else {
            return;
        };
        let missing = match flags {
            None => super::seatwiring::wire(&self.x, *n, self.devs.pointer),
            Some(flags) => super::seatwiring::on_hierarchy(&self.x, *n, self.devs.pointer, flags),
        };
        seat.set_wired(missing == 0);
        if missing == 0 {
            self.seat_wired();
        }
    }

    fn x_event(&mut self, ev: Event, seq: u64, qh: &QueueHandle<State>) {
        if self.cover_event(&ev, seq) {
            return;
        }
        if self.screens.event(&ev, self.last_pos) {
            self.screen_changed();
        }
        // the reverse master's XI_Enter/XI_Leave (`crossing`)
        if self.crossing.event(&self.x, &ev, seq) {
            return;
        }
        self.heard.event(&ev);
        self.xsel_event(&ev);
        // a window went out of sight, and in X a grab maybe with it
        if let Event::UnmapNotify(UnmapNotifyEvent { window, .. })
        | Event::DestroyNotify(DestroyNotifyEvent { window, .. })
        | Event::ReparentNotify(ReparentNotifyEvent { window, .. }) = ev
        {
            self.grab_window_changed(window);
        }
        match ev {
            // A press the bridge injected for the desktop's input: pair the
            // compositor time it came with to the X server's (activation
            // compares the request's X timestamp with this clock).
            // (the core keyboard's come only while the desktop's keys go to
            // it: `coreroute`)
            Event::XinputRawKeyPress(e)
                if self.devs.owns(e.deviceid) || e.deviceid == coreroute::CORE_KEYBOARD =>
            {
                self.note_x_press(e.deviceid, e.detail, e.time);
            }
            Event::XinputRawButtonPress(e) if self.devs.owns(e.deviceid) => {
                self.note_x_press(e.deviceid, e.detail, e.time);
            }
            // a device came, went, was re-enabled or moved: the seat's
            // devices go (back) on the reverse master
            Event::XinputHierarchy(e) => self.rewire(Some(e.flags)),
            // (selected only while a client needs it: `latekbd`)
            Event::XkbStateNotify(e) => self.keyboard_state_event(&e, seq),
            // A window of the bridge's own (a restarted agent's clipboard
            // window): its connection keeps its devices
            Event::CreateNotify(e) if e.parent == self.root && self.bridge_window(e.window) => {
                crate::vlog!(
                    "-showwindows: {:#x} is the bridge's own window (X client {:#x}): not adopted",
                    e.window,
                    self.client_of(e.window)
                );
            }
            // A new top-level window: give its client the reverse master now,
            // before the window is mapped (see `adopt_at_create`), and watch
            // it with DAMAGE from now: a client that draws before it maps (its
            // backing store, its first frame) is seen, not missed by a Damage
            // made at show. An override-redirect window gets the DAMAGE (its
            // popup is made later), not the reverse master, and so does a
            // desktop driver's.
            Event::CreateNotify(e) if e.parent == self.root => {
                self.late_keyboard_window(e.window, seq);
                let watched = watch_damage(&self.x, e.window);
                if !e.override_redirect {
                    self.adopt_new(e.window);
                }
                match watched {
                    Ok(object) => {
                        self.adopted_damage.insert(
                            e.window,
                            AdoptedDamage {
                                object,
                                drawn: false,
                            },
                        );
                    }
                    Err(err) => crate::vlog!(
                        "-showwindows: can't watch {:#x} from its CreateNotify: {err}",
                        e.window
                    ),
                }
                if !e.override_redirect && self.desktop_files && !self.screen_mode() {
                    // V36: its identity and management properties may be set
                    // after the create and before the map: hear them, and
                    // decide its early entry once they have settled (`early`)
                    let _ = self
                        .heard
                        .keep(&self.x, e.window, EventMask::PROPERTY_CHANGE);
                    self.early_arm(e.window);
                }
            }
            Event::MapNotify(e) if e.event == self.root => {
                // the window manager's state first, before GTK's first
                // layout, as mutter writes it at manage (`manage`)
                self.manage_at_map(e.window, e.override_redirect);
                self.mapped.insert(e.window);
                self.dismissed.retain(|d| *d != e.window);
                self.early_mapped(e.window);
                self.consider(e.window, qh);
                self.manage_at_map_done(e.window);
            }
            Event::UnmapNotify(e) if e.event == self.root => {
                self.mapped.remove(&e.window);
                // the client withdrew its window: the window manager's state
                // goes with it, so the next map starts from what the client
                // writes then, and WM_STATE says Withdrawn, as mutter does at
                // withdraw (`withdraw`)
                let withdrawn = self.wm_announced
                    && self
                        .windows
                        .get(&e.window)
                        .is_some_and(|s| matches!(s.role, Role::Toplevel(_)));
                // (before `hide`: it needs the frame the window had)
                let unframed = self.unframed(e.window).filter(|_| withdrawn);
                self.hide(e.window, qh);
                self.drag_icon_gone(e.window);
                self.unshown_drop(e.window);
                if withdrawn {
                    self.withdrawn(e.window, unframed);
                }
            }
            Event::DestroyNotify(e) => {
                self.drivers.remove(&e.window);
                self.dismissed.retain(|d| *d != e.window);
                if let Some(a) = self.adopted_damage.remove(&e.window) {
                    super::destroy_damage(&self.x, a.object);
                }
                self.hide(e.window, qh);
                self.drag_icon_gone(e.window);
                self.unshown_drop(e.window);
                self.early_gone(e.window);
                self.late_keyboard_window_gone(e.window, seq);
            }
            Event::ReparentNotify(e) if e.parent != self.root => {
                self.drivers.remove(&e.window);
                if let Some(a) = self.adopted_damage.remove(&e.window) {
                    super::destroy_damage(&self.x, a.object);
                }
                self.hide(e.window, qh);
                self.unshown_drop(e.window);
                self.early_gone(e.window);
                self.late_keyboard_window_gone(e.window, seq);
            }
            // the X screen itself was resized (xrandr, a VNC client's size):
            // the pointer reaches the new size, and the sync checks the
            // desktop's layout against it
            Event::ConfigureNotify(e) if e.window == self.root => {
                if !self.screen_mode() && (e.width, e.height) != self.screen {
                    crate::vlog!(
                        "-showwindows: the X screen is {}x{} now (was {}x{})",
                        e.width,
                        e.height,
                        self.screen.0,
                        self.screen.1
                    );
                    self.screen = (e.width, e.height);
                    self.resized();
                }
            }
            Event::ConfigureNotify(e) if e.event == self.root => {
                let (w, h) = (e.width + 2 * e.border_width, e.height + 2 * e.border_width);
                self.unshown_configured(e.window, (e.x, e.y, w, h));
                self.drag_icon_moved(e.window, (i32::from(e.x), i32::from(e.y)));
                if let Some(c) = self.canvas.as_mut() {
                    c.restacked = true;
                    if let Some(m) = c.members.get_mut(&e.window) {
                        (m.x, m.y) = (e.x, e.y);
                        if (w, h) != (m.width, m.height) {
                            (m.width, m.height) = (w, h);
                            Self::drop_pixmap(&self.x, m);
                        }
                    }
                    self.screen_dirty();
                    return;
                }
                // a client moving its own top-level while a button is held on
                // it (a drag handle, a toolkit's emulated move without a
                // window manager): the client carries its own drag; keep the
                // pointer mapping stable while it does (`begin_move`), but do
                // not hand the drag to the desktop's interactive move — its
                // grab takes the pointer off the window's surface mid-drag
                if !self.screen_mode()
                    && self.moving.is_none()
                    && !self.buttons_down.is_empty()
                    && self.pointer_on == Some(e.window)
                    && self.windows.get(&e.window).is_some_and(|s| {
                        matches!(s.role, Role::Toplevel(_))
                            && (e.x, e.y) != (s.x, s.y)
                            && (w, h) == (s.width, s.height)
                    })
                {
                    self.begin_move(e.window);
                }
                if !self.windows.contains_key(&e.window)
                    && e.override_redirect
                    && !self.screen_mode()
                {
                    // a popup mapped off the screen and moved onto it. (One
                    // whose MapNotify still waits is shown there: `consider`
                    // asks for the state of now, and found a drag's icon
                    // mapped before the bridge had read that the drag began,
                    // so that the pointer did not go through it.)
                    if self.mapped.contains(&e.window) {
                        self.consider(e.window, qh);
                    }
                    return;
                }
                // A queued notification can predate a compositor popup slide.
                // Use the server's current position, not that stale event.
                let pos = if self
                    .windows
                    .get(&e.window)
                    .is_some_and(|s| matches!(s.role, Role::Popup { .. }))
                {
                    self.shown_origin(e.window)
                        .map(|(x, y)| (x as i16, y as i16))
                        .unwrap_or((e.x, e.y))
                } else {
                    (e.x, e.y)
                };
                // (before anything below takes the new geometry with the
                // shadow the window had)
                self.shadow_first(e.window, pos, (w, h), seq);
                let synced = self.synced_toplevel(e.window);
                let toplevel = self
                    .windows
                    .get(&e.window)
                    .is_some_and(|s| matches!(s.role, Role::Toplevel(_)));
                if toplevel {
                    self.on_screen.push(e.window);
                }
                let desk = self
                    .sync
                    .as_ref()
                    .and_then(|sync| sync.geo.desk(e.window).map(|d| sync.geo.space().to_x(d)));
                let mut restacked = false;
                let hold_now = (self.commit_clock)();
                let popup_old = self.windows.get(&e.window).and_then(|s| match s.role {
                    Role::Popup { parent, .. } => Some((parent, s.at, (s.width, s.height))),
                    _ => None,
                });
                // a size that neither a configure nor a report of the
                // desktop's gave it is the client's own
                let own_size = self.windows.get(&e.window).map(Shown::x_size) != Some((w, h))
                    && self.desktop_size(e.window) != Some((w, h));
                if let Some(s) = self.windows.get_mut(&e.window) {
                    // X's answer to a resize the compositor asked for: the
                    // commit below may ack that configure (configack.rs)
                    s.ack.x_answered(seq);
                    // a restack (or nothing): the same geometry, or a new
                    // sibling below (an XRaiseWindow keeps the sibling when
                    // the window that was on top is the one below it now)
                    restacked = winsync::restack_event(
                        (s.at, s.width, s.height, s.above),
                        (pos, w, h, e.above_sibling),
                    );
                    s.at = pos;
                    s.border = e.border_width;
                    s.above = Some(e.above_sibling);
                    // the X server did the size the bridge last configured
                    // (or a later one): its own size counts from here
                    if s.resized.is_some_and(|(_, sent)| seq >= sent) {
                        s.resized = None;
                    }
                    if synced {
                        // the pointer maps from where the desktop has it
                        (s.x, s.y) = winsync::pointer_origin(desk, pos);
                    } else if mirror_position(self.moving, e.window, &self.buttons_down) {
                        (s.x, s.y) = pos;
                    } else {
                        self.moving_pos = Some(pos);
                    }
                    if (w, h) != (s.width, s.height) {
                        if frame_bytes(w, h).is_none() {
                            crate::warning!(
                                "-showwindows: {:#x} grew to {w}x{h}, too big to show",
                                e.window
                            );
                            self.hide(e.window, qh);
                            // still mapped: mutter manages and paints it
                            self.unshown_follow(e.window);
                            return;
                        }
                        (s.width, s.height) = (w, h);
                        if let Some(c) = &mut s.chrome {
                            c.dirty = true;
                            // the shadow follows the size
                            c.shadow_dirty = true;
                        }
                        // the window got a new pixmap
                        s.free_named(&self.x);
                        s.dirty = true;
                        // The pixmap's new area may not be drawn yet (black
                        // for a background-None client): do not paint now.
                        // The content commits once the client has damaged
                        // the window since (bounded, `commithold`); a
                        // client's own resize has no compositor configure
                        // before it, so its hold starts here.
                        let first = s.frames == 0;
                        s.commit_hold.x_configured((w, h), hold_now, first);
                        if own_size {
                            s.limits.resized((w, h), s.border, hold_now);
                        }
                        // before the commit of the new size (a popup's, or
                        // its parent's) that mutter would check
                        self.keep_popups_on(e.window, qh);
                    }
                }
                if let Some((_, old_at, old_size)) = popup_old
                    && (old_at != pos || old_size != (w, h))
                    && self.windows.contains_key(&e.window)
                {
                    self.popup_moved(e.window, qh);
                }
                // the client's answer to a new S, if it is that (`csd`):
                // before its resize goes to the desktop
                self.csd_resized(e.window);
                self.sync_x_configured(&e, seq, restacked);
                // X's stacking changed of its own accord (no extension): the
                // published list stays truthful about X
                if restacked {
                    self.publish_client_list();
                }
                self.confine_configured(e.window);
            }
            // a configure of a grab's window we watch ourselves
            Event::ConfigureNotify(e) => self.confine_configured(e.window),
            Event::CirculateNotify(_) => {
                if let Some(c) = self.canvas.as_mut() {
                    c.restacked = true;
                    self.screen_dirty();
                }
            }
            // the window's bounding shape changed (xeyes' eyes, an OSD
            // animating its outline, a client clearing its shape): re-read
            // it, re-mask the whole frame (a format change reallocs)
            Event::ShapeNotify(e) => {
                let Some((ow, oh, border)) = self
                    .windows
                    .get(&e.affected_window)
                    .map(|s| (s.width, s.height, s.border))
                else {
                    return;
                };
                match e.shape_kind {
                    xshape::SK::BOUNDING => {
                        let region = self.window_shape(e.affected_window, (ow, oh), border);
                        let Some(s) = self.windows.get_mut(&e.affected_window) else {
                            return;
                        };
                        if s.shape == region {
                            return;
                        }
                        s.shape = region;
                        s.dirty = true;
                        s.damage_rects.clear();
                        // the effective input is bounding ∩ input too
                        self.refresh_input_region(e.affected_window, qh);
                        self.paint(e.affected_window);
                    }
                    xshape::SK::INPUT => self.refresh_input_region(e.affected_window, qh),
                    _ => {}
                }
            }
            Event::DamageNotify(e) => {
                let rects = super::take_damage(&self.x, e.damage);
                self.drag_icon_drawn(e.drawable);
                if self
                    .canvas
                    .as_ref()
                    .is_some_and(|c| c.members.contains_key(&e.drawable))
                {
                    self.screen_dirty();
                } else if let Some(s) = self.windows.get_mut(&e.drawable) {
                    s.commit_hold.damaged();
                    let mut damage = Vec::with_capacity(rects.len());
                    for r in rects {
                        if let Some(r) = frame::clip_damage(
                            (
                                i32::from(r.x),
                                i32::from(r.y),
                                i32::from(r.width),
                                i32::from(r.height),
                            ),
                            (s.width, s.height),
                        ) {
                            damage.push(r);
                        }
                    }
                    frame::coalesce_damage(&mut damage);
                    if s.suspended {
                        // nobody can see it: keep what came (bounded by
                        // `coalesce_damage`) for the one frame the release
                        // commits, and count the events held
                        s.suspended_damage = s.suspended_damage.saturating_add(1);
                    }
                    // `take_damage` subtracted these from the Damage object:
                    // they add to what an earlier notification left for a
                    // frame not painted yet (one waiting for the compositor's
                    // frame callback, or held). Replacing it lost those
                    // rectangles, a stale tile until they were drawn again.
                    s.damage_rects.extend(damage);
                    frame::coalesce_damage(&mut s.damage_rects);
                    s.dirty = true;
                    self.paint(e.drawable);
                } else if let Some(a) = self.adopted_damage.get_mut(&e.drawable) {
                    // drew before it was mapped: its first frame need not
                    // wait for a damage that may never come
                    a.drawn = true;
                }
            }
            Event::SyncAlarmNotify(e) => self.framesync_alarm(e),
            ev @ Event::PropertyNotify(_) => self.property_notify(ev, qh),
            // mutter reads this one in any format (`grabs`)
            Event::ClientMessage(e) if e.type_ == self.atoms.xwayland_may_grab_keyboard => {
                self.may_grab_message(&e)
            }
            // the X target's answer to a Wayland drag (to D)
            Event::ClientMessage(e) if e.window == self.dnd_window => self.dnd_client_message(e),
            // an X source's XDND messages to the proxy P
            Event::ClientMessage(e) if e.window == self.dnd_proxy => self.dnd_proxy_message(e),
            // a client asking the window manager (EWMH / ICCCM requests to the root)
            Event::ClientMessage(e) if e.format == 32 => self.client_message(e),
            // XdndSelection's owner changed: an X source took it from D
            Event::XfixesSelectionNotify(e) if e.selection == self.dnd_atoms.selection => {
                self.dnd_owned_at = if e.owner == self.dnd_window {
                    e.selection_timestamp
                } else {
                    0
                };
                self.dnd_source_owned_at = if e.owner != x11rb::NONE && e.owner != self.dnd_window {
                    e.selection_timestamp
                } else {
                    0
                };
                let owner = (e.owner != x11rb::NONE).then_some(e.owner);
                let held = self.dnd_held();
                self.dnd_sync_modifiers();
                let cmds = self.dnd.selection_owner(owner, held);
                self.dnd_apply(cmds);
            }
            Event::SelectionRequest(e) if e.owner == self.dnd_window => {
                if e.selection == self.dnd_atoms.selection {
                    self.dnd_selection_request(e);
                }
            }
            // (away from our windows it is the root's: `came_back` reads the
            // window's once the pointer is in one)
            Event::XfixesCursorNotify(_) if self.away.is_some() => {}
            Event::XfixesCursorNotify(_) => self.update_cursor(),
            // a core keymap change (SetModifierMapping and the like): the DnD
            // mirror's cached modifier map follows it
            Event::MappingNotify(_) => self.refresh_modmap(),
            Event::Error(e) => {
                #[cfg(test)]
                self.x_errors.push(format!("{e:?}"));
                crate::vlog!("-showwindows: X error {e:?}")
            }
            _ => {}
        }
    }

    /// The current dispatch's number, for a `-verbose` line about one of its
    /// events: the dispatch's end is then logged too.
    fn dispatch_tag(&self) -> u64 {
        self.dispatch_tagged.set(true);
        self.dispatch_count
    }

    /// Work the Wayland handlers queued.
    fn after_dispatch(&mut self, qh: &QueueHandle<State>) {
        self.dispatch_count += 1;
        if self.dispatch_tagged.replace(false) {
            crate::vlog!("-showwindows: dispatch {} end", self.dispatch_count);
        }
        self.leave_now();
        if std::mem::take(&mut self.cursor_due) && self.away.is_none() {
            // (-engine xwayland: the X cursor is the root's until Xwayland
            // has read the seat's enter, which went another way than this
            // request)
            self.seat_barrier();
            self.update_cursor();
        }
        // the X commands of a cancel wait for the dispatch's end, where a
        // cancelling Escape (the keyboard enter at the drag's end) can go
        // before the X buttons are released
        let escape = std::mem::take(&mut self.dnd_escape);
        if self.dnd_deferred_leave.is_some() && !self.dnd.holds_buttons() {
            self.apply_deferred_leave();
        }
        let cmds = self.dnd.dispatch_done(monotonic_millis(), escape);
        self.dnd_apply(cmds);
        if !self.dnd.holds_buttons() {
            let cmds = self.dnd.release_injected();
            self.dnd_apply(cmds);
        }
        if self.dnd_deferred_leave.is_some() && !self.dnd.holds_buttons() {
            self.apply_deferred_leave();
        }
        // only a KeyEscape sent by the dispatch just finished may use it
        self.dnd_escape_release = false;
        self.poll_settings();
        self.poll_grab_rules();
        self.poll_check_alive();
        self.ping_tick();
        self.refresh_keyboard_grabs();
        for w in std::mem::take(&mut self.frame_done) {
            if let Some(s) = self.windows.get_mut(&w) {
                s.frame_pending = false;
                if let Some(t) = s.committed_at {
                    let ms = t.elapsed().as_millis();
                    if ms > 30
                        && std::env::var_os("XWLBRIDGE_SHOW_FRAMELOG")
                            .is_some_and(|v| !v.is_empty())
                    {
                        crate::warning!(
                            "-showwindows: frame callback of {w:#x} {ms} ms after its commit (dirty: {})",
                            s.dirty
                        );
                    }
                }
            }
            // the frame messages of the commit this callback belongs to, and
            // the drag resize waiting for it, before the paint it allows
            // makes the next commit
            self.framesync_frame_done(w);
            self.paint(w);
            // the window's frame: its coalesced MoveResize, if one waits
            self.sync_send(w);
        }
        self.framesync_tick();
        self.limits_tick();
        for (w, i) in std::mem::take(&mut self.released) {
            if i < 2 {
                if let Some(b) = self.windows.get_mut(&w).and_then(|s| s.buffers.as_mut()) {
                    b.busy[i] = false;
                }
            } else if let Some(PresentKind::Cpu { busy, .. }) = self
                .windows
                .get_mut(&w)
                .and_then(|s| s.present.as_mut())
                .map(|p| &mut p.kind)
                && let Some(b) = busy.get_mut(i - 2)
            {
                *b = false;
            }
            self.paint(w);
        }
        for (w, time) in std::mem::take(&mut self.close) {
            self.close_window(w, time);
        }
        // Each configure is worked whole and in the order it came: its size
        // with its own states, then those states. One batch can hold a
        // maximise and the restore right after it (a client that asked for
        // both at once), and a size means something only in its own state.
        // Of the configures of one window that ask for a size, only the
        // newest resizes X, as a client answers the last configure
        // (`superseded`); the others keep their state's size
        // (`configure_size`). A copy of the configure before it or an echo
        // of a committed geometry asks for none (livescale.rs). The window's
        // ack waits for X's answer when X was resized (configack.rs).
        let configures = std::mem::take(&mut self.configures);
        let decides = decides_size(&configures, self.root);
        let mut restores = told::Restores::default();
        for (c, &newest) in configures.iter().zip(&decides) {
            if c.window == self.root {
                self.rescale(c.size.0, c.size.1);
                continue;
            }
            // `_NET_WM_STATE`, then `_GTK_EDGE_CONSTRAINTS`, before the
            // resize or after it, as mutter orders them (`told`)
            self.tell_before_size(c, &mut restores);
            self.edges_configured(c.window, c.states, csd::When::Before);
            let resized = self.configure_size(c, newest);
            self.edges_configured(c.window, c.states, csd::When::After);
            self.tell_after_size(c.window, newest, &mut restores);
            if let Some(s) = self.windows.get_mut(&c.window) {
                match resized {
                    Some(seq) => s.ack.resizing(seq),
                    // the window's newest size asked for X nothing
                    None if c.asks && newest => s.ack.decided(),
                    None => {}
                }
            }
            self.configure_states(c.window, c.states, c.before, qh);
        }
        // (after the configures that came before them)
        self.axes_fences_done();
        self.told_reports_due();
        // X was resized for a configure: its ack goes with the commit of X's
        // answer (configack.rs). One reply puts every ConfigureNotify of
        // those resizes in the queue; each one frees its window, whose
        // commit (in the ConfigureNotify, or with the dirty windows below)
        // then has the new size and the states just applied
        if self.windows.values().any(|s| s.ack.waits_for_x()) {
            let answer: Result<(), AnyError> = self
                .x
                .get_input_focus()
                .map_err(AnyError::from)
                .and_then(|c| c.reply().map(drop).map_err(AnyError::from));
            if let Err(e) = answer {
                crate::vlog!("-showwindows: no X answer to the resize: {e}");
            }
            while let Ok(Some((ev, seq))) = self.next_x_event() {
                self.x_event(ev, seq, qh);
            }
            for s in self.windows.values_mut() {
                s.ack.x_done();
            }
        }
        for w in std::mem::take(&mut self.popup_done) {
            crate::log!("-showwindows: the desktop dismissed popup {w:#x}");
            self.hide(w, qh);
            self.dismissed.push(w);
            // its X window is still up: mutter manages it and paints it
            // (`unshown`)
            self.unshown_follow(w);
        }
        // The keyboard went to a desktop window that isn't ours: take the X
        // focus away too, as Xwayland's window manager does, so X clients see
        // FocusOut (games pause; SDL stops passing joystick input to an
        // unfocused game unless it asked for background events). A leave
        // followed by an enter on another of our windows in the same batch
        // (another X window, or an on-screen keyboard that never takes the
        // focus) keeps the focus where `focus_x` put or left it.
        if x_focus_clears(std::mem::take(&mut self.keyboard_left), self.keyboard_on) {
            self.unfocus_x();
            self.set_active(None);
        }
        for locked in std::mem::take(&mut self.lock_events) {
            if let Some(l) = self.lock.as_mut() {
                l.active = locked;
                l.pending = false;
                crate::log!(
                    "-showwindows: pointer {} on {:#x}",
                    if locked { "locked" } else { "unlocked" },
                    l.window
                );
            }
        }
        self.expire_pending_lock();
        for m in std::mem::take(&mut self.relative) {
            self.relative_motion(m);
        }
        // after the last drain of X events: a window that moved or grew off
        // the X screen goes back on it (P2)
        self.keep_on_screen();
        // headers repaint on focus changes, never per client frame. A
        // header is active while the window appears focused: the
        // compositor's `activated` (`s.wm.focused`, set from every
        // configure), which is mutter's `meta_window_appears_focused`, what
        // its own Xwayland writes as `_NET_WM_STATE_FOCUSED` on the frame
        // (with or without a keyboard)
        let headers: Vec<Window> = self
            .windows
            .iter_mut()
            .filter_map(|(w, s)| {
                let c = s.chrome.as_mut()?;
                let active = s.wm.focused;
                if c.state.active != active {
                    c.state.active = active;
                    c.dirty = true;
                    c.shadow_dirty = true;
                }
                c.dirty.then_some(*w)
            })
            .collect();
        for w in headers {
            self.paint_header(w);
        }
        // (before the first of them is tried: `commit_timeout_ms`)
        self.dirty_pass = Some((self.commit_clock)());
        let dirty: Vec<Window> = self
            .windows
            .iter()
            .filter(|(_, s)| s.dirty)
            .map(|(w, _)| *w)
            .collect();
        for w in dirty {
            self.paint(w);
        }
    }

    /// The first size of a shown toplevel whose first configure asks for
    /// none (`size` is 0x0): its frame's window geometry cut to the
    /// compositor's `configure_bounds`, as GNOME's own Xwayland clamps an
    /// over-tall window at manage. A window already inside the bounds keeps
    /// its size, and a compositor older than v4 (or one that sent none)
    /// leaves it entirely alone. The bounds are used once; a later configure
    /// is the compositor's.
    fn first_bounds_size(&mut self, w: Window, size: (i32, i32)) -> (i32, i32) {
        let scale = self.scale();
        let Some(s) = self.windows.get_mut(&w) else {
            return size;
        };
        if s.bounds_used || !matches!(s.role, Role::Toplevel(_)) {
            return size;
        }
        s.bounds_used = true;
        // an override-redirect toplevel is unmanaged on GNOME's own
        // Xwayland: mutter never sizes it
        if s.or_toplevel || size != (0, 0) {
            return size;
        }
        let Some((bw, bh)) = s.bounds else {
            return size;
        };
        if bw <= 0 || bh <= 0 {
            return size;
        }
        let bounds = winsync::Space::new(scale).configure_size(bw, bh);
        let current = frame_x(s.frame, scale).window_size(s.x_size());
        let (cw, ch) = (i32::from(current.0), i32::from(current.1));
        let (nw, nh) = (cw.min(bounds.0).max(0), ch.min(bounds.1).max(0));
        if (nw, nh) == (cw, ch) { size } else { (nw, nh) }
    }

    /// The X size for one xdg_toplevel configure `c` of a shown toplevel:
    /// its size is its surface box in X pixels. Worked before its states
    /// (`configure_states`), so the window's recorded state is still the one
    /// before this configure. `newest`: no later configure of the window in
    /// this batch asks for a size (`superseded`); only then is X resized.
    /// A configure that asks for no size (`Configured::asks`: a copy or an
    /// echo, livescale.rs) resizes X only to the client's own size at a
    /// first restore (`first_restore`), which is no size of the configure's.
    /// The ConfigureWindow's sequence number when X was asked for a size
    /// (the configure's ack waits for X's answer to it, configack.rs).
    fn configure_size(&mut self, c: &Configured, newest: bool) -> Option<u64> {
        let (w, (width, height), st) = (c.window, c.size, c.states);
        let scale = self.scale();
        let s = self.windows.get_mut(&w)?;
        if s.present.is_some() {
            return None;
        }
        let (max, full) = (st.maximized, st.fullscreen);
        // a dimension the compositor leaves to the client in a state it
        // sizes itself: its last size for that state (`StateSizes`); a size
        // the configure does not ask for is no state's size
        let (width, height) = if c.asks {
            s.state_sizes.work(st, (width, height), scale)
        } else {
            (width, height)
        };
        // E10: the configure that carries a pre-map one-axis maximise's axis
        // (`carries_axes`: its tiled edges) sizes that axis; the other is
        // left to the client (0). The tiled dimension is the configure's, cut
        // to `configure_bounds` as S9b cuts a first size: mutter 50.1's first
        // tiled configure of a pre-map VERT window has the monitor's height
        // (0x720 on a 1280x720 monitor whose work area is 1280x688), and its
        // next one, after the first commit, the work area's; the bounds
        // where the configure leaves it 0 (HORZ: 1280x0). The other dimension
        // is the client's own size as window geometry (a framed window's
        // header included, which `configure_content` takes off again, so the
        // X content keeps its height). An untiled configure (the extension's
        // `set_maximize_flags` not applied yet) is worked as it came, and the
        // first frame keeps waiting (`first_axes`).
        let (width, height) = match s.first_axes {
            Some((axes, _)) if c.asks && carries_axes(axes, st) => {
                let bounds = s
                    .bounds
                    .map(|(bw, bh)| winsync::Space::new(scale).configure_size(bw, bh));
                // (a window that opened maximised has the work area's X
                // size now: the client's own is the one it mapped with)
                let own = s.own_size.map(|o| csd::with_shadow(o, s.frame, scale));
                let keep = frame_x(s.frame, scale).window_size(own.unwrap_or(s.x_size()));
                let tiled = |asked: i32, bound: Option<i32>| match bound.filter(|b| *b > 0) {
                    Some(b) if asked > 0 => asked.min(b),
                    Some(b) => b,
                    None => asked,
                };
                let free = |asked: i32, own: u16| if asked > 0 { asked } else { i32::from(own) };
                (
                    if axes & winsync::MAXIMIZE_HORIZONTAL != 0 {
                        tiled(width, bounds.map(|b| b.0))
                    } else {
                        free(width, keep.0)
                    },
                    if axes & winsync::MAXIMIZE_VERTICAL != 0 {
                        tiled(height, bounds.map(|b| b.1))
                    } else {
                        free(height, keep.1)
                    },
                )
            }
            _ => (width, height),
        };
        // what X was last told: a configure earlier in this batch may have
        // resized it already, and `width`/`height` lag until its
        // ConfigureNotify is worked
        let current = s.x_size();
        // the first restore of a window that opened maximised or
        // fullscreen: the client's own size (`first_restore`)
        let (own, keep) = first_restore(
            s.own_size,
            s.maximized || s.fullscreen || s.tiles != 0,
            st,
            (width, height),
            csd::without_shadow(current, s.frame, scale),
        );
        s.own_size = keep;
        // a newer configure of the window decides X's size: this one only
        // kept its state's size (above)
        if !newest {
            return None;
        }
        // A newest configure that asks for a size replaces the drag resize a
        // sync request held back, whatever it asks: the same size as X has
        // (the drag came back while the request was unanswered), another
        // drag size (held back in its turn below, or sent now when the
        // answer came already, as mutter's next pointer motion is) or no drag
        // (a maximise, fullscreen, tile or restore). The stale size never
        // goes after it.
        if c.asks && s.deferred_resize.take().is_some() {
            s.ack.cancel_deferred();
            s.frame_sync.clear_release();
            crate::vlog!(
                "-showwindows: {w:#x} configure {width}x{height} replaces the drag resize the sync request held back"
            );
        }
        if !(own.is_some()
            || (c.asks
                && width > 0
                && height > 0
                && frame_bytes(width as u16, height as u16).is_some()))
        {
            return None;
        }
        let synced = self.synced_toplevel(w);
        let s = self.windows.get(&w)?;
        // the configure is a window-geometry size; a framed window's
        // geometry is the visible frame (content + header), maximised too
        // (the header stays, as on GNOME's own Xwayland); a fullscreen one's
        // is the content (the header is detached)
        //
        // The restore configure of a window leaving fullscreen carries the
        // window geometry of its frame, not the content size, even though
        // `s.frame` is NONE while fullscreen. A configure smaller than the
        // screen while the window still says fullscreen is that restore;
        // take the chrome's header off (only the header is subtracted,
        // `configure_content`, so its margins do not matter). A window without
        // a chrome has its own frame in every state: its client's shadow,
        // which stays around the maximised or fullscreen geometry until the
        // client drops it, as mutter resizes such an X window (measured:
        // 1320x760 at -20,-20 for fullscreen on 1280x720, then 1280x720).
        let chrome_frame = s
            .chrome
            .as_ref()
            .map(|c| c.frame)
            .unwrap_or(decor::FrameGeom::NONE);
        let restoring = (s.maximized || s.fullscreen)
            && (width < self.screen.0 as i32 || height < self.screen.1 as i32);
        let use_frame = if s.chrome.is_none() {
            s.frame
        } else if !full {
            // a restore configure arrives while `s.frame` is still NONE (the
            // window's state is still the fullscreen one), and a maximised
            // configure may change the frame's tiles: the chrome's frame is
            // the one to subtract (its header is the window's)
            if restoring || max || !s.frame.is_framed() {
                chrome_frame
            } else {
                s.frame
            }
        } else {
            decor::FrameGeom::NONE
        };
        // `width`/`height` are the surface box in X pixels; the frame is
        // logical, so subtract its X size (once)
        let (gw, gh) = if use_frame.is_framed() || use_frame.has_shadow() {
            configure_content(use_frame, width, height, scale)
        } else {
            (width, height)
        };
        let own = own.map(|o| csd::with_shadow(o, use_frame, scale));
        let (gw, gh) = own.map_or((gw, gh), |(ow, oh)| {
            crate::log!(
                "-showwindows: {w:#x} is restored for the first time since it opened maximised or fullscreen: its own size, {ow}x{oh}"
            );
            (i32::from(ow), i32::from(oh))
        });
        // The user is resizing the window: give the X client whole terminal
        // cells / its aspect, a smaller size than the compositor configured,
        // which xdg-shell allows in the `resizing` state. The final configure
        // of the resize (no longer `resizing`) keeps the snapped size
        // (`Shown::resizing`). A maximise, fullscreen or tiled size is the
        // compositor's and is not constrained.
        let snap = own.is_none() && !max && !full && st.tiles == 0 && (st.resizing || s.resizing);
        let (gw, gh) = if snap {
            // (the hints are of the size inside the X border)
            let border = 2 * i32::from(s.border);
            let inside = |(w, h): (i32, i32)| (w - border, h - border);
            let now = inside((i32::from(current.0), i32::from(current.1)));
            let dragged = c.dragged;
            let hints = self.normal_hints(w);
            let (nw, nh) = snap_resize(&hints, inside((gw, gh)), now, scale as i32, dragged);
            let (nw, nh) = (nw + border, nh + border);
            if (nw, nh) != (gw, gh) {
                crate::vlog!(
                    "-showwindows: {w:#x} resized by the user to {gw}x{gh}: snapped to {nw}x{nh} (WM_NORMAL_HINTS, {dragged:?})"
                );
            }
            (nw, nh)
        } else {
            (gw, gh)
        };
        crate::vlog!(
            "-showwindows: configure {w:#x}: geometry {width}x{height} -> content {gw}x{gh} (frame {:?}, max {max}/{full})",
            s.frame
        );
        // the configure size is the window geometry's, border included (0.1.2
        // set it as the size inside the border), and the client's own size is
        // the outer one too: always subtract the border once, through
        // `inner_size`, or a framed window comes out a border too large
        let (iw, ih) = winsync::inner_size(gw, gh, s.border);
        let outer = |v: u32| u16::try_from(v + 2 * u32::from(s.border)).unwrap_or(u16::MAX);
        let outer = (outer(iw), outer(ih));
        // X already has this size. The sizes compared are the X window's:
        // the configure's is its frame's, which has a title bar more and a
        // client's own shadow less, so that one can be X's size and still ask
        // for another (a maximise to it was dropped), and the S7 snap can land
        // on X's size. A ConfigureWindow of that size sends no ConfigureNotify
        // (the server returns before it), so a sync request sent before it
        // could never be answered: no resize, no request, and nothing held
        // for it (a held step that lands here sends nothing, `undeferred`).
        if outer == s.x_size() {
            crate::vlog!(
                "-showwindows: {w:#x} configure {gw}x{gh}: X has that size already, no resize"
            );
            return None;
        }
        let at = s.at;
        let first_frame = s.frames == 0 && matches!(s.role, Role::Toplevel(_));
        // (its client's answer to a new S goes around this frame, `csd`)
        if let Some(r) = self.windows.get_mut(&w).and_then(|s| s.rescaled.as_mut()) {
            r.sized = Some(outer);
        }
        // The user's resize drag of a window with a sync counter: the request
        // goes before the ConfigureWindow (mutter's move_resize, during its
        // own interactive resize only: no request for a maximise, tile or
        // restore). While one is unanswered the drag does not resize X again
        // (mutter's update_resize returns): the newest drag configure waits
        // for the frame callback of the commit of the answered frame, or the
        // 1 s timeout (`framesync_frame_done`, `framesync_tick`).
        if snap {
            if self
                .windows
                .get(&w)
                .is_some_and(|s| s.frame_sync.has_wait())
            {
                if let Some(s) = self.windows.get_mut(&w) {
                    s.deferred_resize = Some(*c);
                    s.ack.deferred();
                }
                crate::vlog!(
                    "-showwindows: {w:#x} drag resize {gw}x{gh} waits for the sync request's answered frame"
                );
                return None;
            }
            let now = (self.commit_clock)();
            if self.framesync_request(w, now).is_some()
                && let Some(s) = self.windows.get_mut(&w)
            {
                s.commit_hold.request(outer, now);
            }
        }
        let seq = self
            .x
            .configure_window(w, &ConfigureWindowAux::new().width(iw).height(ih))
            .ok()
            .map(|cookie| cookie.sequence_number());
        if let (Some(seq), Some(s)) = (seq, self.windows.get_mut(&w)) {
            s.resized = Some((outer, seq));
        }
        // the first configure gave the window its size (it opens maximised
        // or fullscreen): its first frame waits for the X window to have it.
        // The geometry's reply comes after the server did the configure, so
        // the ConfigureNotify (if the size changed) is in the event queue by
        // then
        if first_frame
            && let Ok(g) = self.x.get_geometry(w).map(|c| c.reply())
            && let Ok(g) = g
        {
            crate::vlog!(
                "-showwindows: {w:#x}'s first frame waits for its configured size ({}x{} now)",
                g.width,
                g.height
            );
            if let Some(s) = self.windows.get_mut(&w) {
                s.first_size = true;
            }
        }
        // the desktop's resize: its notification is not the client's (unless
        // a move of the client's waits to go out: then the notification
        // carries that move to the desktop, size and all)
        if synced
            && let Some(seq) = seq
            && let Some(sync) = self.sync.as_mut()
            && !sync.geo.pending(w)
        {
            // winsync keeps content coordinates: what X was just configured
            // to, not the window geometry
            let r = Rect::new(i32::from(at.0), i32::from(at.1), gw, gh);
            sync.geo.x_sent(w, r, seq);
        }
        seq
    }

    /// The states of one xdg_toplevel configure of shown toplevel `w`, after
    /// its size (`configure_size`).
    fn configure_states(
        &mut self,
        w: Window,
        st: TopStates,
        before_request: bool,
        qh: &QueueHandle<State>,
    ) {
        let TopStates {
            maximized,
            fullscreen,
            tiles,
            activated,
            resizing,
            suspended,
            constrained: _,
        } = st;
        // `suspended` is xdg-shell version 6: a compositor that bound us lower
        // cannot send it, and one that does is ignored as before.
        let suspended = suspended && self.wm_base.as_ref().is_some_and(|wm| wm.version() >= 6);
        let Some(wm_before) = self.windows.get(&w).map(|s| s.wm) else {
            return;
        };
        crate::vlog!(
            "-showwindows: {w:#x} configure states: maximized {maximized} fullscreen {fullscreen} tiles {tiles} activated {activated} resizing {resizing} suspended {suspended}"
        );
        if let Some(s) = self.windows.get_mut(&w) {
            // (a release as other compositors make it, or the focus lost
            // during the drag; mutter's own release: `resize_grab_over`)
            if s.resizing && !resizing {
                s.dragged = DraggedSide::default();
            }
            s.resizing = resizing;
            if s.suspended != suspended {
                if suspended {
                    s.suspended = true;
                    s.suspended_damage = 0;
                    crate::vlog!("-showwindows: {w:#x} suspended: its damage is held");
                } else {
                    s.suspended = false;
                    if s.suspended_damage > 0 {
                        // the accumulated damage is copied by the one commit
                        // the dirty pass below makes, so the first frame is
                        // current
                        s.dirty = true;
                    }
                    crate::vlog!(
                        "-showwindows: {w:#x} suspended: {} damage events held",
                        s.suspended_damage
                    );
                    s.suspended_damage = 0;
                }
            }
        }
        // every configure carries the desktop's focus afresh:
        // _NET_WM_STATE_FOCUSED follows it (winstate audit W14), and so does
        // the header's active state: it is staged with the content commit
        // that acks this configure (the header is a synchronized subsurface)
        if !activated {
            self.control_menu_closed(Some(w));
        }
        if let Some(s) = self.windows.get_mut(&w) {
            s.wm.focused = activated;
            if let Some(c) = s.chrome.as_mut()
                && c.state.active != activated
            {
                c.state.active = activated;
                c.dirty = true;
                c.shadow_dirty = true;
            }
        }
        // E10: the configure that carries a pre-map one-axis maximise's axis
        // ends its first frame's wait, whether or not X was resized for it
        // (a client already at the axis's size needs none)
        let axes_configured = self.windows.get_mut(&w).is_some_and(|s| {
            let carried = s.first_axes.is_some_and(|(axes, _)| carries_axes(axes, st));
            if carried {
                s.first_axes = None;
                crate::vlog!(
                    "-showwindows: {w:#x}'s maximise before its first frame: the compositor's configure carries it ({}x{} X)",
                    s.x_size().0,
                    s.x_size().1
                );
            }
            carried
        });
        // The deliberate unset before a presentation re-enters fullscreen
        // produces a `fullscreen false` configure; it is not the client
        // leaving its mode (the emulated-mode property is still there).
        if self.unset_to_present(w, fullscreen) {
            self.publish_state(w);
            return;
        }
        // While fullscreen the header is detached and the surface must be
        // the content itself: the X client fills the monitor, so its surface
        // origin is the monitor's origin.  A maximised window keeps its
        // header, as GNOME's own Xwayland keeps an X11 window's title bar
        // (measured on GNOME 50.1: frame = the work area, the client the
        // frame less the title bar): every edge is tiled, so no margin is
        // left in the surface and every corner is square.  Remember the
        // chrome's frame and go back to it on restore.
        let chrome_frame = self
            .windows
            .get(&w)
            .and_then(|s| s.chrome.as_ref().map(|c| c.frame))
            .unwrap_or(decor::FrameGeom::NONE);
        // (a window without a chrome keeps its frame: its client's shadow,
        // which only its `_GTK_FRAME_EXTENTS` changes, `csd_extents_changed`)
        let client_side = self
            .windows
            .get(&w)
            .filter(|s| s.chrome.is_none())
            .map(|s| s.frame);
        let want_frame = if let Some(f) = client_side {
            f
        } else if fullscreen {
            decor::FrameGeom::NONE
        } else if chrome_frame.is_framed() {
            // the tiled states drop the margin on the tiled edges and square
            // the corners that touch them (a native tiled window's frame); a
            // maximised window is tiled on every edge
            decor::FrameGeom::framed(
                chrome_frame.header,
                if maximized {
                    tiles | decor::TILE_ALL
                } else {
                    tiles
                },
            )
        } else {
            chrome_frame
        };
        // The sync keeps the desktop's rectangle in content coordinates.
        // A frame change (the header detached for fullscreen or re-attached
        // when it ends, the margins of the edges a maximise or a tile
        // squares) changes that conversion while the desktop surface stays
        // the same: re-express the rectangle in the new frame, or the first
        // `Changed` after a restore (still the old surface, now read through
        // the new frame) looks like a move and re-sends the old rectangle.
        let old_frame = self
            .windows
            .get(&w)
            .map_or(decor::FrameGeom::NONE, |s| s.frame);
        let old_desk = self.sync.as_ref().and_then(|s| s.geo.desk(w));
        let old_state = self
            .windows
            .get(&w)
            .map(|s| (s.maximized, s.fullscreen, s.tiles));
        let old_fullscreen = old_state.map(|(_, fullscreen, _)| fullscreen);
        let changed = self.windows.get_mut(&w).is_some_and(|s| {
            let c = (s.maximized, s.fullscreen, s.tiles) != (maximized, fullscreen, tiles);
            (s.maximized, s.fullscreen) = (maximized, fullscreen);
            s.tiles = tiles;
            // the shadow follows the state (tiles, maximised, fullscreen):
            // a configure that changes none of them keeps its shadow
            if let (true, Some(chrome)) = (c, s.chrome.as_mut()) {
                chrome.shadow_dirty = true;
            }
            if s.frame != want_frame {
                s.frame = want_frame;
                s.dirty = true;
            }
            c
        });
        if old_frame != want_frame
            && let (Some(desk), Some(sync)) = (old_desk, self.sync.as_mut())
        {
            let (vx, vy, vw, vh) = old_frame.window_rect(desk.x, desk.y, desk.w, desk.h);
            let (cx, cy, cw, ch) = want_frame.window_content_rect(vx, vy, vw, vh);
            sync.geo.reframe_desk(w, Rect::new(cx, cy, cw, ch));
        }
        // A size came (or a state before the first frame): its content
        // commits wait for X to have the size the configure asked for and for
        // the client to draw since (bounded, `commithold`). Without this the
        // next commit could carry the old X size in the new frame: a
        // rectangle neither the old nor the new one. A drag resize whose sync
        // request went keeps the request's hold instead (`CommitHold::hold`):
        // the counter's answer ends it.
        let resized = self.windows.get(&w).is_some_and(|s| s.resized.is_some());
        // E10: a pre-map one-axis window already at the axis's size, whose
        // client has drawn since its map: the configure that carries the
        // axis resizes nothing, so its first frame has nothing to wait for
        // (no damage comes, the client was not resized)
        let drawn = axes_configured
            && !resized
            && self.windows.get(&w).is_some_and(|s| s.commit_hold.drawn());
        // A state or frame change of a shown window that leaves X at its size
        // (no resize sent for this configure, none unanswered) asks the
        // client for nothing, so no damage comes for it: the content the
        // bridge holds is the window's, and the next commit lays it out in
        // the new frame (a direct retile's moved margin is cleared and the
        // whole buffer damaged, frame.rs). That commit carries the ack, and
        // mutter moves a Wayland toplevel only at the commit that acks its
        // configure (meta-window-wayland.c:597-598, 1566-1720), where on its
        // own Xwayland it moves an X11 window at once and freezes its commits
        // only for a resize (window-x11.c:1390-1417): so there is nothing to
        // wait for (v_retile). A hold already in force (a resize the client
        // has not drawn yet, a sync request's) is kept; a first frame still
        // waits as before.
        let keeps_size = !resized && self.windows.get(&w).is_some_and(|s| s.frames > 0);
        // v_firsthold (F3, the first-frame twin): before the first frame, a
        // configure that leaves X at its size and is in the state the client
        // asked for (at its map, or by a request of its own since) asks the
        // client for nothing either, so no draw comes for it: the draw the
        // client made since X has that size is its first frame
        // (`CommitHold::hold_first_drawn`). With a fresh mark that draw was
        // discarded and the first frame waited the whole FIRST_HOLD (a client
        // that draws on Expose only, opening maximised at the work area's or
        // fullscreen at the monitor's size; Wine restoring a window in the
        // flush of its map). A configure in a state the client did not ask
        // for (one the configure of the client's own later request corrects,
        // or the desktop's own choice) still waits for a draw after it.
        let settles_first = !resized
            && self
                .windows
                .get(&w)
                .is_some_and(|s| s.frames == 0 && s.asked == (maximized, fullscreen));
        if (changed || old_frame != want_frame || resized) && !drawn && !keeps_size {
            let now = (self.commit_clock)();
            if let Some(s) = self.windows.get_mut(&w) {
                if settles_first {
                    s.commit_hold.hold_first_drawn(s.x_size(), now);
                } else {
                    let first = s.frames == 0;
                    s.commit_hold.hold(s.x_size(), now, first);
                }
            }
        }
        // A maximise/restore (or fullscreen) transition: the compositor has
        // just configured X to its new rectangle, so for a moment the
        // desktop may still report the old state's surface. Do not follow
        // that as a move (it re-sent the maximised rectangle over an
        // unmaximise); settle until the desktop reports a new position.
        if old_state != Some((maximized, fullscreen, tiles)) {
            let expected = self.sync.as_ref().and_then(|s| s.geo.x_rect(w));
            if let (Some(expected), Some(sync)) = (expected, self.sync.as_mut()) {
                let restored = !maximized && !fullscreen;
                sync.geo
                    .settle(w, expected, restored, (self.commit_clock)());
            }
        }
        // the window manager's state follows the compositor's; each request
        // asked at map is answered by its own configure, and a configure sent
        // before the compositor read a fullscreen request does not undo it
        let owned = self.axes_owned(w);
        let refused = self.windows.get_mut(&w).map_or_else(Default::default, |s| {
            let refused = wmstate::configured(
                &mut s.wm,
                &mut s.answers,
                wmstate::Configure {
                    changed,
                    maximized,
                    fullscreen,
                    before_request,
                },
            );
            // E10: with the extension's `maximize-axes` the axes are the
            // bridge's requests' and the desktop's reports' (mutter's own
            // state), never a configure's, which can be
            // older than a report already taken (the main loop takes the
            // desktop's reports before the compositor's events, and a
            // maximise and a restore asked back to back are answered by a
            // maximised configure after the report that says restored), so
            // it can neither set nor clear an axis (verifier V1). (What the
            // property says follows the configures: `told`.) An axis
            // asked and not reported yet stays as asked. A maximise asked at
            // map that its own configure refused leaves the property, as
            // before (`wmstate::Answers`)
            if owned {
                let axes = if refused.maximize {
                    [s.wm.max_horz, s.wm.max_vert]
                } else {
                    [wm_before.max_horz, wm_before.max_vert]
                };
                [s.wm.max_horz, s.wm.max_vert] = s.axes.keep_asked(axes);
            }
            refused
        });
        if refused.maximize || refused.fullscreen {
            crate::log!(
                "-showwindows: {w:#x} asked before its map to be{}{}: the desktop did not carry it out",
                if refused.maximize { " maximised" } else { "" },
                match (refused.maximize, refused.fullscreen) {
                    (true, true) => " and fullscreen",
                    (false, true) => " fullscreen",
                    _ => "",
                }
            );
        }
        self.publish_state(w);
        if old_fullscreen != Some(fullscreen) {
            // a fullscreen window loses move, resize and maximise, and gets
            // them back when it leaves fullscreen (measured on GNOME 50.1);
            // entering it keeps its hidden header off
            if fullscreen {
                self.publish_allowed_actions(w);
            } else {
                self.refresh_actions(w);
            }
        }
        if changed {
            crate::log!(
                "-showwindows: {w:#x} is {}{}",
                if maximized {
                    "maximised"
                } else {
                    "not maximised"
                },
                if fullscreen { ", fullscreen" } else { "" }
            );
            self.publish_frame_extents(w);
            self.update_header(w);
            // the frame came or went: its popups' parent surface changed
            self.keep_popups_on(w, qh);
        }
    }

    /// Apply a popup configure before any later pointer event in this batch.
    fn place_popup(&mut self, w: Window, px: i32, py: i32) {
        // where the compositor put it on the parent's surface: the
        // configure is relative to the parent's window geometry
        let geometry = self
            .windows
            .get(&w)
            .and_then(|s| match s.role {
                Role::Popup { parent, .. } => self.windows.get(&parent),
                _ => None,
            })
            .map(|p| geometry_origin(p.window_geometry));
        if let (
            Some((gx, gy)),
            Some(Shown {
                role: Role::Popup { at, .. },
                ..
            }),
        ) = (geometry, self.windows.get_mut(&w))
        {
            *at = (gx + px, gy + py);
        }
        if let Some(s) = self.windows.get(&w)
            && let Role::Popup { parent, .. } = s.role
            && let Ok(origin) = self.shown_origin(parent)
        {
            let p = self.windows.get(&parent);
            let frame = p.map_or(decor::FrameGeom::NONE, |s| s.frame);
            // xdg_popup.configure is relative to the parent's *logical*
            // window geometry, the X window to its content: convert the
            // configure point to X once through Space, then subtract the
            // parent's content origin, measured from the parent's geometry
            // origin (`frame_geometry`: the left and top margins):
            // `(0, header)` for a normally framed parent, zero while
            // maximised/fullscreen.  (It was the popup's own geometry origin,
            // the popup's surface origin: a framed parent's popup went the
            // left margin too far left in X.)
            let scale = i32::try_from(self.scale()).unwrap_or(1).max(1);
            let (fx, fy) = frame.content_origin();
            let (gx, gy) = geometry_origin(p.and_then(|p| p.window_geometry));
            let (ox, oy) = ((fx - gx) * scale, (fy - gy) * scale);
            let (nx, ny) = popup_position(origin, (px * scale - ox, py * scale - oy));
            if (nx, ny) != (i32::from(s.x), i32::from(s.y)) {
                crate::vlog!(
                    "-showwindows: popup {w:#x} placed at {nx},{ny}, not {},{}",
                    s.x,
                    s.y
                );
                let _ = self
                    .x
                    .configure_window(w, &ConfigureWindowAux::new().x(nx).y(ny));
                if let Some(s) = self.windows.get_mut(&w) {
                    (s.x, s.y) = (nx as i16, ny as i16);
                    // the compositor's placement is not the client moving
                    // the X window: its ConfigureNotify must not reposition
                    s.at = (nx as i16, ny as i16);
                }
            }
        }
    }

    /// The compositor answered a `xdg_popup.reposition` (xdg-shell v3): the
    /// following `xdg_popup.configure` is placed by `place_popup`.
    fn popup_repositioned(&mut self, w: Window, token: u32) {
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if s.reposition_token == Some(token) {
            s.reposition_token = None;
        } else {
            crate::vlog!(
                "-showwindows: popup {w:#x}: repositioned token {token} does not match the request"
            );
        }
    }

    /// The frame's header/margin in X pixels (see [`frame_x`]).
    fn frame_x(&self, frame: decor::FrameGeom) -> decor::FrameGeom {
        frame_x(frame, self.scale())
    }

    /// The framed surface box in X pixels (see [`surface_x`]).
    fn surface_x(&self, frame: decor::FrameGeom, content: (u16, u16)) -> (u16, u16) {
        surface_x(frame, content, self.scale())
    }

    /// The logical (desktop) size of an X-pixel surface under S: what the
    /// viewport destination is set to.
    fn logical_size(&self, w: i32, h: i32) -> (i32, i32) {
        logical_x(w, h, self.scale())
    }

    /// The first frames that waited for their X window's configured size
    /// (`Shown::first_size`) go now: the X events queued before the
    /// geometry replies are worked, so each window's size is the server's.
    /// Every turn of the main loop, before its poll timeout is taken: no
    /// window waits for its first size at a poll (`commit_timeout_ms` needs
    /// no skip for that wait, `behind_a_wait`).
    fn first_frames_sized(&mut self) {
        let waited: Vec<Window> = self
            .windows
            .iter_mut()
            .filter_map(|(w, s)| std::mem::take(&mut s.first_size).then_some(*w))
            .collect();
        for w in waited {
            if let Some(s) = self.windows.get(&w) {
                crate::vlog!(
                    "-showwindows: {w:#x}'s first frame at its configured size, {}x{}",
                    s.width,
                    s.height
                );
            }
            self.paint(w);
        }
    }

    /// Copies the window's current contents into a free buffer and commits
    /// it, if it changed, the surface is configured and a buffer is free.
    fn paint(&mut self, w: Window) {
        if let Err(e) = self.try_paint(w) {
            crate::vlog!("-showwindows: can't paint {w:#x}: {e}");
        }
        // a queued sync frame no commit could carry (`framesync`)
        if self
            .windows
            .get(&w)
            .is_some_and(|s| s.frame_sync.unassigned())
        {
            self.framesync_unshown(w);
        }
    }

    /// How the emulated mode presents: the compositor's scaling when it can
    /// (wl_subcompositor + wp_viewporter), else the CPU composition. The
    /// environment selects a variant for measurement:
    /// `XWLBRIDGE_GAME_PRESENT=cpu|gpu|gpu-sync|gpu-async`.
    fn present_kind(&self) -> Option<(bool, bool)> {
        let want = std::env::var("XWLBRIDGE_GAME_PRESENT").unwrap_or_default();
        let gpu = match want.as_str() {
            // the default: the CPU composition is the only path measured
            // correct on every compositor (headless and real gnome-shell,
            // one and two heads); the compositor path is for measurement
            "" | "cpu" => return Some((false, false)),
            "gpu-sync" => true,
            "gpu-async" | "gpu" => false,
            _ => return Some((false, false)),
        };
        if self.subcompositor.is_some() && self.viewporter.is_some() {
            Some((true, gpu))
        } else if want.starts_with("gpu") {
            None
        } else {
            Some((false, false))
        }
    }

    /// The compositor's output whose logical origin is `(x, y)` (or, failing
    /// an exact match, the one containing the point): the monitor a fullscreen
    /// window belongs on.
    fn output_at(&self, x: i32, y: i32) -> Option<&wl_output::WlOutput> {
        let exact = self
            .outputs
            .iter()
            .find(|o| o.proxy.is_some() && o.x == x && o.y == y);
        let containing = || {
            self.outputs.iter().find(|o| {
                o.proxy.is_some()
                    && o.x <= x
                    && x < o.x + o.w.max(1)
                    && o.y <= y
                    && y < o.y + o.h.max(1)
            })
        };
        exact.or_else(containing).and_then(|o| o.proxy.as_ref())
    }

    /// The emulated mode the agent set on `w`: monitor x, y, w, h and the
    /// client's mode w, h.
    fn emulated_mode_of(&self, w: Window) -> Option<(i32, i32, i32, i32, i32, i32)> {
        let r = self
            .x
            .get_property(false, w, self.atoms.emulated_mode, AtomEnum::CARDINAL, 0, 6)
            .ok()?
            .reply()
            .ok()?;
        let v: Vec<u32> = r.value32()?.collect();
        if v.len() < 6 {
            return None;
        }
        Some((
            v[0] as i32,
            v[1] as i32,
            v[2] as i32,
            v[3] as i32,
            v[4] as i32,
            v[5] as i32,
        ))
    }

    /// The monitor-sized buffers for the parent surface: two frames of black
    /// (the letterbox), composed into on the CPU.
    fn present_parent(
        &self,
        w: Window,
        width: i32,
        height: i32,
    ) -> Result<(OwnedFd, wl_shm_pool::WlShmPool, [wl_buffer::WlBuffer; 2]), AnyError> {
        let (mw, mh) = (width.max(1) as u16, height.max(1) as u16);
        let frame = frame_bytes(mw, mh).ok_or("the monitor is too big to show")?;
        let fd = memfd(frame * 2)?;
        let shm = self.shm.clone().expect("checked at start");
        let pool = shm.create_pool(fd.as_fd(), (frame * 2) as i32, &self.qh, ());
        let buffers = std::array::from_fn(|i| {
            pool.create_buffer(
                (frame * i) as i32,
                i32::from(mw),
                i32::from(mh),
                i32::from(mw) * 4,
                wl_shm::Format::Xrgb8888,
                &self.qh,
                (w, 2 + i),
            )
        });
        Ok((fd, pool, buffers))
    }

    /// Turns the emulated-mode view on, off, or updates it for `w`'s current
    /// X size. The game's pixels go either to the compositor on a subsurface
    /// scaled by wp_viewporter (the preferred GPU path) or, as the measured
    /// fallback, into a monitor-sized CPU-composed buffer with the aspect kept
    /// (nearest-neighbour; the bars are black).
    fn refresh_presentation(&mut self, w: Window, qh: &QueueHandle<State>) {
        let Some((mx, my, mw, mh, mode_w, mode_h)) = self.emulated_mode_of(w) else {
            if self.windows.get(&w).is_some_and(|s| s.present.is_some()) {
                crate::vlog!("-showwindows: {w:#x} left its emulated mode");
            }
            self.drop_present(w);
            if let Some(s) = self.windows.get_mut(&w) {
                s.dirty = true;
            }
            self.paint(w);
            return;
        };
        if mw <= 0 || mh <= 0 {
            return;
        }
        // the emulated mode and the monitor are X pixels; wl_output's
        // positions and all Wayland destinations are logical (X / S)
        let scale = i32::try_from(self.scale()).unwrap_or(1).max(1);
        let monitor = (mw, mh);
        // The game's pixels are its mode (X pixels); at 2x the fullscreen
        // configure may have made the X window the monitor's size, which
        // would present the game at 1:1 instead of letterboxing its aspect.
        let game = (mode_w.max(1), mode_h.max(1));
        let (dw, dh) = letterbox(game, monitor);
        let offset = ((mw - dw) / 2, (mh - dh) / 2);
        if let Some(p) = self
            .windows
            .get_mut(&w)
            .and_then(|s| s.present.as_mut())
            .filter(|p| p.monitor == monitor && p.game == game)
        {
            p.dest = (dw, dh);
            p.offset = offset;
            return;
        }
        // the emulated mode's X window is its own mode size on its monitor,
        // not the fullscreen monitor: the game draws in mode pixels and the
        // presentation scales them
        if let Some(s) = self.windows.get(&w)
            && (i32::from(s.width), i32::from(s.height)) != game
        {
            let _ = self.x.configure_window(
                w,
                &ConfigureWindowAux::new()
                    .x(mx)
                    .y(my)
                    .width(game.0 as u32)
                    .height(game.1 as u32),
            );
        }
        self.drop_present(w);
        let (gpu, sync) = self.present_kind().unwrap_or((false, false));
        let Ok((fd, pool, buffers)) = self.present_parent(w, mw, mh) else {
            crate::warning!("-showwindows: can't allocate the letterbox buffer");
            return;
        };
        // set before the window borrow below; only used when a toplevel is
        // actually re-entered
        if !gpu && self.synced() {
            self.present_entering = Some((w, Instant::now()));
        }
        let Some(s) = self.windows.get(&w) else {
            for b in &buffers {
                b.destroy();
            }
            pool.destroy();
            return;
        };
        let toplevel = match &s.role {
            Role::Toplevel(t) => Some(t.clone()),
            _ => None,
        };
        let output = self.output_at(mx / scale, my / scale).cloned();
        // On a real gnome-shell with the window-sync extension (the VM), a
        // fullscreen game keeps the content size it had when it went
        // fullscreen: measured on two heads, the 1024x768 game sat at its old
        // centred position (128,16). Leave fullscreen, commit the
        // monitor-sized parent, then enter it again on this output. Headless
        // mutter (the container tier) has no extension and composites the
        // plain fullscreen surface correctly: keep round 1's path there.
        // The unset's `fullscreen false` configure is ignored by the states
        // handler below, or on re-entry it ended the emulation right after it
        // began.
        let window_synced = self.synced();
        if let Some(t) = &toplevel
            && !gpu
            && window_synced
        {
            t.unset_fullscreen();
        }
        let parent = s.surface.clone();
        // the parent becomes the monitor, and so does its window geometry,
        // with the commit of the monitor-sized buffer below (`attach_parent`)
        let size = surface_logical(s.viewport.is_some(), mw, mh, scale as u32);
        let mut geometry = s.window_geometry;
        let shown = Parent {
            surface: &s.surface,
            xdg: &s.xdg_surface,
            viewport: s.viewport.as_ref(),
            role: &s.role,
        };
        let kind = if gpu {
            let Some(compositor) = self.compositor.as_ref() else {
                return;
            };
            let Some(subcompositor) = self.subcompositor.as_ref() else {
                return;
            };
            let child = self.surfaces.create(compositor, qh, w);
            let subsurface = subcompositor.get_subsurface(&child, &parent, qh, ());
            if sync {
                subsurface.set_sync();
            } else {
                subsurface.set_desync();
            }
            subsurface.set_position(offset.0 / scale, offset.1 / scale);
            let viewport = self
                .viewporter
                .as_ref()
                .map(|v| v.get_viewport(&child, qh, ()));
            if let Some(v) = &viewport {
                let (ldw, ldh) = logical_x(dw, dh, scale as u32);
                v.set_source(0.0, 0.0, f64::from(game.0), f64::from(game.1));
                v.set_destination(ldw, ldh);
            }
            // the parent is the monitor: one black frame, then the child
            // carries every game frame; the parent's viewport destination is
            // the logical monitor size.
            attach_parent(
                &shown,
                &mut geometry,
                &buffers[0],
                size,
                (0, 0, size.0, size.1),
            );
            parent.damage_buffer(0, 0, mw, mh);
            parent.commit();
            child.commit();
            PresentKind::Gpu {
                fd,
                pool,
                buffers,
                child,
                subsurface,
                viewport,
                sync,
            }
        } else {
            attach_parent(
                &shown,
                &mut geometry,
                &buffers[0],
                size,
                (0, 0, size.0, size.1),
            );
            parent.damage_buffer(0, 0, mw, mh);
            parent.commit();
            PresentKind::Cpu {
                fd,
                pool,
                buffers,
                busy: [true, false], // buffer 0 is attached now
                out: vec![0u8; (mw as usize) * (mh as usize) * 4],
                frame: (mw as usize) * (mh as usize) * 4,
            }
        };
        if let Some(t) = &toplevel
            && let Some(o) = output.as_ref()
        {
            if !gpu && window_synced {
                t.set_fullscreen(Some(o));
            }
            crate::log!("-showwindows: {w:#x} fullscreen on the output at {mx},{my}");
        }
        crate::log!(
            "-showwindows: {w:#x} shown on its emulated mode: game {}x{} in {mw}x{mh} at {dw}x{dh}+{}+{} ({})",
            game.0,
            game.1,
            offset.0,
            offset.1,
            if gpu {
                if sync {
                    "compositor scaling, sync subsurface"
                } else {
                    "compositor scaling, desync subsurface"
                }
            } else {
                "CPU composition"
            }
        );
        if let Some(s) = self.windows.get_mut(&w) {
            // the fullscreen parent's window geometry is the logical monitor,
            // sent with its first buffer above; the viewport destination
            // carries the X-pixel buffer.
            s.window_geometry = geometry;
            s.present = Some(Present {
                monitor,
                origin: (mx, my),
                game,
                dest: (dw, dh),
                offset,
                painted: false,
                enter_ns: monotonic_ns().unwrap_or(0),
                cpu_ns: 0,
                comp_frames: 0,
                kind,
            });
            s.dirty = true;
        }
        self.paint(w);
    }

    /// Removes the emulated-mode view (leave case or a window going away).
    fn drop_present(&mut self, w: Window) {
        if let Some(p) = self.windows.get_mut(&w).and_then(|s| s.present.take()) {
            destroy_present(p);
        }
    }

    fn close_window(&mut self, w: Window, time: Option<u32>) {
        if w == self.root {
            crate::log!(
                "-showscreen: the desktop closed the screen window; it stays up while the bridge runs"
            );
            return;
        }
        if self.protocols(w).contains(&self.atoms.wm_delete_window) {
            // P2: the action's X time as mutter's (0 when a pager's
            // _NET_CLOSE_WINDOW names none or from the header's button, as
            // mutter's frames client: then no ping); a close the compositor
            // asked for takes the input's X time (`close_time`), never 0
            let t = time.unwrap_or_else(|| self.close_time());
            crate::log!("-showwindows: closing {w:#x} (WM_DELETE_WINDOW, time {t})");
            let ev = ClientMessageEvent::new(
                32,
                w,
                self.atoms.wm_protocols,
                [self.atoms.wm_delete_window, t, 0, 0, 0],
            );
            let _ = self.x.send_event(false, w, EventMask::NO_EVENT, ev);
            self.ping_on_close(w, t);
        } else {
            crate::log!(
                "-showwindows: closing {w:#x} (no WM_DELETE_WINDOW: disconnecting its client)"
            );
            let _ = self.x.kill_client(w);
        }
    }

    /// `w`'s title as mutter would show it ([`read_title`]).
    fn title(&self, w: Window) -> String {
        read_title(&self.x, self.atoms.titles(), w, text::local_hostname())
    }

    /// Where a hidden entry for an unmatched X app goes: the top level of
    /// `$XDG_DATA_HOME/applications` (the default `~/.local/share`), as
    /// `xwlbridge-<name>.desktop`. Tests may point
    /// [`State::desktop_files_dir`] at a temporary applications directory.
    fn generated_applications_dir(&self) -> Option<PathBuf> {
        Some(self.generated_data_home()?.join("applications"))
    }

    /// Where generated entries and their icons live: `$XDG_DATA_HOME` (default
    /// `~/.local/share`). With a test's [`State::desktop_files_dir`] the data
    /// home is its parent (`<data>/applications`).
    fn generated_data_home(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.desktop_files_dir {
            return dir.parent().map(|p| p.to_path_buf());
        }
        std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|s| !s.is_empty())
                    .map(|h| PathBuf::from(h).join(".local/share"))
            })
    }

    /// `_NET_WM_ICON`'s words, when the window has the property (at most
    /// [`identity::ICON_PROPERTY_WORDS`] of them).
    fn read_net_wm_icon(&self, w: Window) -> Option<Vec<u32>> {
        let reply = self
            .x
            .get_property(
                false,
                w,
                self.atoms.net_wm_icon,
                AtomEnum::CARDINAL,
                0,
                identity::ICON_PROPERTY_WORDS as u32,
            )
            .ok()?
            .reply()
            .ok()?;
        if reply.format != 32 || reply.type_ != u32::from(AtomEnum::CARDINAL) {
            return None;
        }
        let words: Vec<u32> = reply.value32()?.collect();
        (!words.is_empty()).then_some(words)
    }

    /// The icon of `w`, or of its client leader when `w` has none, as the
    /// image closest to 256 px.
    fn window_icon(&self, w: Window) -> Option<identity::NetWmIcon> {
        let words = self
            .read_net_wm_icon(w)
            .or_else(|| self.client_leader(w).and_then(|l| self.read_net_wm_icon(l)))?;
        let icons = identity::parse_net_wm_icon(&words);
        identity::pick_net_wm_icon(&icons).cloned()
    }

    /// What the entry's icon is to be for the window's current `_NET_WM_ICON`:
    /// the file it has (an icon is read at most once a minute per entry), or a
    /// PNG for the writer to write (a changed picture is a new file and the old
    /// one goes: `entryio::Job::run`). The window's property is read here, the
    /// file is written there.
    fn generated_icon_plan(&mut self, w: Window, name: &str) -> entryio::IconPlan {
        let now = Instant::now();
        if let Some(state) = self.desktop_icons.get(name)
            && state.kept_until().is_some_and(|until| now < until)
        {
            return entryio::IconPlan::Keep(state.path.clone());
        }
        let old = self.desktop_icons.get(name).and_then(|s| s.path.clone());
        let Some(data_home) = self.generated_data_home() else {
            return entryio::IconPlan::Keep(old);
        };
        let icon = self.window_icon(w).map(|icon| {
            let hash = icon.hash();
            (icon, hash)
        });
        if let Some((_, hash)) = &icon
            && let Some(state) = self.desktop_icons.get_mut(name)
            && state.hash == Some(*hash)
        {
            state.checked = now;
            return entryio::IconPlan::Keep(state.path.clone());
        }
        entryio::IconPlan::Write(entryio::IconWrite {
            data_home,
            icon,
            old,
        })
    }

    /// `_NET_WM_ICON` changed on `w`: refresh the generated entry of the app
    /// it belongs to (the shown window with this client leader for a leader's
    /// property), at most once a minute by [`State::generated_icon`].
    fn refresh_generated_icon(&mut self, w: Window) {
        if !self.desktop_files || self.screen_mode() || w == self.root {
            return;
        }
        let (instance, class) = self.wm_class(w);
        let app_id = identity::app_id(self.desktop_index(), &instance, &class);
        if app_id.is_empty() || app_id == SCREEN_APP_ID {
            return;
        }
        let Some(dir) = self.generated_applications_dir() else {
            return;
        };
        let Some(path) = identity::generated_path(&dir, &app_id) else {
            return;
        };
        // its entry is being written: the picture is read again once it has
        // landed (`entry_writes_done`), not lost
        if self.entry_io.busy_with(&app_id) {
            self.entry_refresh.insert(app_id, w);
            return;
        }
        // only an app the bridge already wrote an entry for: an installed
        // entry's app needs no generated icon
        let generated = std::fs::read(&path)
            .is_ok_and(|contents| identity::is_generated(&String::from_utf8_lossy(&contents)));
        if !generated {
            return;
        }
        // the icon it has stays for its minute: this one is read after that
        if let Some(until) = identity::generated_file_name(&app_id)
            .and_then(|name| self.desktop_icons.get(&name)?.kept_until())
            && Instant::now() < until
        {
            self.icon_rechecks.insert(app_id, (w, until));
            return;
        }
        self.icon_rechecks.remove(&app_id);
        self.queue_generated_desktop(w, &app_id, &class);
    }

    /// Reads the icons that changed within the last one's minute, now that it
    /// is over: each app's once, as it is now.
    fn icon_rechecks_due(&mut self) {
        if self.icon_rechecks.is_empty() {
            return;
        }
        let now = Instant::now();
        let due: Vec<Window> = self
            .icon_rechecks
            .extract_if(|_, (_, until)| *until <= now)
            .map(|(_, (w, _))| w)
            .collect();
        for w in due {
            // (a window that went meanwhile has no icon to read)
            if self.is_toplevel(w) {
                self.refresh_generated_icon(w);
            }
        }
    }

    /// How long the main loop may sleep before one of them is due.
    fn icon_recheck_timeout_ms(&self) -> Option<i32> {
        let next = self.icon_rechecks.values().map(|(_, until)| *until).min()?;
        Some(
            next.saturating_duration_since(Instant::now())
                .as_micros()
                .div_ceil(1000)
                .min(1000) as i32,
        )
    }

    /// The first `/proc/<pid>/cmdline` field of `w`'s X client, through
    /// X-Resource (None for a remote client or no cmdline).
    fn client_argv0(&self, w: Window) -> Option<String> {
        let client = self
            .windows
            .get(&w)
            .map_or_else(|| self.client_of(w), |s| s.client);
        let pid = crate::xvfb::attrib::client_pid(&self.x, client)?;
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let first = cmdline.split(|&b| b == 0).next()?;
        (!first.is_empty()).then(|| String::from_utf8_lossy(first).into_owned())
    }

    /// What writing (or refreshing) the hidden `.desktop` entry of `app_id`
    /// takes from the live window `w`: the entry's path and its text's parts,
    /// the app's argv0 (X-Resource) and its icon (`generated_icon_plan`).
    /// None when nothing is to be tried (no entries for this bridge or
    /// screen, no app id, no data directory).
    fn generated_job(&mut self, w: Window, app_id: &str, class: &str) -> Option<entryio::Job> {
        if !self.desktop_files || self.screen_mode() || w == self.root || app_id.is_empty() {
            return None;
        }
        if app_id == SCREEN_APP_ID {
            return None;
        }
        let name = identity::generated_file_name(app_id)?;
        let Some(dir) = self.generated_applications_dir() else {
            crate::vlog!("-showwindows: no data directory for a desktop entry of {app_id:?}");
            return None;
        };
        let path = identity::generated_path(&dir, app_id)?;
        let exec_bin = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "xwlbridge".to_owned());
        let argv0 = self.client_argv0(w);
        let shown_name = if class.is_empty() { app_id } else { class }.to_owned();
        let icon = self.generated_icon_plan(w, &name);
        Some(entryio::Job {
            window: w,
            app_id: app_id.to_owned(),
            name,
            path,
            shown_name,
            exec_bin,
            argv0,
            icon,
        })
    }

    /// Writes (or refreshes) the hidden `.desktop` entry that makes an X app
    /// no installed entry matches its own app in GNOME Shell: the job goes to
    /// the writer thread (`entryio`), which writes the icon and the entry
    /// while the reverse thread goes on; what follows the file is done when
    /// its answer is worked (`entry_landed`). A file without the generated
    /// marker is never changed.
    fn queue_generated_desktop(&mut self, w: Window, app_id: &str, class: &str) {
        if let Some(job) = self.generated_job(w, app_id, class) {
            self.entry_io.submit(job);
        }
    }

    /// [`State::queue_generated_desktop`] for a caller that needs what was
    /// done to the file at once (the V36 early write, whose provisional entry
    /// records it): the write is inline, after the writes in flight landed
    /// (the same file, in order). Returns what was done to the file (none when
    /// nothing was tried).
    fn ensure_generated_desktop(
        &mut self,
        w: Window,
        app_id: &str,
        class: &str,
    ) -> Option<GeneratedWrite> {
        let job = self.generated_job(w, app_id, class)?;
        self.entry_writes_settle();
        self.entry_landed(job.run())
    }

    /// What follows a generated entry's write, when the file is on disk: the
    /// icon's state, and after a write the index is rebuilt and the app id is
    /// sent again after 1 s and 3 s, when the shell has rescanned its
    /// application directories. Without the window extension's `apps-changed`
    /// feature it is sent once more after 8 s (the measured ~5 s reload plus
    /// margin). Returns what was done to the file.
    fn entry_landed(&mut self, done: entryio::Done) -> Option<GeneratedWrite> {
        let entryio::Done {
            window: w,
            app_id,
            name,
            path,
            contents,
            outcome,
            icon,
        } = done;
        if let Some(icon) = icon {
            self.desktop_icons.insert(
                name,
                DesktopIcon {
                    hash: icon.hash,
                    path: icon.path,
                    checked: Instant::now(),
                },
            );
        }
        match &outcome {
            Ok(identity::WriteOutcome::Created | identity::WriteOutcome::Rewritten) => {
                self.generated_writes += 1;
                crate::log!(
                    "-showwindows: wrote {} so {app_id:?} is its own app on the desktop",
                    path.display()
                );
                // the next resolve must see the new entry
                self.desktop_index = None;
                self.desktop_index_checked = None;
                let now = Instant::now();
                self.desktop_resends
                    .push((w, app_id.clone(), now + Duration::from_secs(1)));
                self.desktop_resends
                    .push((w, app_id.clone(), now + Duration::from_secs(3)));
                if !self.sync.as_ref().is_some_and(|s| s.has("apps-changed")) {
                    self.desktop_resends
                        .push((w, app_id.clone(), now + Duration::from_secs(8)));
                }
            }
            Ok(identity::WriteOutcome::Unchanged) => {}
            Ok(identity::WriteOutcome::NotOurs) => {
                if self.desktop_files_not_ours.insert(path.clone()) {
                    crate::vlog!(
                        "-showwindows: {} exists without the generated marker: left alone",
                        path.display()
                    );
                }
            }
            Err(e) => crate::warning!(
                "-showwindows: can't write the desktop entry {}: {e}",
                path.display()
            ),
        }
        Some(GeneratedWrite {
            outcome: outcome.ok()?,
            path,
            contents,
        })
    }

    /// Sends the app id again after the shell rescanned its application
    /// directories (`AppsChanged`): for every shown toplevel whose app id is
    /// a generated entry's, and for one that matched no installed app when it
    /// was mapped. GNOME's `WindowTracker` keeps a fallback app (another
    /// generated entry with the same `Exec`) until the id is sent again, and
    /// the 1 s/3 s resends end before the new entry is loaded (~5 s).
    fn desktop_rematch(&mut self) {
        if !self.desktop_files || self.screen_mode() {
            return;
        }
        let Some(dir) = self.generated_applications_dir() else {
            return;
        };
        let mut resend = Vec::new();
        for (w, s) in &self.windows {
            if s.app_id.is_empty()
                || s.app_id == SCREEN_APP_ID
                || !matches!(s.role, Role::Toplevel(_))
            {
                continue;
            }
            let generated = identity::generated_path(&dir, &s.app_id).is_some_and(|path| {
                std::fs::read(&path).is_ok_and(|contents| {
                    identity::is_generated(&String::from_utf8_lossy(&contents))
                })
            });
            if s.app_matched && !generated {
                continue;
            }
            resend.push((*w, s.app_id.clone()));
        }
        crate::vlog!(
            "-showwindows: AppsChanged: the shell reloaded its applications; app ids sent again for {} window(s)",
            resend.len()
        );
        for (w, app_id) in resend {
            if let Some(s) = self.windows.get(&w)
                && s.app_id == app_id
                && let Role::Toplevel(t) = &s.role
            {
                send_app_id(t, &app_id);
            }
        }
    }

    /// Sends the app id again for the windows whose 1 s, 3 s or 8 s deadline
    /// has passed (only while they are still shown with that id).
    fn desktop_resends_due(&mut self) {
        if self.desktop_resends.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut due = Vec::new();
        self.desktop_resends.retain(|(w, app_id, at)| {
            if *at <= now {
                due.push((*w, app_id.clone()));
                false
            } else {
                true
            }
        });
        for (w, app_id) in due {
            if let Some(s) = self.windows.get(&w)
                && s.app_id == app_id
                && let Role::Toplevel(t) = &s.role
            {
                send_app_id(t, &app_id);
            }
        }
    }

    /// How long the main loop may sleep before an app id resend is due.
    fn desktop_resend_timeout_ms(&self) -> Option<i32> {
        let now = Instant::now();
        let next = self.desktop_resends.iter().map(|(_, _, at)| *at).min()?;
        Some(
            next.saturating_duration_since(now)
                .as_micros()
                .div_ceil(1000)
                .min(1000) as i32,
        )
    }

    /// The installed applications' identity index, built at the first
    /// toplevel map and rebuilt when a scanned directory may have changed (at
    /// most once every two seconds).
    fn desktop_index(&mut self) -> &identity::DesktopIndex {
        const REBUILD: Duration = Duration::from_secs(2);
        let now = Instant::now();
        let due = self
            .desktop_index_checked
            .is_none_or(|at| now.duration_since(at) >= REBUILD);
        if due {
            if self
                .desktop_index
                .as_ref()
                .is_none_or(identity::DesktopIndex::is_stale)
            {
                self.desktop_index = Some(match &self.desktop_files_dir {
                    // a test's applications directory is the only one
                    Some(dir) => identity::DesktopIndex::new(
                        vec![dir.clone()],
                        vec!["GNOME".to_owned()],
                        Vec::new(),
                    ),
                    None => identity::DesktopIndex::from_env(),
                });
            }
            self.desktop_index_checked = Some(now);
        }
        self.desktop_index
            .as_ref()
            .expect("the index is built when it is missing")
    }

    /// `w`'s `WM_CLASS` as GNOME reads it (instance and class).
    fn wm_class(&self, w: Window) -> (String, String) {
        let wm = grabs::read_wm_class(&self.x, w);
        (wm.res_name, wm.res_class)
    }

    /// `w`'s GApplication identity, in `set_dbus_properties`' order.
    fn gtk_properties(&self, w: Window) -> gtkshell::Properties {
        let a = &self.atoms;
        gtkshell::Properties::new(gtkshell::properties(
            &self.x,
            w,
            [
                a.gtk_application_id,
                a.gtk_app_menu_object_path,
                a.gtk_menubar_object_path,
                a.gtk_window_object_path,
                a.gtk_application_object_path,
                a.gtk_unique_bus_name,
            ],
            a.utf8_string,
        ))
    }

    /// Sends `w`'s GApplication identity through gtk_shell1, making its
    /// `gtk_surface1` the first time any of the six properties is set, and
    /// again only when the values differ from the ones last sent. Popups and
    /// `-showscreen`'s canvas have no gtk_surface1.
    fn gtk_sync(&mut self, w: Window, qh: &QueueHandle<State>) {
        let Some(shell) = self.gtk_shell.clone() else {
            return;
        };
        let props = self.gtk_properties(w);
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if !matches!(s.role, Role::Toplevel(_)) {
            return;
        }
        if s.gtk_surface.is_none() {
            if props.is_empty() {
                return;
            }
            // mutter refuses a second gtk_surface1 for one wl_surface
            s.gtk_surface = Some(shell.get_gtk_surface(&s.surface, qh, ()));
        }
        if s.gtk_props != props {
            if let Some(g) = &s.gtk_surface {
                props.send(g);
            }
            s.gtk_props = props;
        }
    }

    fn transient_for(&self, w: Window) -> Option<Window> {
        self.x
            .get_property(false, w, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
            .filter(|&p| p != 0)
    }

    /// `w`'s `WM_CLIENT_LEADER`, when it has one other than itself.
    fn client_leader(&self, w: Window) -> Option<Window> {
        self.x
            .get_property(
                false,
                w,
                self.atoms.wm_client_leader,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
            .filter(|&leader| leader != 0 && leader != w)
    }

    /// `w`'s `_NET_STARTUP_ID` (UTF8_STRING or STRING), validated whole
    /// ([`activation::startup_id`]). A property longer than what was read is
    /// ignored, never cut.
    fn startup_id_property(&self, w: Window) -> Option<String> {
        let r = self
            .x
            .get_property(
                false,
                w,
                self.atoms.net_startup_id,
                AtomEnum::ANY,
                0,
                text::TITLE_LONGS,
            )
            .ok()?
            .reply()
            .ok()?;
        if r.format != 8
            || (r.type_ != self.atoms.utf8_string && r.type_ != u32::from(AtomEnum::STRING))
            || r.bytes_after > 0
        {
            return None;
        }
        activation::startup_id(&r.value).map(str::to_owned)
    }

    /// The startup id for shown toplevel `w`: its own, else its client
    /// leader's (GTK 3 writes it there too).
    fn startup_id_for(&self, w: Window) -> Option<String> {
        self.startup_id_property(w).or_else(|| {
            let leader = self.windows.get(&w)?.client_leader?;
            self.startup_id_property(leader)
        })
    }

    /// Root coordinates of surface-local `(sx, sy)` on `w`'s surface, before
    /// they are whole pixels on the X screen.
    fn to_desk(&self, w: Window, sx: f64, sy: f64) -> Option<selfdrag::Pos> {
        if w == self.root {
            let scale = self.canvas.as_ref().map_or(1.0, |c| c.scale);
            return Some((sx / scale, sy / scale));
        }
        let s = self.windows.get(&w)?;
        let scale = f64::from(self.scale());
        // an emulated mode: pointer coordinates are in the scaled (viewport
        // destination) surface, the game's window is the source buffer in X
        // pixels.  The letterbox's position and size are X pixels too, so
        // the destination is converted to X once here; the result is the
        // game's content position in logical pixels (root_position scales it
        // back to X).
        if let Some(p) = s.present.as_ref().filter(|p| p.dest.0 > 0 && p.dest.1 > 0) {
            // The presentation is the whole monitor: the game's own mode
            // pixels (X) letterboxed into it.  Surface-local `sx` is logical
            // (the viewport destination), so the letterbox offset is X / S;
            // the result is the game pixel / S, a desktop-local position,
            // plus the monitor's logical origin (the game window sits there).
            return Some(present_game_point(
                (sx, sy),
                p.origin,
                p.game,
                p.dest,
                p.offset,
                scale,
            ));
        }
        // with a viewport the buffer is in X pixels and its destination in
        // logical ones, so wl_pointer's surface-local position is logical;
        // without one the surface is its buffer (X pixels). Right after a
        // change of S the compositor may still measure it on the surface
        // from before (livescale.rs): its X offset is local x that S.
        if s.viewport.is_some() {
            Some(
                s.scales
                    .local_to_logical((s.x, s.y), (sx, sy), self.scale()),
            )
        } else {
            Some(((f64::from(s.x) + sx) / scale, (f64::from(s.y) + sy) / scale))
        }
    }

    /// Moves the reverse pointer to surface-local `(sx, sy)` of `w` (an event
    /// of compositor time `time`, ms).
    fn motion(&mut self, w: Window, sx: f64, sy: f64, time: Option<u32>) {
        // a warp RECORD already reported is carried out by its fact first, so
        // the inference below is the fallback for one not drained yet
        self.wm_facts();
        self.expire_pending_lock();
        if self.drag.as_ref().is_some_and(|d| d.window == w) {
            // the held self-drag's (a tablet tool's or a touch point's:
            // wl_pointer's frames go through `drag_parts`)
            self.drag_frame(selfdrag::Frame {
                surface: Some((sx, sy)),
                rel: None,
                time,
            });
            return;
        }
        // mouse-look: a client that hid the cursor and moved the pointer
        // itself (a warp to the centre, typically) wants relative motion
        let hidden = |s: &Self| s.lock.is_none() && s.cursor.as_ref().is_some_and(|c| c.blank);
        let warp = hidden(self)
            .then(|| self.client_moved_pointer())
            .flatten()
            // (asked again: the X events it worked may have shown the cursor,
            // or locked the pointer for a client's grab)
            .filter(|_| hidden(self));
        let Some(pos) = self.to_desk(w, sx, sy) else {
            return;
        };
        let (x, y) = selfdrag::root_position(pos, self.screen, f64::from(self.scale()));
        if let Some((last, now)) = warp {
            crate::log!(
                "-showwindows: the client moved the hidden pointer ({},{} -> {},{}): locking the desktop's pointer for relative motion",
                last.0,
                last.1,
                now.0,
                now.1
            );
            self.lock_pointer(w, false);
        } else if self.lock.is_none() {
            // no warp was seen: a client's confining pointer grab (a core
            // GrabPointer with confine-to, seen on RECORD; GTK 4's XI2 grabs
            // don't confine) plus a hidden cursor is the other relative-mode
            // trigger, checked here and on cursor change
            let blank = self.cursor.as_ref().is_some_and(|c| c.blank);
            if relative_mode_due(true, blank, blank && super::record::confining_grab()) {
                crate::log!(
                    "-showwindows: the client hid the cursor and its pointer grab confines the pointer (relative mode): locking the desktop's pointer for relative motion"
                );
                self.lock_pointer(w, true);
                if self.lock.is_some() {
                    return; // the X pointer stays put; relative motion follows once locked
                }
            }
        }
        self.track.update(pos, time);
        // From the warp on (pending or active), Xwayland's emulator does not
        // inject absolute motion: relative deltas move the X pointer.  The
        // bridge's own view of the desktop position still follows.
        if self
            .lock
            .as_ref()
            .is_some_and(|l| emulation_suppresses_absolute(l.emulation()))
        {
            return;
        }
        self.last_pos = Some((x, y));
        let sync = self.sync.as_ref();
        self.guess = (sync.is_some_and(|s| s.geo.desk(w).is_none())).then_some(w);
        self.fake_motion(0, x, y);
        // the motion leaves at once: the loop's own flush is after
        // after_dispatch's repaints (headers, shadows), which would trail
        // the desktop's pointer by a repaint
        let _ = self.x.flush();
    }

    /// A pointer frame during a held self-drag: the X pointer goes where the
    /// desktop's pointer is (`selfdrag::SelfDrag`).
    fn drag_frame(&mut self, f: selfdrag::Frame) {
        let now_ms = monotonic_ms();
        let Some(d) = self.drag.as_mut() else {
            return;
        };
        let Some(pos) = d.pointer.frame(f, Instant::now(), now_ms) else {
            return;
        };
        self.track.update(pos, f.time);
        let (x, y) = selfdrag::root_position(pos, self.screen, f64::from(self.scale()));
        if self.last_pos == Some((x, y)) {
            return;
        }
        self.last_pos = Some((x, y));
        self.fake_motion(0, x, y);
        // (as `motion`: the frame's motion leaves at once)
        let _ = self.x.flush();
    }

    /// Smooth scrolling (touchpad fingers, continuous devices) as wheel
    /// clicks, one per `SCROLL_STEP` pixels, as Xwayland emulates them for
    /// core clients.
    fn smooth_scroll(&mut self, axis: wl_pointer::Axis, value: f64) {
        let rest = if axis == wl_pointer::Axis::VerticalScroll {
            &mut self.axis_rest.1
        } else {
            &mut self.axis_rest.0
        };
        let steps = scroll_steps(rest, value);
        if steps != 0 {
            self.wheel(axis, steps);
        }
    }

    /// A tablet tool frame (of compositor time `time`, ms): the motion goes
    /// first, then the tip and buttons.
    fn tool_frame(&mut self, time: u32) {
        let Some((_, w)) = self.tool_on.clone() else {
            self.tool_motion = None;
            self.tool_presses.clear();
            return;
        };
        if let Some((x, y)) = self.tool_motion.take() {
            self.motion(w, x, y, Some(time));
        }
        let presses = std::mem::take(&mut self.tool_presses);
        for (code, pressed) in tool_frame_presses(&mut self.tool_buttons, &presses) {
            self.button(code, pressed);
        }
    }

    /// The tool left proximity: let go of what it holds; the pointer stays
    /// the mouse's if the mouse's own pointer had entered a shown window.
    fn tool_gone(&mut self) {
        if self.tool_on.take().is_none() {
            return;
        }
        self.tool_motion = None;
        self.tool_presses.clear();
        let (releases, drop_pointer) = tool_out_releases(&self.tool_buttons, self.pointer_entered);
        self.tool_buttons.clear();
        for code in releases {
            self.button(code, false);
        }
        if drop_pointer {
            self.pointer_on = None;
        }
    }

    /// A client that moves its own X window while a button is held on it (a
    /// drag handle, a toolkit's emulated move without a window manager)
    /// carries its own drag: keep the pointer mapping stable while it does
    /// (its X position is not mirrored into it until the button comes up, so
    /// its own move loop follows the drag once, not twice), and do not hand
    /// the drag to the desktop's interactive move. That hand-over was tried
    /// (0.1.1..59996af) and loses the drag: the desktop's move grab takes the
    /// pointer off the window's surface mid-drag, the held buttons are
    /// released under the pointer's last position, and a client running its
    /// own move loop (Qt docks: OBS) sees a drag that ends after one step at
    /// the drag's start point — over its own dock area — and re-docks: the
    /// dock's window went away 5 frames into the drag, the rest of the drag
    /// ran on the main window and dragged it off-screen.
    ///
    /// With the window sync the desktop window follows the X window (one
    /// MoveResize per frame), still with no grab: the surface moves under the
    /// pointer, and the X pointer goes where the desktop's pointer is, worked
    /// out from the window's positions on the desktop meanwhile
    /// (`selfdrag::SelfDrag`, `drag_frame`).
    fn begin_move(&mut self, w: Window) {
        if self.moving.is_some() {
            return;
        }
        self.moving = Some(w);
        self.moving_pos = None;
        // (the desktop follows only a window whose place it has said)
        self.first_place();
        if self.synced_toplevel(w)
            && self.track.pos().is_some()
            && let Some(s) = self.windows.get(&w)
        {
            // so far the pointer mapped from where the desktop has it.
            // `Shown.x` is the X-space origin (unlock and to_desk use it that
            // way); SelfDrag works in logical desktop positions, so convert
            // it once here or at S = 2 every origin is twice the pointer's.
            let origin = selfdrag::desktop_origin((s.x, s.y), f64::from(self.scale()));
            self.drags += 1;
            // wl_pointer's press, or a touch point's or tablet tool's (they
            // drive the pointer without it)
            let wl_pointer =
                self.pointer_entered && self.touch_emulating.is_none() && self.tool_on.is_none();
            let surface = self.pointer_s.filter(|_| wl_pointer);
            self.drag = Some(Drag {
                window: w,
                id: self.drags,
                wl_pointer,
                pointer: selfdrag::SelfDrag::new(origin, self.track, surface),
            });
            self.drag_parts = selfdrag::Parts::default();
        }
        if self.synced_toplevel(w) {
            crate::log!(
                "-showwindows: {w:#x} moves itself with the pointer: its desktop window follows"
            );
        } else {
            crate::log!(
                "-showwindows: {w:#x} moves itself with the pointer: its own move carries it"
            );
        }
    }

    fn end_move(&mut self) {
        self.drag = None;
        self.drag_parts = selfdrag::Parts::default();
        if let Some(w) = self.moving.take()
            && let Some((x, y)) = self.moving_pos.take()
            && let Some(s) = self.windows.get_mut(&w)
        {
            (s.x, s.y) = (x, y);
        }
    }

    /// Tells clients (EWMH) which window-manager requests the desktop carries
    /// out for shown windows, so toolkits ask (`_NET_WM_MOVERESIZE` for their
    /// drag handles, size grips and title bars, `_NET_WM_STATE` for maximise
    /// and fullscreen) instead of emulating them with root coordinates that
    /// mean nothing on the desktop (GTK 3's emulated move snaps a window at
    /// the top of the X screen to maximised). Not done when a window manager
    /// already runs on the engine.
    fn announce_wm(&mut self) -> Result<(), AnyError> {
        let a = &self.atoms;
        let existing = self
            .x
            .get_property(
                false,
                self.root,
                a.net_supporting_wm_check,
                AtomEnum::WINDOW,
                0,
                1,
            )?
            .reply()?
            .value32()
            .and_then(|mut v| v.next());
        if existing.is_some_and(|w| w != 0) {
            crate::log!(
                "-showwindows: a window manager runs on the engine display: not announcing one"
            );
            return Ok(());
        }
        let check = self.x.generate_id()?;
        self.x.create_window(
            0,
            check,
            self.root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &x11rb::protocol::xproto::CreateWindowAux::new(),
        )?;
        self.x.change_property32(
            PropMode::REPLACE,
            check,
            a.net_supporting_wm_check,
            AtomEnum::WINDOW,
            &[check],
        )?;
        self.x.change_property8(
            PropMode::REPLACE,
            check,
            a.net_wm_name,
            a.utf8_string,
            b"xwlbridge",
        )?;
        let supported = self.supported(winsync::Reach::default());
        self.x.change_property32(
            PropMode::REPLACE,
            self.root,
            a.net_supported,
            AtomEnum::ATOM,
            &supported,
        )?;
        self.x.change_property32(
            PropMode::REPLACE,
            self.root,
            a.net_supporting_wm_check,
            AtomEnum::WINDOW,
            &[check],
        )?;
        // We composite every toplevel (XComposite manual redirection in
        // xvfb::mod), so own the compositing-manager selection like mutter's
        // Xwayland does. GTK then uses an RGBA visual and its CSD shadows;
        // with _GTK_FRAME_EXTENTS advertised it keeps those shadow margins,
        // so an X window is the same size as on Xwayland.
        let current = self.x.get_selection_owner(a.net_wm_cm_s0)?.reply()?.owner;
        if current == x11rb::NONE {
            self.x
                .set_selection_owner(check, a.net_wm_cm_s0, x11rb::CURRENT_TIME)?;
            self.x.sync()?;
            let owner = self.x.get_selection_owner(a.net_wm_cm_s0)?.reply()?.owner;
            if owner == check {
                crate::log!(
                    "-showwindows: announced the engine display's compositing manager (_NET_WM_CM_S0); GTK CSD shadows and RGBA visuals are on"
                );
            }
        } else {
            crate::log!(
                "-showwindows: a compositing manager already runs on the engine display (0x{current:x}); not taking _NET_WM_CM_S0"
            );
        }
        self.wm_announced = true;
        self.publish_client_list();
        crate::log!(
            "-showwindows: announced _NET_WM_MOVERESIZE, _GTK_SHOW_WINDOW_MENU, _NET_WM_STATE (maximise, fullscreen, modal, focused), _GTK_FRAME_EXTENTS, _GTK_EDGE_CONSTRAINTS{} to clients",
            if self.decorations {
                " and _NET_FRAME_EXTENTS/_NET_REQUEST_FRAME_EXTENTS (decorations)"
            } else {
                ""
            }
        );
        Ok(())
    }

    /// `_NET_CLIENT_LIST` (management order) and `_NET_CLIENT_LIST_STACKING`
    /// (bottom to top), written when either changes. The list is every
    /// managed shown toplevel, as mutter lists its managed X windows.
    fn publish_client_list(&mut self) {
        if !self.wm_announced {
            return;
        }
        let list = self.client_list.as_slice().to_vec();
        let stacking = self.client_stacking(&list);
        if self.published_clients.as_ref() == Some(&(list.clone(), stacking.clone())) {
            return;
        }
        self.published_clients = Some((list.clone(), stacking.clone()));
        let _ = self.x.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_client_list,
            AtomEnum::WINDOW,
            &list,
        );
        let _ = self.x.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_client_list_stacking,
            AtomEnum::WINDOW,
            &stacking,
        );
    }

    /// The managed windows bottom to top: the desktop's true order when the
    /// extension has `Stacking`, else its `Restacked` order (hidden windows
    /// first), else X's own stacking.
    fn client_stacking(&self, list: &[Window]) -> Vec<Window> {
        let desktop = self.sync.as_ref().filter(|s| s.available).and_then(|s| {
            if s.has("stacking") && !s.stacking.is_empty() {
                Some(&s.stacking)
            } else {
                (!s.order.is_empty()).then_some(&s.order)
            }
        });
        let mut out = match desktop {
            Some(order) => order.iter().copied().filter(|w| list.contains(w)).collect(),
            None => self.x_stacking(list),
        };
        // a window the desktop has not reported yet goes on top, in
        // management order
        for w in list {
            if !out.contains(w) {
                out.push(*w);
            }
        }
        out
    }

    /// The shown windows of `list` in X's stacking order, bottom to top.
    fn x_stacking(&self, list: &[Window]) -> Vec<Window> {
        let Ok(Ok(tree)) = self.x.query_tree(self.root).map(|c| c.reply()) else {
            return list.to_vec();
        };
        let mut out: Vec<Window> = tree
            .children
            .iter()
            .copied()
            .filter(|w| list.contains(w))
            .collect();
        for w in list {
            if !out.contains(w) {
                out.push(*w);
            }
        }
        out
    }

    /// `_NET_SUPPORTED` at `reach` (see the function `supported`).
    fn supported(&self, reach: winsync::Reach) -> Vec<u32> {
        let features = self.sync.as_ref().map_or(&[][..], |s| &s.features[..]);
        supported(
            &self.atoms,
            Carries {
                decorations: self.decorations,
                reach,
                features,
                work_area: self.work_area,
                activation: self.activation.is_some(),
                sync: self.sync_ext.is_some(),
            },
        )
    }

    /// The workspace an X client asked its window to open on: its pre-map
    /// `_NET_WM_DESKTOP` (`desktop`: an index, or 0xFFFFFFFF for all
    /// workspaces; read once at manage as mutter reads it, `manage::MapProps`)
    /// or a pre-map `_NET_WM_STATE_STICKY`, as mutter reads them at manage.
    /// An index that does not exist is ignored (mutter's rule for the client
    /// message).
    fn initial_workspace_of(&self, desktop: Option<u32>, sticky: bool) -> Option<i32> {
        if sticky {
            return Some(-1);
        }
        let desktop = desktop?;
        if desktop == u32::MAX {
            return Some(-1);
        }
        if let Some(n) = self.workspace_count()
            && desktop as usize >= n
        {
            return None;
        }
        Some(desktop as i32)
    }

    /// The workspace count the extension last mirrored, when it has one.
    fn workspace_count(&self) -> Option<usize> {
        self.sync
            .as_ref()?
            .workspaces
            .as_ref()
            .map(|w| w.list.len())
    }

    /// Whether `w` asks to be modal: `_NET_WM_STATE_MODAL` (`state_modal`,
    /// from the client's pre-map property), or Motif's `_MOTIF_WM_HINTS` with
    /// a modal input mode.
    fn is_modal(&self, w: Window, state_modal: bool) -> bool {
        if state_modal {
            return true;
        }
        let v: Vec<u32> = self
            .x
            .get_property(false, w, self.atoms.motif_wm_hints, AtomEnum::ANY, 0, 5)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default();
        manage::modal_hints(&v, false)
    }

    /// The size limits `w`'s client sets now (`WM_NORMAL_HINTS`).
    fn client_limits(&self, w: Window) -> limits::Hints {
        let v = self.normal_hints(w);
        let ((minw, minh), (maxw, maxh)) = size_limits(&v);
        if (minw, minh, maxw, maxh) != (0, 0, 0, 0) {
            crate::vlog!("-showwindows: {w:#x} size limits {minw}x{minh} .. {maxw}x{maxh}");
        }
        limits::Hints::of(&v)
    }

    /// Writes shown toplevel `w`'s `_NET_WM_STATE` from the window
    /// manager's state (`Shown::wm`, mutter's order: `wmstate`) when it
    /// differs from what was written last, its maximised axes and fullscreen as
    /// `Shown::told` has them. The first write, at map, replaces
    /// the client's pre-map property even when nothing is set; after that a
    /// client's own write is not read, as mutter does not read it. Only while
    /// the bridge is the display's window manager: with another one running,
    /// the property is that one's.
    fn publish_state(&mut self, w: Window) {
        if !self.wm_announced {
            return;
        }
        let carried = self.carried(w);
        let atoms = self.atoms.state();
        let owned = self.axes_owned(w);
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if !matches!(s.role, Role::Toplevel(_)) {
            return;
        }
        // E2: the effective value (the hints plus what the type forces) is
        // what mutter's property says, once the desktop was told it;
        // skip-pager is native-equivalent because GNOME Shell reads only
        // skip-taskbar (the value written at the map is the same:
        // `at_manage`)
        let wm = s.told.publish(s.wm);
        let published = wmstate::published_with_skips(&wm, carried, s.skip_taskbar, s.skip_pager);
        let v = wmstate::net_wm_state(&published, &atoms);
        // the edges its maximised axes make go with it, as mutter writes the
        // two (`csd`)
        let edges = (s.edges).stated((published.max_horz, published.max_vert), owned);
        let v = s.property.write(v);
        if let Some((e, csd::When::Before)) = edges {
            self.publish_edges(w, e);
        }
        if let Some(v) = v {
            crate::vlog!(
                "-showwindows: {w:#x}'s _NET_WM_STATE: [{}]",
                wmstate::names(&published).join(" ")
            );
            let _ = self.x.change_property32(
                PropMode::REPLACE,
                w,
                self.atoms.net_wm_state,
                AtomEnum::ATOM,
                &v,
            );
        }
        if let Some((e, csd::When::After)) = edges {
            self.publish_edges(w, e);
        }
    }

    /// What the desktop carries out of shown window `w`'s state now:
    /// keep-above and attention once the desktop was told them (by an
    /// extension with those features). The desktop keeps a window's state
    /// while the extension is away (the lock screen), so that changes
    /// nothing here.
    fn carried(&self, w: Window) -> wmstate::Carried {
        let extension = self
            .sync
            .as_ref()
            .map_or_else(wmstate::Carried::default, |s| wmstate::Carried {
                above: s.has("above") && s.layers.told_above(w),
                below: s.has("below") && s.below.told_below(w),
                attention: s.has("demands-attention") && s.attention.told(w),
                skip_taskbar: s.has("skip-taskbar"),
                hidden: s.has("hidden"),
                sticky: s.has("sticky"),
            });
        wmstate::Carried {
            attention: extension.attention
                || (!self.state_synced()
                    && self.activation_toplevel(w)
                    && self.xdg_attention.told(w)),
            ..extension
        }
    }

    fn query_pointer(&mut self) -> Option<(i16, i16)> {
        // what went to the seat is in the answer, a frame still open
        // included (Xwayland moves the pointer at the frame's end)
        self.seat_barrier();
        let r = self
            .x
            .xinput_xi_query_pointer(self.root, self.devs.pointer)
            .ok()?
            .reply()
            .ok()?;
        // a round trip: what the seat's next input had to follow is done
        self.seat_x_done();
        Some(((r.root_x >> 16) as i16, (r.root_y >> 16) as i16))
    }

    /// One relative pointer for the whole life of wl_pointer, as Xwayland
    /// has: deltas arrive before (and after) a lock, and a lock never owns
    /// the object.
    fn ensure_relative_pointer(&mut self) {
        if self.relative_pointer.is_some() {
            return;
        }
        let (Some(manager), Some(pointer)) =
            (self.relative_manager.as_ref(), self.pointer.as_ref())
        else {
            return;
        };
        self.relative_pointer = Some(manager.get_relative_pointer(pointer, &self.qh, ()));
    }

    fn drop_relative_pointer(&mut self) {
        if let Some(r) = self.relative_pointer.take() {
            r.destroy();
        }
    }

    /// Where X root point `(x_root, y_root)` is on shown window `w`'s
    /// surface (logical, the exact inverse of `to_desk` plus the frame's
    /// content origin): the cursor-position hint's coordinates.
    fn surface_point_of(&self, w: Window, x_root: i16, y_root: i16) -> Option<(f64, f64)> {
        if w == self.root {
            let canvas = self.canvas.as_ref().map_or(1.0, |c| c.scale);
            let s = f64::from(self.scale().max(1));
            return Some((
                f64::from(x_root) / s * canvas,
                f64::from(y_root) / s * canvas,
            ));
        }
        let s = self.windows.get(&w)?;
        let current = self.scale();
        let scale = f64::from(current.max(1));
        // an emulated mode: pointer coordinates are in the viewport
        // destination, the game window at the monitor's X origin
        let (cx, cy) = if let Some(p) = s.present.as_ref().filter(|p| p.dest.0 > 0 && p.dest.1 > 0)
        {
            present_surface_point(
                f64::from(x_root),
                f64::from(y_root),
                p.origin,
                p.game,
                p.dest,
                p.offset,
                scale,
            )
        } else if s.viewport.is_some() {
            // X = origin + local x the input S (livescale::local_to_logical)
            let k = f64::from(s.scales.input_scale(current).max(1));
            (
                (f64::from(x_root) - f64::from(s.x)) / k,
                (f64::from(y_root) - f64::from(s.y)) / k,
            )
        } else {
            (
                f64::from(x_root) - f64::from(s.x),
                f64::from(y_root) - f64::from(s.y),
            )
        };
        let (ox, oy) = s.frame.content_origin();
        Some((cx + f64::from(ox), cy + f64::from(oy)))
    }

    /// Sets the current lock's cursor position hint for X root `(x, y)` and
    /// commits the surface.  A bare commit is safe here: the bridge stages a
    /// frame's attach and commits it in the same pass (`frame::try_paint`),
    /// and lock events are handled between passes, so no buffer state waits
    /// when this runs (unlock has always committed the same way).
    fn set_lock_hint(&mut self, w: Window, x: i16, y: i16) {
        let Some((sx, sy)) = self.surface_point_of(w, x, y) else {
            return;
        };
        if let Some(l) = self.lock.as_ref().filter(|l| l.window == w) {
            l.locked.set_cursor_position_hint(sx, sy);
        }
        // the hint is double-buffered: commit it now (as Xwayland does),
        // unless a commit hold waits for the client's frame, whose commit
        // then carries it
        if let Some(s) = self.windows.get(&w)
            && s.frames > 0
            && !s.commit_hold.holding()
        {
            s.surface.commit();
        }
    }

    /// The pending fallback: mutter activates a lock only for the focused
    /// window under the pointer; if it has not within 250 ms, give the
    /// pointer back to absolute motion rather than keep it frozen.
    fn expire_pending_lock(&mut self) {
        let Some(l) = self.lock.as_ref() else {
            return;
        };
        // a lock event in this batch decides first (it may be the `locked`)
        if !self.lock_events.is_empty()
            || !pending_lock_timed_out(
                l.pending,
                (self.commit_clock)().saturating_duration_since(l.since),
            )
        {
            return;
        }
        let w = l.window;
        crate::log!(
            "-showwindows: the pointer lock on {w:#x} did not become active within 250 ms: absolute motion resumes"
        );
        self.unlock();
    }

    /// Whether X root point `(x, y)` is inside shown window `w`'s X
    /// rectangle (the whole screen for the screen window).
    fn pointer_in_window(&self, w: Window, x: i16, y: i16) -> bool {
        if w == self.root {
            return x >= 0
                && y >= 0
                && u16::try_from(x).is_ok_and(|x| x < self.screen.0)
                && u16::try_from(y).is_ok_and(|y| y < self.screen.1);
        }
        let Some(s) = self.windows.get(&w) else {
            return true;
        };
        let (x0, y0) = (i32::from(s.at.0), i32::from(s.at.1));
        let (x1, y1) = (x0 + i32::from(s.width), y0 + i32::from(s.height));
        let (x, y) = (i32::from(x), i32::from(y));
        x >= x0 && x < x1 && y >= y0 && y < y1
    }

    fn lock_pointer(&mut self, w: Window, grab: bool) {
        self.ensure_relative_pointer();
        let (Some(constraints), Some(pointer), Some(_), Some(s)) = (
            self.constraints.as_ref(),
            self.pointer.as_ref(),
            self.relative_pointer.as_ref(),
            self.windows.get(&w),
        ) else {
            return;
        };
        let locked = constraints.lock_pointer(
            &s.surface,
            pointer,
            None,
            zwp_pointer_constraints_v1::Lifetime::Persistent,
            &self.qh,
            (),
        );
        // the hint (and the relative step's base) is where the X pointer is
        // now; the fallback trigger has not updated `last_pos` yet
        let pos = self.query_pointer().or(self.last_pos);
        self.lock = Some(Lock {
            locked,
            window: w,
            active: false,
            pending: true,
            since: (self.commit_clock)(),
            grab,
            rest: (0.0, 0.0),
            pos,
        });
        self.update_confine();
        // the hint goes with the warp, so the desktop's pointer is where
        // the game's is whenever the compositor ends the lock
        if let Some((x, y)) = pos {
            self.set_lock_hint(w, x, y);
        }
    }

    /// Whether the held pointer lock ends now: the cursor is visible again,
    /// or the lock was taken for a client's confining grab and the grab is
    /// gone (see `relative_mode_ends`).
    fn lock_ended(&self, blank: bool) -> bool {
        relative_mode_ends(
            self.lock.is_some(),
            blank,
            self.lock.as_ref().is_some_and(|l| l.grab),
            super::record::confining_grab(),
        )
    }

    fn unlock(&mut self) {
        let Some(l) = self.lock.take() else {
            return;
        };
        // leave the desktop's pointer where the X pointer is (frame content
        // origin and the emulated mode's letterbox included)
        if let Some((x, y)) = self.query_pointer() {
            self.last_pos = Some((x, y));
            if let Some((sx, sy)) = self.surface_point_of(l.window, x, y) {
                l.locked.set_cursor_position_hint(sx, sy);
                if let Some(s) = self.windows.get(&l.window)
                    && s.frames > 0
                    && !s.commit_hold.holding()
                {
                    s.surface.commit();
                }
            }
        }
        l.locked.destroy();
        crate::log!("-showwindows: pointer lock on {:#x} released", l.window);
        self.update_confine();
    }

    /// Tests: a mouse-look step of `(dx, dy)` logical pixels, accelerated
    /// and unaccelerated alike.
    #[cfg(test)]
    fn relative_motion_by(&mut self, dx: f64, dy: f64) {
        self.relative_motion(RelMotion {
            utime: 0,
            d: (dx, dy),
            du: (dx, dy),
        });
    }

    /// The desktop's relative motion while the X pointer is in mouse-look
    /// (the lock pending or active): it moves the X pointer, by XTest on
    /// the stock engines (the unaccelerated deltas; the X server does not
    /// accelerate XTest's relative motion, xtest.c passes no
    /// POINTER_ACCELERATE), through the seat on `-engine xwayland` (the
    /// desktop's motion as GNOME's Xwayland's warp emulator applies it,
    /// `seatroute::State::seat_look`).
    fn relative_motion(&mut self, m: RelMotion) {
        self.expire_pending_lock();
        // the lock ends when the cursor shows again, or (for one taken for
        // a client's confining grab) when the grab does; a warp-triggered
        // lock keeps until the cursor shows or the pointer leaves the window
        let blank = self.cursor.as_ref().is_some_and(|c| c.blank);
        if self.lock_ended(blank) {
            self.unlock();
        }
        // from the first event after the warp, pending or active
        if !self
            .lock
            .as_ref()
            .is_some_and(|l| emulation_applies_relative(l.emulation()))
        {
            return;
        }
        // relative motion is in the compositor's logical units; the X
        // pointer is in X pixels
        let scale = f64::from(self.scale());
        let seat = self.on_seat();
        let Some(l) = self.lock.as_mut() else {
            return;
        };
        let (window, grab, before) = (l.window, l.grab, l.pos);
        let (x, y) = if seat {
            // the accelerated motion, as GNOME's Xwayland moves by it (no
            // acceleration of its own: POINTER_RELATIVE without
            // POINTER_ACCELERATE); the pixel the X server's fractional
            // position is in (`floor`), the fraction kept
            let d = (m.d.0 * scale, m.d.1 * scale);
            let du = (m.du.0 * scale, m.du.1 * scale);
            let (rx, ry) = (l.rest.0 + d.0, l.rest.1 + d.1);
            let (ix, iy) = (rx.floor(), ry.floor());
            l.rest = (rx - ix, ry - iy);
            if ix == 0.0 && iy == 0.0 {
                // under a pixel: the raw event alone
                self.seat_look_raw(m.utime, d, du);
                return;
            }
            if self
                .seat_look(m.utime, d, du, (ix as i16, iy as i16))
                .is_none()
            {
                return;
            }
            let Some(p) = self.query_pointer() else {
                return;
            };
            p
        } else {
            let (rx, ry) = (l.rest.0 + m.du.0 * scale, l.rest.1 + m.du.1 * scale);
            let (ix, iy) = (rx.trunc(), ry.trunc());
            l.rest = (rx - ix, ry - iy);
            if ix == 0.0 && iy == 0.0 {
                return;
            }
            // XTest relative motion: detail 1
            self.fake_motion(1, ix as i16, iy as i16);
            let Some(p) = self.query_pointer() else {
                return;
            };
            p
        };
        self.last_pos = Some((x, y));
        let moved = before != Some((x, y));
        if moved {
            self.set_lock_hint(window, x, y);
        }
        if let Some(l) = self.lock.as_mut().filter(|l| l.window == window) {
            l.pos = Some((x, y));
        }
        // the lock ends when the X pointer leaves the locked window, unless
        // a client confines it there; a grab-triggered lock keeps its own
        // end rule (the grab's)
        let outside = !self.pointer_in_window(window, x, y);
        if lock_bounds_end(outside, grab, super::record::confining_grab()) {
            crate::log!(
                "-showwindows: the X pointer left the locked window {window:#x}: mouse-look ends"
            );
            self.unlock();
        }
    }

    /// The content-local logical point `p` lies outside `w`'s X window: the
    /// X pointer that follows it has left the window (an X source's drag
    /// then talks XDND to whatever is under it in X).
    fn outside_window(&self, w: Window, p: (f64, f64)) -> bool {
        let Some(s) = self.windows.get(&w) else {
            return false;
        };
        let (cw, ch) = content_logical(i32::from(s.width), i32::from(s.height), self.scale());
        p.0 < 0.0 || p.1 < 0.0 || p.0 >= f64::from(cw) || p.1 >= f64::from(ch)
    }

    /// Whether a press at the pointer's content-local logical position lies
    /// in the window's input region. A framed window's own band (header and
    /// resize margins) always takes the press; a hole in the client's input
    /// shape inside the content does not, as under Xwayland's decorated rule.
    fn press_reaches_x(&self) -> bool {
        let Some(w) = self.pointer_on else {
            return true;
        };
        let Some(s) = self.windows.get(&w) else {
            return true;
        };
        let Some(p) = self.pointer_s else {
            return true;
        };
        let scale = i32::try_from(self.scale()).unwrap_or(1).max(1);
        if shape::input_allows(s.input.as_ref(), scale, p) {
            return true;
        }
        if s.frame.is_framed() {
            let (cw, ch) = content_logical(i32::from(s.width), i32::from(s.height), self.scale());
            let x = p.0.floor() as i32;
            let y = p.1.floor() as i32;
            return x < 0 || y < 0 || x >= i32::from(cw) || y >= i32::from(ch);
        }
        false
    }

    /// An XTest motion of the reverse pointer (`detail` 0: to x, y; 1: by
    /// them). Before it, the core pointer's sprite as the agent last saw it,
    /// so the crossing finds its windows selected; after it, the crossing
    /// fixer told its request number, and a request after it, so that what
    /// the X server does after the motion has a later one (`crossing`).
    fn fake_motion(&mut self, detail: u8, x: i16, y: i16) {
        self.screens.moved();
        // -engine xwayland: an absolute motion goes through the seat (and
        // so does mouse-look, `relative_motion`); a relative one is XTest's
        // only while XTest is the sink, after the seat's input
        if detail == 0 && self.on_seat() {
            self.seat_motion(x, y);
            return;
        }
        if detail == 1 {
            self.x_input_follows();
        }
        // (not between a raise and its motion: they normally leave in one
        // flush, which a refresh's round trips would split; `motion`'s
        // `wm_facts` round trip before this can still split them, rare: F10)
        if !self.crossing.raising() {
            self.crossing.refresh(&self.x);
        }
        self.crossing.moving();
        if let Ok(c) = xtest::fake_input(&self.x, MOTION_NOTIFY, detail, 0, self.root, x, y, 0) {
            self.crossing.moved_by(c.sequence_number());
            if let Ok(n) = self.x.no_operation() {
                n.ignore_error();
            }
        }
        self.pointer_moved();
        // XTest moved the reverse master: the seat's next motion goes out
        // even to where its last one went
        if detail == 1 {
            self.seat_forget_motion();
        }
    }

    /// The desktop pointer enters shown window `w` (`wl_pointer.enter`): `w`
    /// goes on top of the X stacking, and the popups shown stay above it, so
    /// that the reverse pointer hits it and not a window stacked above it on
    /// the X screen. With the window sync too: X's stacking follows the
    /// desktop's only as fast as D-Bus brings it, and the desktop's order also
    /// holds windows that are not showing (minimised, on another workspace),
    /// which stay mapped in X. The raise is ours, not the client's
    /// (`stack_echo`), and the desktop's next order puts X back in line. The
    /// crossing fixer hears of it before the motion that follows: the raise
    /// may move the core pointer's sprite into `w` (`Fixer::raised`).
    pub(super) fn raise_for_pointer(&mut self, w: Window) {
        // device 2's path as the agent last reported it, before the raise
        self.crossing.refresh(&self.x);
        let Some(first) = self.raise_x(w) else {
            return;
        };
        let mut last = first;
        if self.synced_toplevel(w) {
            self.own_restack(w, first);
        }
        for p in self.popups.clone() {
            if p != w
                && let Some(seq) = self.raise_x(p)
            {
                last = seq;
            }
        }
        let rect = self
            .windows
            .get(&w)
            .map(|s| (s.at.0, s.at.1, s.width, s.height));
        self.crossing.raised(w, first, last, rect);
        // the seat's motion into `w` goes after the raise (`seatroute`)
        self.x_requests_sent();
    }

    /// The crossing events of the motions sent so far, read (one round trip
    /// after them) and the core ones the X server withheld sent
    /// (`crossing::Fixer`): before a click, so that they arrive before it.
    /// The seat's motions are read by Xwayland first (`seatroute`), and the
    /// click through the seat goes after what the fixer sent.
    fn crossing_settle(&mut self) {
        if !self.crossing.unsettled() {
            return;
        }
        self.crossing.settled();
        self.seat_barrier();
        self.count_round_trip();
        let answer = self
            .x
            .get_input_focus()
            .map_err(AnyError::from)
            .and_then(|c| c.reply().map(drop).map_err(AnyError::from));
        if let Err(e) = answer {
            crate::vlog!("-showwindows: no X answer before the click: {e}");
            return;
        }
        // a round trip: the X requests the seat's next input had to follow
        // (an XTest key's) are done, so the click pays no second one for
        // them; what the fixer sends below marks again
        self.seat_x_done();
        let qh = self.qh.clone();
        while let Ok(Some((ev, seq))) = self.next_x_event() {
            self.x_event(ev, seq, &qh);
        }
        self.crossing.flush(&self.x);
        if self.crossing.take_wrote() {
            self.x_requests_sent();
        }
    }

    fn button(&mut self, button: u32, pressed: bool) {
        self.kbd_state.clear_held();
        let Some(b) = x_button(button) else {
            if self.dropped_buttons.insert(button) {
                crate::log!("-showwindows: button code {button:#x} has no X button number");
            }
            return;
        };
        // A button above the pointer's XIButtonClass cannot go through XTest
        // (stock Xvfb and Xvnc have 10 and answer BadValue), so it goes to the
        // client under the pointer as a core button event, where Xwayland's
        // own pointer delivers BTN_BACK and the rest as real events. The
        // count is the XTest
        // slave's: a button past it is never sent to XTest, which would only
        // answer an X error.
        let ty = if pressed {
            BUTTON_PRESS
        } else {
            BUTTON_RELEASE
        };
        if !pressed && !self.buttons_down.contains(&b) {
            // its press was a shape hole and never reached X
            return;
        }
        if pressed && !self.press_reaches_x() {
            crate::vlog!(
                "-showwindows: press on {:?} is in an input-shape hole: not injected",
                self.pointer_on
            );
            return;
        }
        // -engine xwayland: through the seat (decided before the press is
        // counted: a release goes through the sink its press went through)
        let seat = self.on_seat();
        // a core crossing the X server withheld goes before the click and
        // before every request the click brings (the focus, the held
        // window's sync), as the crossing does on a server with one pointer
        self.crossing_settle();
        let was_held = !self.buttons_down.is_empty();
        // the window whose client the press goes to
        let mut client_window = self.pointer_on;
        if pressed {
            self.buttons_down.push(b);
            if self.screen_mode() {
                client_window = self.click_to_focus();
            }
            self.input_on(self.pointer_on);
        } else {
            self.buttons_down.retain(|&x| x != b);
            if self.buttons_down.is_empty() {
                self.end_move();
            }
        }
        self.dnd_sync_modifiers();
        if was_held == self.buttons_down.is_empty() {
            self.tell_driver_pressed(client_window.filter(|_| pressed));
            // the window the press went on, also when the release comes
            // over another one
            let w = if was_held {
                self.drop_drag_pointer();
                self.held_on.take()
            } else {
                self.held_on = self.pointer_on;
                if let Some(w) = self.pointer_on
                    && self.synced_toplevel(w)
                    && self.pointer_entered
                    && let (Some(m), Some(p)) =
                        (self.relative_manager.as_ref(), self.pointer.as_ref())
                {
                    self.drag_rel = Some(m.get_relative_pointer(p, &self.qh, DragRel));
                }
                self.pointer_on
            };
            self.sync_held(w, !was_held);
        }
        crate::vlog!(
            "-showwindows: button {b} {} on {:?}",
            if pressed { "down" } else { "up" },
            self.pointer_on
        );
        let event_mask = if pressed {
            EventMask::BUTTON_PRESS
        } else {
            EventMask::BUTTON_RELEASE
        };
        // A button the pointer reports goes out fire-and-forget: the request
        // is queued and X applies it in order. A button past the count never
        // reaches XTest (it would only produce an X error) and takes the core
        // event fallback.
        let by_xtest = injectable_button(button, self.devs.buttons).is_some();
        if seat {
            // the code as the desktop gave it: Xwayland numbers it, with no
            // XTest button count to stop at (BTN_BACK and BTN_TASK are real
            // 11 and 12, for XI2 clients too)
            self.seat_button(button, pressed);
            if pressed {
                self.press_sent(self.devs.pointer, b);
            }
        } else if by_xtest {
            let _ = xtest::fake_input(&self.x, ty, b, 0, self.root, 0, 0, 0);
            if pressed {
                self.press_sent(self.devs.pointer, b);
            }
        } else {
            // X's implicit grab: the release of a synthetic button goes back
            // to the window that got its press, even when the pointer moved
            // to another X window since (the client's own grabs are not
            // followed: SendEvent cannot take one). Its press follows normal
            // propagation; a release with no pin (nothing selected the press,
            // or a do_not_propagate_mask stopped it) or whose press window is
            // gone or no longer viewable propagates too, as X does without
            // an implicit grab or once its window is unmapped.
            let target = if pressed {
                button_event_target(&self.x, self.root, event_mask)
            } else {
                let pinned = self.synthetic_press.remove(&b);
                pinned
                    .and_then(|w| pointer_window_target(&self.x, w))
                    .or_else(|| button_event_target(&self.x, self.root, event_mask))
            };
            if let Some(t) = target {
                let time = server_time_ms(self.event_clock);
                if pressed {
                    self.synthetic_press.insert(b, t.window);
                    // (it makes no raw event: this is its X time)
                    self.press_time(self.input_time, time);
                }
                let ev = ButtonPressEvent {
                    response_type: ty,
                    detail: b,
                    sequence: 0,
                    time,
                    root: self.root,
                    event: t.window,
                    child: t.child,
                    root_x: t.root_x,
                    root_y: t.root_y,
                    event_x: t.x,
                    event_y: t.y,
                    state: t.state.into(),
                    same_screen: true,
                };
                // no propagation: the target is the window X would deliver
                // to, its child the one the pointer is in
                let _ = self.x.send_event(false, t.window, event_mask, ev);
            }
        }
        // the click leaves at once: its focus change (and the raise with it)
        // must not wait for the loop's repaints
        let _ = self.x.flush();
        if self.buttons_down.is_empty() {
            self.first_place();
        }
    }

    /// The first button goes down in window `w`, or (None) the last came up:
    /// [`DRIVER_PRESSED`].
    fn tell_driver_pressed(&self, w: Option<Window>) {
        let own = w.is_some_and(|w| self.seems_driver(self.client_of(w)) == Some(true));
        self.driver_pressed.store(own, Ordering::SeqCst);
    }

    fn drop_drag_pointer(&mut self) {
        self.drag = None;
        self.drag_parts = selfdrag::Parts::default();
        if let Some(r) = self.drag_rel.take() {
            r.destroy();
        }
    }

    fn wheel(&mut self, axis: wl_pointer::Axis, steps: i32) {
        let (neg, pos) = match axis {
            wl_pointer::Axis::VerticalScroll => (4u8, 5u8),
            _ => (6, 7),
        };
        let b = if steps < 0 { neg } else { pos };
        // a core crossing the X server withheld goes before the wheel's
        // presses, as the crossing does on a server with one pointer: GTK 2
        // drops a scroll on a top-level its EnterNotify did not reach yet
        if steps != 0 {
            self.crossing_settle();
        }
        for _ in 0..steps.unsigned_abs().min(20) {
            let _ = xtest::fake_input(&self.x, BUTTON_PRESS, b, 0, self.root, 0, 0, 0);
            let _ = xtest::fake_input(&self.x, BUTTON_RELEASE, b, 0, self.root, 0, 0, 0);
        }
        // the wheel leaves as one input event, not per request
        let _ = self.x.flush();
    }

    /// A desktop key (evdev `key`): a press goes to the reverse keyboard, or to the core keyboard while another
    /// client holds that one grabbed (`coreroute`); a release goes where its press went.
    fn key(&mut self, key: u32, pressed: bool) {
        self.kbd_state.clear_held();
        let Ok(kc) = u8::try_from(key + 8) else {
            return;
        };
        let to = if pressed {
            let to = self.press_route();
            self.keys_held.press(kc, to);
            to
        } else {
            self.keys_held
                .release(kc)
                .unwrap_or(coreroute::Device::Reverse)
        };
        let on = self.type_key(kc, pressed, to);
        if pressed {
            self.press_sent(
                match on {
                    coreroute::Device::Core => coreroute::CORE_KEYBOARD,
                    coreroute::Device::Reverse => self.devs.keyboard,
                },
                kc,
            );
        }
        self.dnd_sync_modifiers();
    }

    /// The keyboard went to another window (the person clicked it): close the
    /// client's open menus, as on an X desktop, where the menu's grab sees
    /// that click. The popups have no grab on the desktop (an X client's
    /// grabs are its own), so nothing else would close them: one Escape per
    /// menu-like popup still up (a menu's keyboard grab takes it).
    fn dismiss_menus(&mut self) {
        let menus = self
            .popups
            .iter()
            .filter(|p| {
                matches!(
                    self.window_type(**p).as_str(),
                    "popup_menu" | "dropdown_menu" | "menu" | "combo"
                )
            })
            .count();
        if menus == 0 {
            return;
        }
        crate::log!(
            "-showwindows: the keyboard left for another window: closing {menus} open menu(s) with Escape"
        );
        for _ in 0..menus.min(4) {
            // KEY_ESC, on the reverse keyboard: the menus are shown windows' (a grab of the core keyboard by a
            // client without one does not get it)
            self.type_key(1 + 8, true, coreroute::Device::Reverse);
            self.type_key(1 + 8, false, coreroute::Device::Reverse);
        }
    }

    /// Releases every desktop key held, each on the keyboard its press went to.
    fn release_keys(&mut self) {
        self.injected_keys.clear();
        for (kc, to) in self.keys_held.take() {
            self.type_key(kc, false, to);
        }
        // (as `key`: the releases leave at once)
        let _ = self.x.flush();
    }

    /// Refreshes the reverse keyboard's cached modifier map. Everything that
    /// needs it then reads the cache, no round trip. The cache follows the
    /// bridge's own keymap loads (startup, `desktop_keymap`, which puts the
    /// desktop's keymap on the reverse keyboard and every keyboard attached
    /// to it, so a slave switch changes nothing) and core MappingNotify, for
    /// a client's change (`Keymaps::new` asks for those).
    fn refresh_modmap(&mut self) {
        self.modmap = kbdstate::modifier_map(&self.x, self.devs.keyboard).unwrap_or_default();
    }

    /// The drag-ending enter's keys: the keys X holds that the compositor no
    /// longer reports (let go during the drag) go up.
    fn release_keys_not_in(&mut self, keys: &[u32]) {
        let held: Vec<u8> = keys
            .iter()
            .filter_map(|k| k.checked_add(8).and_then(|k| u8::try_from(k).ok()))
            .collect();
        // each on the keyboard its press went to (`coreroute`)
        for (kc, to) in self.keys_held.take_if(|kc, _| !held.contains(&kc)) {
            self.type_key(kc, false, to);
        }
    }

    /// The deferred `wl_keyboard.leave` of the bridge's own drag, applied as
    /// the old leave arm did (the drag ended without an enter).
    fn apply_deferred_leave(&mut self) {
        if self.dnd_deferred_leave.take().is_none() {
            return;
        }
        // the XTest releases after the seat's input, and the seat's next
        // input after them (`seatroute`), as the leave arm does
        self.x_input_follows();
        // the machine's injected modifiers go first, so each is released
        // exactly once: `release_injected` removes them from keys_held, then
        // `release_keys` releases only what is left
        let cmds = self.dnd.release_injected();
        self.dnd_apply(cmds);
        self.release_keys();
        self.kbd_state.clear_held();
        // (mutter tells the next client its own modifiers)
        self.core_route.desktop_depressed(0);
        let had = self.keyboard_on;
        if let Some(w) = had
            && self.windows.get(&w).is_some_and(|s| s.present.is_some())
        {
            let _ = self.x.delete_property(w, self.atoms.emulated_mode);
        }
        self.focus_left = had.map(|w| (w, Instant::now()));
        self.keyboard_away = true;
        on_keyboard_leave(&mut self.keyboard_left, &mut self.keyboard_on);
        self.dismiss_menus();
    }

    /// Tells the DnD machine the modifiers the reverse keyboard holds (X
    /// modifier mask bits, the bridge's injected ones and the keys typed on
    /// the core keyboard for another client's grab left out) and button 2,
    /// so an X target over X sees GNOME's action as on its own Xwayland. The
    /// modifier map is cached, so this costs no X round trip: it runs at every
    /// key and button event and at the XdndSelection notify that arms a drag,
    /// whatever the machine's phase (the keys and the button held before the
    /// arm are the ones mutter's drag starts from, :816).
    fn dnd_sync_modifiers(&mut self) {
        let keys: Vec<u32> = self
            .keys_held
            .keys_on(coreroute::Device::Reverse)
            .filter(|kc| !self.injected_keys.iter().any(|(_, k)| k == kc))
            .map(|kc| u32::from(kc.saturating_sub(8)))
            .collect();
        let mask = kbdstate::latch_mask(&keys, &self.modmap);
        let button2 = self.buttons_down.contains(&2);
        let cmds = self.dnd.held(mask, button2);
        self.dnd_apply(cmds);
    }

    /// The real X modifier bit a mirrored modifier stands for.
    fn modifier_mask(which: super::dnd::Modifier) -> (u8, u8) {
        use super::dnd::Modifier;
        match which {
            Modifier::Shift => (1, 42),
            Modifier::Control => (4, 29),
            Modifier::Alt => (8, 56),
        }
    }

    /// XTest-presses or releases a modifier the DnD machine mirrors, on the
    /// first key of the reverse keyboard's cached modifier map (or the evdev
    /// fallback). A release takes every key the reverse keyboard holds that
    /// carries the real modifier with it, physical or injected, each on its
    /// own keycode.
    fn dnd_modifier(&mut self, which: super::dnd::Modifier, down: bool) {
        self.x_input_follows();
        let (mask, fallback) = Self::modifier_mask(which);
        let fallback = fallback + 8;
        if down {
            let kc = kbdstate::modifier_keycode_in(&self.modmap, mask).unwrap_or(fallback);
            if !self.keys_held.contains(kc) {
                self.keys_held.press(kc, coreroute::Device::Reverse);
            }
            if !self.injected_keys.iter().any(|(_, k)| *k == kc) {
                self.injected_keys.push((which, kc));
            }
            let _ = xtest::fake_input(&self.x, KEY_PRESS, kc, 0, self.root, 0, 0, 0);
        } else {
            // every key the reverse keyboard holds for this modifier goes
            // up, physical or injected, once each
            let modmap = &self.modmap;
            let real = |kc: u8| {
                kc.checked_sub(8).is_some_and(|evdev| {
                    kbdstate::latch_mask(&[u32::from(evdev)], modmap) & mask != 0
                })
            };
            let gone = self
                .keys_held
                .take_if(|kc, to| to == coreroute::Device::Reverse && real(kc));
            for &(kc, _) in &gone {
                let _ = xtest::fake_input(&self.x, KEY_RELEASE, kc, 0, self.root, 0, 0, 0);
            }
            self.injected_keys.retain(|(w, _)| *w != which);
            if !gone.is_empty() {
                let _ = self.x.flush();
            }
            return;
        }
        let _ = self.x.flush();
    }

    fn release_buttons(&mut self) {
        let was_held = !self.buttons_down.is_empty();
        self.synthetic_press.clear();
        let held = std::mem::take(&mut self.buttons_down);
        if self.seat_active() {
            // through the seat their presses went through (`seatroute`)
            self.seat_release(&held);
        } else {
            for b in held {
                // XTest refuses a button above the pointer's count (it would
                // only produce an X error); a held 11+ was never pressed there.
                if b <= self.devs.buttons {
                    let _ = xtest::fake_input(&self.x, BUTTON_RELEASE, b, 0, self.root, 0, 0, 0);
                }
            }
        }
        self.end_move();
        self.drop_drag_pointer();
        if was_held {
            self.tell_driver_pressed(None);
            let w = self.held_on.take();
            self.sync_held(w, false);
            // (the window goes to its place without the pointer, which is
            // leaving it)
            let on = self.pointer_on.take();
            self.first_place();
            self.pointer_on = on;
        }
        // (as `button`: the releases leave at once)
        let _ = self.x.flush();
    }

    /// Gives `w` the reverse keyboard the way an ICCCM window manager gives
    /// the keyboard (§4.1.7): focus input-taking windows, including globally
    /// active clients, and send WM_TAKE_FOCUS only when advertised. No Input
    /// windows (on-screen keyboards) leave the previous focus alone.
    fn focus_x(&mut self, w: Window) {
        if self.x_focus == Some(w) {
            return;
        }
        let (input, _) = self.hints(w);
        let (set, take) = focus_actions(input, &self.protocols(w), self.atoms.wm_take_focus);
        if set {
            self.x_focus = Some(w);
            let _ = self
                .x
                .xinput_xi_set_focus(w, x11rb::CURRENT_TIME, self.devs.keyboard);
        }
        if take {
            let ev = ClientMessageEvent::new(
                32,
                w,
                self.atoms.wm_protocols,
                [self.atoms.wm_take_focus, x11rb::CURRENT_TIME, 0, 0, 0],
            );
            let _ = self.x.send_event(false, w, EventMask::NO_EVENT, ev);
        }
    }

    /// No X window has the reverse keyboard (the desktop's keyboard is on a
    /// window that isn't ours): focus None, so the window that had it gets
    /// FocusOut and keys from engine-side XTest on this master go nowhere,
    /// as on Xwayland while a Wayland window is active.
    fn unfocus_x(&mut self) {
        let had = self.x_focus.take();
        crate::vlog!(
            "-showwindows: the desktop's keyboard left our windows; X focus None (was {had:#x?})"
        );
        let _ = self
            .x
            .xinput_xi_set_focus(x11rb::NONE, x11rb::CURRENT_TIME, self.devs.keyboard);
    }

    /// The reverse master's X cursor (the pointer is on shown windows only,
    /// so its cursor is theirs), as the desktop's cursor over them.
    fn update_cursor(&mut self) {
        let Ok(Ok(img)) = self.x.xfixes_get_cursor_image().map(|c| c.reply()) else {
            return;
        };
        let Some(c) = self.cursor.as_mut() else {
            return;
        };
        if img.cursor_serial == c.serial && c.serial != 0 {
            return;
        }
        c.serial = img.cursor_serial;
        let blank = blank_cursor(&img.cursor_image);
        if blank != c.blank {
            crate::vlog!(
                "-showwindows: the X cursor is {}",
                if blank { "blank" } else { "visible" }
            );
        }
        c.blank = blank;
        if !blank && img.width > 0 && img.height > 0 && img.width <= 256 && img.height <= 256 {
            c.image = Some(cursorimg::XCursor {
                width: img.width,
                height: img.height,
                xhot: img.xhot,
                yhot: img.yhot,
                pixels: img.cursor_image,
            });
            self.commit_cursor();
        }
        self.update_confine();
        if blank && self.lock.is_none() {
            // a warp while blank locks (see motion); so does a client's
            // confining pointer grab (relative mode), checked here and on
            // motion
            if let Some(w) = self.pointer_on
                && super::record::confining_grab()
            {
                crate::log!(
                    "-showwindows: the client hid the cursor and its pointer grab confines the pointer (relative mode): locking the desktop's pointer for relative motion"
                );
                self.lock_pointer(w, true);
            }
        } else if self.lock_ended(blank) {
            self.unlock();
        }
        self.apply_cursor();
    }

    /// Commits the last X cursor image to the cursor surface at S: buffer
    /// scale S and the hotspot at round(hotspot / S), the sprite mutter makes
    /// of GNOME's own Xwayland's cursor (`cursorimg`).
    fn commit_cursor(&mut self) {
        let scale = self.scale();
        let Some(c) = self.cursor.as_mut() else {
            return;
        };
        let Some(img) = c.image.as_ref() else {
            return;
        };
        let shm = self.shm.as_ref().expect("checked at start");
        let u = cursorimg::upload(img, scale, c.surface.version(), c.scale);
        let l = u.layout;
        let (w, h) = (l.width as usize, l.height as usize);
        let Ok(fd) = memfd(w * h * 4) else {
            return;
        };
        let file = std::fs::File::from(fd.try_clone().expect("memfd dup"));
        let _ = std::os::unix::fs::FileExt::write_all_at(&file, &u.bytes, 0);
        let pool = shm.create_pool(fd.as_fd(), (w * h * 4) as i32, &self.qh, ());
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            (w * 4) as i32,
            wl_shm::Format::Argb8888,
            &self.qh,
            (0, 9),
        );
        if let Some(s) = u.set_scale {
            // only sent when it changes: at S = 1 the wire is 0.3.0's
            c.surface.set_buffer_scale(s as i32);
            crate::vlog!(
                "-showwindows: X cursors at buffer scale {s} (was {})",
                c.scale
            );
            c.scale = s;
        }
        c.surface.attach(Some(&buffer), 0, 0);
        c.surface.damage_buffer(0, 0, w as i32, h as i32);
        c.surface.commit();
        if let Some((p, b)) = c.buffer.replace((pool, buffer)) {
            b.destroy();
            p.destroy();
        }
        c.hot = l.hot;
    }

    /// S changed under a shown cursor: the same X image at the new buffer
    /// scale (the desktop rescales GNOME's Xwayland cursor the same way,
    /// without a new X cursor).
    fn rescale_cursor(&mut self) {
        let scale = self.scale();
        let stale = self.cursor.as_ref().is_some_and(|c| {
            c.image.is_some() && cursorimg::stale(scale, c.surface.version(), c.scale)
        });
        if stale {
            self.commit_cursor();
            self.apply_cursor();
        }
    }

    fn apply_cursor(&self) {
        let (Some(p), Some(c)) = (self.pointer.as_ref(), self.cursor.as_ref()) else {
            return;
        };
        if self.pointer_on.is_none() || c.serial == 0 {
            return;
        }
        // on the frame, the frame's cursor stays (`update_edge_cursor`): an X
        // cursor change, or the pointer entering the surface right on the
        // frame, must not put the X client's cursor over a resize zone
        if self.edge_cursor.is_some() && self.cursor_shape.is_some() {
            return;
        }
        if c.blank {
            p.set_cursor(self.enter_serial, None, 0, 0);
        } else if c.buffer.is_some() {
            p.set_cursor(self.enter_serial, Some(&c.surface), c.hot.0, c.hot.1);
        }
    }

    // ---- the window sync with the desktop (winsync) ----

    /// S: X pixels = logical pixels x this, as the desktop's monitors made
    /// it (1 without the window sync or with HiDPI off).
    fn scale(&self) -> u32 {
        self.sync.as_ref().map_or(1, |s| s.scale)
    }

    /// The largest scale the desktop's monitors report (S when unknown): its
    /// fractional part decides whether the header needs an overlap row
    /// (`frame::header_overlap`).
    fn desktop_scale(&self) -> f64 {
        self.sync
            .as_ref()
            .and_then(|s| s.monitors.as_deref())
            .and_then(|m| m.iter().map(|m| m.scale).reduce(f64::max))
            .unwrap_or_else(|| f64::from(self.scale()))
    }

    /// The scale state of a surface shown now (`livescale`): each showing
    /// has its own number, so a fence sent for a window's earlier showing
    /// (unmapped and shown again within a round trip) retires nothing of it.
    fn next_scales(&mut self) -> livescale::SurfaceScale {
        self.showings = self.showings.wrapping_add(1);
        livescale::SurfaceScale::new(self.showings)
    }

    /// Sets the header painter's scale to S (`scale`); whether it changed.
    /// At a new scale the first header painted loads the title's glyphs at
    /// that size (at S=2 a run's first header took 3.6 ms against 0.8 ms
    /// for the next one, with the load-time warm-up at scale 1): one scratch
    /// header with the title font is painted at once, at the start or at the
    /// scale change, off any map's path (v_firstframe A4b).
    fn decor_scale(&mut self, scale: u32) -> bool {
        let want = f64::from(scale);
        let Some(p) = self.decor.as_mut() else {
            return false;
        };
        if (p.scale() - want).abs() <= 1e-6 {
            return false;
        }
        p.set_scale(want);
        p.warm(Some(&self.title_desc), self.text_scale);
        true
    }

    /// Publishes S through XSETTINGS/Xft.dpi and mirrors GNOME's live
    /// settings (theme, fonts, cursor, ...) as they change (M3/M4).
    fn update_settings(&mut self) {
        let scale = self.scale();
        // the tray's Activate/Scroll points and the extension's pointer are
        // logical; the icon and its XTest click are X pixels
        super::tray::set_scale(scale);
        // the X cursor is X pixels: its buffer scale follows S
        self.rescale_cursor();
        // the header painter draws in logical pixels into an X-pixel buffer:
        // keep its cairo transform at S, and repaint the headers when S moves
        if self.decor_scale(scale) {
            for sh in self.windows.values_mut() {
                if let Some(c) = sh.chrome.as_mut() {
                    c.drop_buffers();
                    c.dirty = true;
                    c.shadow_dirty = true;
                }
            }
        }
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        let mut done = settings.update(&self.x, scale);
        if done.is_ok() && super::sessiond::take_ended() {
            done = settings.script_ended(&self.x);
        }
        if let Err(e) = done {
            crate::warning!("-showwindows: can't update the desktop settings: {e}");
        }
    }

    /// What the window sync carries out now (`winsync::Reach`).
    fn reach(&self) -> winsync::Reach {
        self.sync.as_ref().map_or(winsync::Reach::default(), |s| {
            winsync::Reach::new(s.available, s.on)
        })
    }

    /// Window state syncs: the extension is there and compatible
    /// (`Sync::available`). Keep-above, attention, activation and the
    /// keyboard's window are told by tag and need no coordinates, so they do
    /// not wait for the layout to fit (winstate audit C1).
    fn state_synced(&self) -> bool {
        self.reach().state
    }

    /// Window state syncs and `w` is a shown toplevel.
    fn state_synced_toplevel(&self, w: Window) -> bool {
        self.state_synced() && self.is_toplevel(w)
    }

    /// xdg_activation_v1 is bound: activation and attention have a path that
    /// needs no window extension.
    fn activation_bound(&self) -> bool {
        self.activation.is_some()
    }

    /// `w` is a shown toplevel that xdg_activation can act on.
    fn activation_toplevel(&self, w: Window) -> bool {
        self.activation_bound() && self.is_toplevel(w)
    }

    /// The window extension has `no-focus` (`SetNoFocus`): a window that never takes the keyboard
    /// can keep a click from moving it.
    fn has_no_focus(&self) -> bool {
        self.sync.as_ref().is_some_and(|s| s.has("no-focus"))
    }

    /// The geometry sync is on: the extension is there and compatible, and
    /// the X screen holds the desktop's layout (`Sync::on`), so X positions
    /// are the desktop's.
    fn synced(&self) -> bool {
        self.reach().geometry
    }

    /// The geometry sync is on and `w` is a shown toplevel.
    fn synced_toplevel(&self, w: Window) -> bool {
        self.synced() && self.is_toplevel(w)
    }

    /// `w` is a shown toplevel.
    fn is_toplevel(&self, w: Window) -> bool {
        self.windows
            .get(&w)
            .is_some_and(|s| matches!(s.role, Role::Toplevel(_)))
    }

    /// Whether `w` never takes the keyboard: an override-redirect toplevel, or (with the extension's
    /// `no-focus`) a window whose WM_HINTS input is false and that has no WM_TAKE_FOCUS.
    fn no_focus_window(&self, w: Window) -> bool {
        self.windows.get(&w).is_some_and(|s| s.or_toplevel)
            || (self.has_no_focus() && self.takes_no_input(w))
    }

    /// `w`'s frame (`NONE` when unframed).
    fn frame_of(&self, w: Window) -> decor::FrameGeom {
        self.windows
            .get(&w)
            .map_or(decor::FrameGeom::NONE, |s| s.frame)
    }

    /// The user pressed a key or button on shown window `w`: remember the
    /// input with its application and compositor time (mutter's
    /// `last_user_time`); the paired X server time follows once the press is
    /// sent and its raw event is back (`presses`).
    fn input_on(&mut self, w: Option<Window>) {
        let Some(w) = w else {
            return;
        };
        let Some(app) = self.windows.get(&w).map(|s| s.client) else {
            return;
        };
        let c_ms = self.input_time;
        let x_ms = c_ms.wrapping_sub(self.x_offset.unwrap_or(0));
        self.last_input = Some(activation::Input { app, c_ms, x_ms });
    }

    /// The first button went down on, or the last came up from, shown
    /// window `w`: X is authoritative for its geometry while one is held.
    fn sync_held(&mut self, w: Option<Window>, held: bool) {
        let (Some(w), Some(sync)) = (w, self.sync.as_mut()) else {
            return;
        };
        if let Some(r) = sync.geo.button(w, held) {
            // the seat's input before goes first, as on XTest's one
            // connection: a release `release_buttons` sent through the seat
            // precedes the configure (`seatroute`)
            self.seat_barrier();
            self.apply_x(w, r);
            // the seat's press or release goes after the configure and its
            // synthetic ConfigureNotify, as XTest's did on this connection
            // (`seatroute`)
            self.x_requests_sent();
        }
    }

    /// A ConfigureNotify (of sequence number `seq`) of shown window `e.window`
    /// was handled: with the sync, a toplevel the client moved or resized
    /// itself goes to the desktop (coalesced, at most one MoveResize per
    /// frame), and a restack of its own goes through the raise gating.
    fn sync_x_configured(&mut self, e: &ConfigureNotifyEvent, seq: u64, restacked: bool) {
        let toplevel = self
            .windows
            .get(&e.window)
            .is_some_and(|s| matches!(s.role, Role::Toplevel(_)));
        let synced = self.synced();
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        if !toplevel {
            return;
        }
        let rect = winsync::outer_rect(e.x, e.y, e.width, e.height, e.border_width);
        if !synced {
            // kept current for the next resync; nothing else changes
            sync.geo.track(e.window, rect);
            return;
        }
        // our own restack (or one from before it, which it overrides); a later
        // one is the client's, and ours changed nothing (`own_restack`)
        let ours = restacked
            && match sync.stack_echo.get(&e.window) {
                Some(&sent) => {
                    if seq >= sent {
                        sync.stack_echo.remove(&e.window);
                    }
                    seq <= sent
                }
                None => false,
            };
        let back = sync
            .geo
            .x_configured(e.window, rect, seq, (self.commit_clock)());
        let pending = sync.geo.pending(e.window);
        if let Some(r) = back {
            self.apply_x(e.window, r);
        } else if pending {
            self.sync_kick(e.window);
        }
        if restacked && !ours {
            self.x_restacked(e.window);
        }
    }

    /// P2: the shown toplevels whose geometry changed since the last call
    /// lie wholly on the X screen: one moved or grown past its edge is moved
    /// back by the least that does it (`p2_fit`), as `fit` does for a window
    /// that is shown. The X screen's own bounds are all P2 knows (not the
    /// desktop's work area). A window the window sync keeps on the screen
    /// is the sync's; so is one whose client keeps putting it back
    /// (`P2_MOVES` times, until it is shown again).
    fn keep_on_screen(&mut self) {
        let mut seen: Vec<Window> = std::mem::take(&mut self.on_screen);
        seen.sort_unstable();
        seen.dedup();
        for w in seen {
            if !self.synced_toplevel(w) {
                self.put_back(w);
            }
        }
    }

    /// [`p2_fit`] on the X screen for shown window `w` at `pos` of `size`: a
    /// client-side-decorated window's own shadow may lie past the edge (a
    /// tiled one's does), as its X window does on GNOME's own Xwayland.
    fn p2_fit_visible(&self, w: Window, pos: (i32, i32), size: (i32, i32)) -> Option<(i32, i32)> {
        let csd = decor::FrameGeom::client_side(self.frame_x(self.frame_of(w)).csd);
        let (x, y, vw, vh) = csd.window_rect(pos.0, pos.1, size.0, size.1);
        let screen = (i32::from(self.screen.0), i32::from(self.screen.1));
        let (nx, ny) = p2_fit((x, y), (vw, vh), screen)?;
        let (nx, ny, _, _) = csd.window_content_rect(nx, ny, vw, vh);
        Some((nx, ny))
    }

    /// P2: moves shown toplevel `w` back on the X screen if it is off it.
    fn put_back(&mut self, w: Window) {
        let (sw, sh) = (i32::from(self.screen.0), i32::from(self.screen.1));
        match self.windows.get(&w) {
            Some(s) if matches!(s.role, Role::Toplevel(_)) && s.p2_moves < P2_MOVES => {}
            _ => return,
        }
        let Ok(g) = self
            .x
            .get_geometry(w)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            return;
        };
        let b = i32::from(g.border_width);
        let (x, y) = (i32::from(g.x), i32::from(g.y));
        let size = (i32::from(g.width) + 2 * b, i32::from(g.height) + 2 * b);
        let Some((nx, ny)) = self.p2_fit_visible(w, (x, y), size) else {
            return;
        };
        if let Some(s) = self.windows.get_mut(&w) {
            s.p2_moves += 1;
            // (its ConfigureNotify is not the client's: `shadow_first`)
            s.at = (nx as i16, ny as i16);
        }
        crate::log!(
            "-showwindows: {w:#x} at {x},{y} {}x{} reaches past the {sw}x{sh} X screen: moved to {nx},{ny}",
            size.0,
            size.1
        );
        let _ = self
            .x
            .configure_window(w, &ConfigureWindowAux::new().x(nx).y(ny));
    }

    /// Configures X window `w` to `r` for the desktop (its move, a clamp, a
    /// resync), sends the synthetic ConfigureNotify an X window manager
    /// sends (ICCCM 4.1.5), and tells the sync it was ours.
    fn apply_x(&mut self, w: Window, r: Rect) {
        if !self.synced_toplevel(w) {
            return;
        }
        // an emulated mode: the game's window is its own size (the client's
        // 1024x768), not the fullscreen monitor; the desktop's geometry must
        // not resize it back
        if self.windows.get(&w).is_some_and(|s| s.present.is_some()) {
            return;
        }
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        let border = s.border;
        let size = (i32::from(s.width), i32::from(s.height));
        let (iw, ih) = winsync::inner_size(r.w, r.h, border);
        let (iw, ih) = (iw.min(u32::from(MAX_SIDE)), ih.min(u32::from(MAX_SIDE)));
        let mut aux = ConfigureWindowAux::new().x(r.x).y(r.y);
        let resize = (r.w, r.h) != size;
        if resize {
            aux = aux.width(iw).height(ih);
        }
        // A move only: the synthetic ConfigureNotify must carry the size the
        // X window has, not the one we last heard of. No window manager
        // redirects a client's own resize here, so it may have resized itself
        // since (GTK does as soon as XSETTINGS' scale changes, while the
        // desktop moves the window for the new layout), and GTK takes a
        // stale size in a synthetic event as its own: at 2 -> 1 its next
        // scale change then doubled it twice. The server grab keeps any
        // client's resize from coming between the size we read and the event.
        let grabbed = !resize && self.x.grab_server().is_ok();
        let seq = match self.x.configure_window(w, &aux) {
            Ok(c) => c.sequence_number(),
            Err(e) => {
                if grabbed {
                    let _ = self.x.ungrab_server();
                    let _ = self.x.flush();
                }
                crate::vlog!("-showwindows: can't configure {w:#x}: {e}");
                return;
            }
        };
        let (iw, ih) = if grabbed {
            self.x
                .get_geometry(w)
                .ok()
                .and_then(|c| c.reply().ok())
                .map_or((iw, ih), |g| (u32::from(g.width), u32::from(g.height)))
        } else {
            (iw, ih)
        };
        let ev = synthetic_configure(w, r.x, r.y, iw, ih, border);
        let _ = self.x.send_event(false, w, EventMask::STRUCTURE_NOTIFY, ev);
        if grabbed {
            let _ = self.x.ungrab_server();
            // out now: the grab holds every other X client until the server
            // reads the ungrab, and buffered it waited for the next reply or
            // the end of the main-loop turn (header painting, the Wayland
            // dispatch)
            let _ = self.x.flush();
        }
        // what X has now (outer size: the border included)
        let b = 2 * i32::from(border);
        let r = Rect::new(r.x, r.y, iw as i32 + b, ih as i32 + b);
        if let Some(sync) = self.sync.as_mut() {
            sync.geo.x_sent(w, r, seq);
        }
        crate::vlog!(
            "-showwindows: {w:#x} follows the desktop: {}x{}+{}+{}",
            r.w,
            r.h,
            r.x,
            r.y
        );
    }

    /// The pointer on `w` maps from where the desktop has it
    /// (`winsync::pointer_origin`).
    fn set_origin(&mut self, w: Window) {
        let desk = self
            .sync
            .as_ref()
            .and_then(|s| s.geo.desk(w).map(|d| s.geo.space().to_x(d)));
        if let Some(s) = self.windows.get_mut(&w)
            && matches!(s.role, Role::Toplevel(_))
        {
            (s.x, s.y) = winsync::pointer_origin(desk, s.at);
        }
    }

    /// The reply to a MoveResize of a held self-drag's window: the drag
    /// takes its origin, and a frame callback committed now tells when the
    /// window has been laid out there (`DragMark`).
    fn drag_applied(&mut self, w: Window, requested: Rect, applied: Rect) {
        let Some(d) = self.drag.as_mut().filter(|d| d.window == w) else {
            return;
        };
        let Some(origin) = d.pointer.applied(
            (requested.x, requested.y),
            (applied.x, applied.y),
            Instant::now(),
        ) else {
            return;
        };
        let mark = DragMark { drag: d.id, origin };
        if let Some(s) = self.windows.get(&w)
            && s.configured
        {
            s.surface.frame(&self.qh, mark);
            s.surface.commit();
        }
    }

    /// Tells the extension the opacity `w` maps with, before the surface's
    /// first commit, when the extension has `opacity`.
    fn opacity_at_map(&mut self, w: Window, opacity: u8) {
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        if !sync.has("opacity") {
            return;
        }
        sync.tell(Request::SetOpacity { xid: w, opacity });
        sync.opacity_sent.insert(w, opacity);
        sync.opacity_sent_at.insert(w, Instant::now());
        crate::vlog!("-showwindows: {w:#x} opacity {opacity}/255");
    }

    /// Tells the extension `w`'s opacity now, when it changed since the
    /// last one told.
    fn opacity_now(&mut self, w: Window) {
        let Some(opacity) = self.windows.get(&w).map(|s| s.opacity) else {
            return;
        };
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        if !sync.has("opacity") || sync.opacity_sent.get(&w) == Some(&opacity) {
            return;
        }
        sync.tell(Request::SetOpacity { xid: w, opacity });
        sync.opacity_sent.insert(w, opacity);
        sync.opacity_sent_at.insert(w, Instant::now());
        sync.opacity_due.remove(&w);
        crate::vlog!("-showwindows: {w:#x} opacity {opacity}/255");
    }

    /// `w`'s opacity changed: it goes now, or at its frame's pacing time (at
    /// most one update per window per frame, `winsync::send_due`).
    fn opacity_kick(&mut self, w: Window) {
        let now = Instant::now();
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        if !sync.has("opacity") {
            return;
        }
        match winsync::send_due(None, sync.opacity_sent_at.get(&w).copied(), now) {
            Due::Now => self.opacity_now(w),
            Due::At(t) => {
                sync.opacity_due.entry(w).or_insert(t);
            }
            Due::Frame => {}
        }
    }

    /// `w`'s `_NET_WM_WINDOW_OPACITY` changed: read it and tell the
    /// extension when it differs from what was told.
    fn refresh_opacity(&mut self, w: Window) {
        let opacity = wmstate::opacity_u8(self.window_opacity(w));
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if s.opacity == opacity {
            return;
        }
        s.opacity = opacity;
        self.opacity_kick(w);
    }

    /// A MoveResize of `w` waits: it goes now, with the frame callback of the
    /// commit in flight, or at its pacing time (`winsync::send_due`).
    fn sync_kick(&mut self, w: Window) {
        let frame_wait = self
            .windows
            .get(&w)
            .filter(|s| self.throttle && s.frame_pending)
            .and_then(|s| s.committed_at);
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        match winsync::send_due(frame_wait, sync.sent_at.get(&w).copied(), Instant::now()) {
            Due::Now => self.sync_send(w),
            Due::Frame => {
                // with the frame callback, or when it is late (the window
                // was hidden right after its commit): no move waits forever
                if let Some(t) = frame_wait {
                    sync.due.entry(w).or_insert(t + winsync::STALE_FRAME);
                }
            }
            Due::At(t) => {
                sync.due.entry(w).or_insert(t);
            }
        }
    }

    /// `w`'s frame callback (or pacing time) came: its coalesced
    /// MoveResize, if one waits.
    fn sync_send(&mut self, w: Window) {
        let synced = self.synced();
        let f = self.frame_of(w);
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        sync.due.remove(&w);
        // an emulated mode's X window is the client's mode, not the desktop
        // geometry: do not make the desktop follow it
        if self.windows.get(&w).is_some_and(|s| s.present.is_some()) {
            return;
        }
        // nothing goes before the desktop has shown the window: its first
        // report places it (where it was asked to open, or where GNOME puts
        // it) and X follows that
        if !synced || sync.geo.desk(w).is_none() {
            return;
        }
        if let Some(mr) = sync.geo.frame(w) {
            // winsync works in content coordinates; the extension's
            // MoveResize is the xdg window geometry (the visible frame)
            let (sx, sy, sw, sh) = f.window_rect(mr.rect.x, mr.rect.y, mr.rect.w, mr.rect.h);
            sync.tell(Request::MoveResize {
                xid: w,
                rect: Rect::new(sx, sy, sw, sh),
                flags: mr.flags,
            });
            sync.sent_at.insert(w, Instant::now());
            if let Some(d) = self.drag.as_mut().filter(|d| d.window == w) {
                d.pointer.sent((mr.rect.x, mr.rect.y), monotonic_ms());
            }
            crate::vlog!(
                "-showwindows: {w:#x} moved itself: the desktop follows to {}x{}+{}+{} (flags {:#x})",
                mr.rect.w,
                mr.rect.h,
                mr.rect.x,
                mr.rect.y,
                mr.flags
            );
        }
    }

    /// `_NET_WM_SYNC_REQUEST_COUNTER` of `w`: `None` when the property is
    /// not there (or not a CARDINAL list), as mutter's
    /// `META_PROP_VALUE_INVALID`.
    fn sync_counters(&self, w: Window) -> Option<Vec<u32>> {
        self.x
            .get_property(
                false,
                w,
                self.atoms.net_wm_sync_request_counter,
                AtomEnum::CARDINAL,
                0,
                64,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect::<Vec<u32>>()))
    }

    /// The counter's value (`QueryCounter`), or `None` for a dead counter.
    fn sync_query_counter(&self, counter: u32) -> Option<u64> {
        let r = x11rb::protocol::sync::query_counter(&self.x, counter)
            .ok()?
            .reply()
            .ok()?;
        let v = r.counter_value;
        Some(u64::from(v.lo) | (u64::from(v.hi as u32) << 32))
    }

    /// mutter's alarm on `counter` (relative 1, positive comparison, delta 1,
    /// events on), checked: `None` when the X server refused it.
    fn sync_create_alarm(&self, counter: u32) -> Option<u32> {
        use x11rb::protocol::sync::{self, CreateAlarmAux, Int64, TESTTYPE, VALUETYPE};
        let id = self.x.generate_id().ok()?;
        let aux = CreateAlarmAux {
            counter: Some(counter),
            value_type: Some(VALUETYPE::RELATIVE),
            value: Some(Int64 { hi: 0, lo: 1 }),
            test_type: Some(TESTTYPE::POSITIVE_COMPARISON),
            delta: Some(Int64 { hi: 0, lo: 1 }),
            events: Some(1),
        };
        sync::create_alarm(&self.x, id, &aux).ok()?.check().ok()?;
        Some(id)
    }

    fn sync_destroy_alarm(&self, alarm: u32) {
        let _ = x11rb::protocol::sync::destroy_alarm(&self.x, alarm);
    }

    /// The counter property of `w` as it is now: at show (`show`, mutter's
    /// `LOAD_INIT`, for toplevels and override-redirect windows alike) and
    /// on change. The old alarm goes first (mutter's `set_counter`).
    ///
    /// An extended counter gets its alarm at once and then its value from
    /// `QueryCounter` (mutter queries first: it manages the window before its
    /// map, the bridge shows it at its MapNotify, when its client may be
    /// drawing already; a write between a query and a later alarm would be
    /// lost, and an odd value kept would freeze the window for good). Both
    /// are checked: a dead counter or a refused alarm leaves the window with
    /// no counter and no alarm, with one log line. A basic counter gets its
    /// alarm at the first interactive resize (`framesync_request`), as
    /// mutter's `grab_op_began`. A property that went away keeps the counter
    /// (mutter ignores an invalid value); an empty one is no counter.
    ///
    /// At show, an extended window that is not frozen queues a frame for its
    /// current value, which the frame-message timer sends at once (mutter's
    /// `constructed`: the new actor is on no stage view yet). A window that
    /// was mapped and not shown until now (`unshown`) leaves that model
    /// first: its alarm goes, and the shown window's alarm and value are
    /// read as here.
    fn framesync_read(&mut self, w: Window, show: bool) {
        if show {
            self.unshown_drop(w);
        }
        if self.sync_ext.is_none() || !self.windows.contains_key(&w) {
            return;
        }
        let counters = match self.sync_counters(w) {
            Some(c) => c,
            None if show => Vec::new(),
            None => return,
        };
        let now = (self.commit_clock)();
        let old = self.windows.get_mut(&w).and_then(|s| {
            let a = s.frame_sync.alarm();
            s.frame_sync.set_alarm(None);
            s.frame_sync.set_counters(&counters);
            a
        });
        if let Some(a) = old {
            self.sync_destroy_alarm(a);
        }
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        let (Some(mode), Some(counter)) = (s.frame_sync.mode(), s.frame_sync.counter()) else {
            return;
        };
        let mut answered = false;
        if mode == framesync::Mode::Extended {
            let alarm = self.sync_create_alarm(counter);
            let value = alarm.and_then(|_| self.sync_query_counter(counter));
            let Some(s) = self.windows.get_mut(&w) else {
                return;
            };
            match (alarm, value) {
                (Some(a), Some(v)) => {
                    s.frame_sync.set_alarm(Some(a));
                    answered = s.frame_sync.queried(v, now).answered;
                }
                (a, _) => {
                    s.frame_sync.drop_counter();
                    crate::vlog!(
                        "-showwindows: {w:#x}'s sync counter {counter:#x} {}: no frame sync",
                        if a.is_some() {
                            "cannot be queried"
                        } else {
                            "takes no alarm"
                        }
                    );
                    if let Some(a) = a {
                        self.sync_destroy_alarm(a);
                    }
                    return;
                }
            }
        }
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        crate::vlog!(
            "-showwindows: {w:#x} has the sync counter {counter:#x} ({}), value {}",
            if mode == framesync::Mode::Extended {
                "extended"
            } else {
                "basic"
            },
            s.frame_sync.serial()
        );
        if answered {
            // the re-read value is the answer the old alarm would have given:
            // the request's hold ends at once
            crate::vlog!("-showwindows: {w:#x}'s sync counter answers its request on a re-read");
            s.commit_hold.answered();
            s.dirty = true;
        }
        if show {
            if s.frame_sync.queue_at_show() {
                s.frame_sync.arm_timer(now);
            }
            if s.frame_sync.odd_freeze_to_log(now, true) {
                crate::log!(
                    "-showwindows: {w:#x} is frozen by an odd sync counter, as mutter: no frame of it is shown until the client writes an even value"
                );
            }
        }
        if answered {
            self.paint(w);
        }
    }

    /// Send `_NET_WM_SYNC_REQUEST` for `w`; returns its wait value. mutter's
    /// `send_request` (meta-sync-counter.c): a ClientMessage of type
    /// `WM_PROTOCOLS` with data[0] the request atom (GTK 3 and Qt answer it
    /// only in their WM_PROTOCOLS handler), sent to the client window with
    /// propagate false and an empty mask; data[1] the X time, 0 as measured
    /// on GNOME's own Xwayland; then the wait value's low and high words and
    /// 1 for an extended counter. A basic counter's first request sets the
    /// counter to 0 and makes its alarm first (mutter's `create_sync_alarm`
    /// at the first interactive resize; the alarm is kept until the window
    /// is hidden or its property changes), so the bridge's serial and the X
    /// counter agree.
    fn framesync_request(&mut self, w: Window, now: Instant) -> Option<u64> {
        self.sync_ext?;
        let s = self.windows.get(&w)?;
        let (mode, counter) = (s.frame_sync.mode()?, s.frame_sync.counter()?);
        if mode == framesync::Mode::Basic && s.frame_sync.alarm().is_none() {
            use x11rb::protocol::sync::{self, Int64};
            let zeroed = sync::set_counter(&self.x, counter, Int64 { hi: 0, lo: 0 })
                .ok()
                .and_then(|c| c.check().ok())
                .is_some();
            let alarm = if zeroed {
                self.sync_create_alarm(counter)
            } else {
                None
            };
            let s = self.windows.get_mut(&w)?;
            match alarm {
                Some(a) => {
                    s.frame_sync.set_alarm(Some(a));
                    s.frame_sync.update_serial(0, now);
                }
                None => {
                    s.frame_sync.drop_counter();
                    crate::vlog!(
                        "-showwindows: {w:#x}'s sync counter {counter:#x} cannot be set or take an alarm: no frame sync"
                    );
                    return None;
                }
            }
        }
        let extended = mode == framesync::Mode::Extended;
        let wait = self.windows.get_mut(&w)?.frame_sync.request(now)?;
        let ev = x11rb::protocol::xproto::ClientMessageEvent::new(
            32,
            w,
            self.atoms.wm_protocols,
            [
                self.atoms.net_wm_sync_request,
                0,
                lo32(wait),
                hi32(wait),
                u32::from(extended),
            ],
        );
        if let Err(e) = self.x.send_event(false, w, EventMask::NO_EVENT, ev) {
            crate::vlog!("-showwindows: can't send {w:#x} a sync request: {e}");
        }
        crate::vlog!(
            "-showwindows: {w:#x} sync request: wait {wait} ({})",
            if extended { "extended" } else { "basic" }
        );
        Some(wait)
    }

    /// An `AlarmNotify`: the client wrote its counter.
    fn framesync_alarm(&mut self, ev: x11rb::protocol::sync::AlarmNotifyEvent) {
        let alarm = ev.alarm;
        let value = u64::from(ev.counter_value.lo) | (u64::from(ev.counter_value.hi as u32) << 32);
        let Some(w) = self
            .windows
            .iter()
            .find_map(|(w, s)| (s.frame_sync.alarm() == Some(alarm)).then_some(*w))
        else {
            // a window the bridge does not show, or a destroyed alarm's last
            // (Destroyed) notification
            self.unshown_alarm(alarm, value);
            return;
        };
        let now = (self.commit_clock)();
        // (before the paint below: the frame is drawn with the new shadow)
        self.shadow_due(w);
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let a = s.frame_sync.alarm_notify(value, now);
        if a.answered {
            crate::vlog!("-showwindows: {w:#x} sync request answered: counter {value}");
            s.commit_hold.answered();
            // the counter says the client drew at the new size: the window
            // commits now, whether its drawing damaged it or not
            s.dirty = true;
        }
        if a.frame.is_some() {
            self.framesync_queued(w, now);
        }
        // an answer, an even value after an odd one: the window thaws now
        self.paint(w);
        // a drag resize held while the counter froze the window again goes
        // after that paint (`framesync_release`), as mutter's after_paint of
        // the paint the thaw makes at once sends it (`no_delay_frame` for
        // the odd-then-even write, meta-sync-counter.c:287-291, 311-316, and
        // `schedule_update_now`, meta-window-actor-x11.c:316-333)
        if self
            .windows
            .get_mut(&w)
            .is_some_and(|s| s.frame_sync.take_held_release())
        {
            crate::vlog!(
                "-showwindows: {w:#x} thawed: the drag resize the sync request held back goes"
            );
            self.framesync_send_deferred(w);
        }
    }

    /// A frame was queued: which commit shows it. mutter queues a redraw of
    /// the window and sends `FRAME_DRAWN` after the paint; the bridge's
    /// paint is the commit carrying the frame and the compositor's frame
    /// callback of it. A frame no frame callback can follow (a suspended
    /// window, or none asked for: `XWLBRIDGE_SHOW_NOTHROTTLE`) goes by the
    /// frame-message timer, as an obscured window's on mutter.
    fn framesync_queued(&mut self, w: Window, now: Instant) {
        let throttle = self.throttle;
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if s.frame_sync.timer_armed() {
            return;
        }
        if s.suspended || !throttle {
            s.frame_sync.arm_timer(now);
            return;
        }
        // its drawing came before the counter write: with nothing to copy
        // since the commit in flight, that commit showed the frame
        if !s.dirty && s.frame_sync.carry_inflight(now) {
            return;
        }
        // the next commit carries it (with nothing new to copy it is still
        // made, as mutter queues a full redraw for a frame without damage)
        s.dirty = true;
    }

    /// After a paint of `w`: queued frames no commit carried and none in
    /// flight will (the bridge holds or freezes the window, or it cannot be
    /// shown) go by the frame-message timer: at the compositor's next
    /// refresh for a shown window the bridge itself holds (mutter paints the
    /// frozen actor and sends `FRAME_DRAWN` after that paint), else at the
    /// last `FRAME_DRAWN` + 6 refresh intervals, as mutter's timer for an
    /// obscured window or one on no stage view. Frames before the window's
    /// first commit wait for it (R sent them after its first paint).
    fn framesync_unshown(&mut self, w: Window) {
        let throttle = self.throttle;
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let fs = &mut s.frame_sync;
        if !fs.unassigned() || fs.timer_armed() {
            return;
        }
        let now = (self.commit_clock)();
        if fs.inflight().is_some() {
            // the paint after the callback of the commit in flight carries
            // them, unless that callback does not come
            fs.expect_callback(now);
        } else if throttle && s.frames == 0 && !s.suspended {
            // the window's first commit carries them (bounded: `commithold`'s
            // first frame); on R such a frame's FRAME_DRAWN came after the
            // first paint, with that paint's timings
        } else if throttle && !s.suspended && fs.is_shown() {
            fs.arm_timer_next_refresh(now);
        } else {
            fs.arm_timer(now);
        }
    }

    /// The frame callback of `w`'s commit in flight came (before the paint
    /// it allows): `_NET_WM_FRAME_DRAWN` for every frame that commit or an
    /// earlier one carried, with mutter's t of now (`do_send_frame_drawn`),
    /// their `FRAME_TIMINGS` when the presentation came first or there is no
    /// wp_presentation, and the drag resize waiting for the commit of the
    /// answered frame (mutter's after_paint -> `check_update_resize`).
    fn framesync_frame_done(&mut self, w: Window) {
        let presentation = self.presentation.is_some();
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let now = (self.commit_clock)();
        let t = framesync::frame_time(monotonic_ns().map_or(0, |ns| ns / 1000));
        let (drawn, release) = s.frame_sync.frame_done(now, t, presentation);
        for (serial, presented) in drawn {
            self.framesync_frame_drawn(w, serial, t);
            match presented {
                Some(p) => self.framesync_timings(w, serial, t, p),
                None if !presentation => self.framesync_timings(w, serial, t, None),
                None => {}
            }
        }
        if release {
            self.framesync_release(w);
        }
    }

    /// The drag step held back for the answered frame may go (that frame's
    /// commit was painted, its callback did not come in time, or the
    /// request aged out), unless the counter waits again: the client wrote
    /// an odd value since, or one below the wait. mutter's
    /// `check_update_resize` returns while `meta_sync_counter_is_waiting`
    /// (window-x11.c:4428-4443, meta-sync-counter.c:333-344), and its next
    /// after_paint, which only a thawed window gets, sends the step: the
    /// paint the even write makes at once (the odd-then-even write is
    /// mutter's `no_delay_frame`). Here `framesync_alarm` sends it right
    /// after its paint at the write that thaws the window
    /// (`take_held_release`).
    fn framesync_release(&mut self, w: Window) {
        if let Some(s) = self.windows.get_mut(&w)
            && s.deferred_resize.is_some()
            && s.frame_sync.frozen()
        {
            s.frame_sync.hold_release();
            crate::vlog!(
                "-showwindows: {w:#x} the drag resize the sync request held back waits: its counter freezes the window again"
            );
            return;
        }
        self.framesync_send_deferred(w);
    }

    fn framesync_frame_drawn(&self, w: Window, serial: u64, t: u64) {
        let d = framesync::frame_drawn(serial, t);
        let ev = x11rb::protocol::xproto::ClientMessageEvent::new(
            32,
            w,
            self.atoms.net_wm_frame_drawn,
            [d[0], d[1], d[2], d[3], 0],
        );
        let _ = self.x.send_event(false, w, EventMask::NO_EVENT, ev);
    }

    fn framesync_timings(&self, w: Window, serial: u64, t: u64, p: framesync::Presented) {
        let ev = x11rb::protocol::xproto::ClientMessageEvent::new(
            32,
            w,
            self.atoms.net_wm_frame_timings,
            framesync::frame_timings(serial, t, p),
        );
        let _ = self.x.send_event(false, w, EventMask::NO_EVENT, ev);
    }

    /// The presentation feedback of `w`'s commit numbered `id` (`None`:
    /// discarded): `FRAME_TIMINGS` for its frames whose `FRAME_DRAWN` went,
    /// once per frame (mutter's `complete_frame`).
    fn framesync_presented(&mut self, w: Window, id: u64, p: framesync::Presented) {
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        for (serial, t) in s.frame_sync.presented(id, p) {
            self.framesync_timings(w, serial, t, p);
        }
    }

    /// The drag configure a sync request held back goes now: X gets its size
    /// (with its own request, unless the alarm is disabled), computed from
    /// the window as it is now, as mutter's `check_update_resize` resizes to
    /// the newest pointer position.
    fn framesync_send_deferred(&mut self, w: Window) {
        let Some(c) = self
            .windows
            .get_mut(&w)
            .and_then(|s| s.deferred_resize.take())
        else {
            return;
        };
        crate::vlog!(
            "-showwindows: {w:#x} the drag resize the sync request held back goes: {}x{}",
            c.size.0,
            c.size.1
        );
        let resized = self.configure_size(&c, true);
        if let Some(s) = self.windows.get_mut(&w) {
            match resized {
                Some(seq) => s.ack.resizing(seq),
                None => s.ack.undeferred(),
            }
        }
    }

    /// The 1 s bound of sync requests, the frame-message timers and the log
    /// of an odd freeze. An unanswered request disables the alarm and thaws
    /// the window (mutter's `sync_request_timeout`); the drag resize it held
    /// back goes then, without a request. Due frame messages go as mutter's
    /// `finish_incomplete` sends them: `FRAME_DRAWN`, then `FRAME_TIMINGS`
    /// with no presentation and no refresh interval.
    fn framesync_tick(&mut self) {
        if self.sync_ext.is_none() {
            return;
        }
        let now = (self.commit_clock)();
        self.unshown_tick(now);
        self.shadows_due();
        let due: Vec<Window> = self
            .windows
            .iter()
            .filter(|(_, s)| {
                let f = &s.frame_sync;
                f.remaining(now).is_some_and(|r| r.is_zero())
                    || f.frame_deadline().is_some_and(|d| now >= d)
                    || f.odd_log_due().is_some_and(|d| now >= d)
            })
            .map(|(w, _)| *w)
            .collect();
        for w in due {
            let Some(s) = self.windows.get_mut(&w) else {
                continue;
            };
            let timed_out = s.frame_sync.timeout(now);
            if timed_out {
                s.frame_sync.clear_release();
                s.dirty = true;
            }
            let frames = s.frame_sync.frames_due(now);
            if s.frame_sync.odd_freeze_to_log(now, false) {
                crate::log!(
                    "-showwindows: {w:#x} is frozen by an odd sync counter, as mutter: no frame of it is shown until the client writes an even value"
                );
            }
            if timed_out {
                crate::vlog!(
                    "-showwindows: {w:#x} sync request timed out after 1 s: the window thaws"
                );
                self.framesync_release(w);
            }
            if let Some((serials, release)) = frames {
                let t = framesync::frame_time(monotonic_ns().map_or(0, |ns| ns / 1000));
                for serial in serials {
                    self.framesync_frame_drawn(w, serial, t);
                    self.framesync_timings(w, serial, t, None);
                }
                if release {
                    self.framesync_release(w);
                }
            }
        }
    }

    /// Size limits that waited long enough for the size they leave out
    /// (`limits`) go to the desktop with a commit of their own, which the pass
    /// over the dirty windows makes as soon as the window may commit.
    fn limits_tick(&mut self) {
        let now = (self.commit_clock)();
        for s in self.windows.values_mut() {
            if s.limits.time_out(now) {
                s.dirty = true;
            }
        }
    }

    /// How long the main loop may sleep before a commit hold's bound passes:
    /// a client that never draws still gets its frame (at most 100 ms after
    /// a configure, or 250 ms for a new window's first frame), and before a
    /// sync request's 1 s bound, a frame-message timer or the log of an odd
    /// freeze is due (`framesync_tick`).
    ///
    /// A suspended window's hold is skipped: `try_paint` returns before
    /// [`CommitHold::blocked`] while it is suspended (`suspended`), so the
    /// hold cannot end and its expired bound would otherwise be a `Some(0)`
    /// every turn and keep the loop awake. The hold is re-evaluated when the
    /// window is unsuspended (`try_paint` calls `blocked` then), exactly as
    /// for a window that is not suspended. So is the hold of a child whose
    /// first frame waits for a suspended parent's (`behind_a_wait`).
    ///
    /// The hold of a window behind a sync counter's freeze, or behind
    /// another wait of `try_paint`'s before [`CommitHold::blocked`] that can
    /// outlast it, is skipped ([`State::behind_a_wait`]): the hold cannot
    /// end meanwhile, and its expired bound would otherwise be a `Some(0)`
    /// every turn and keep the loop awake (an odd counter has no time limit;
    /// a pre-map maximise's axes wait up to 500 ms, past the first frame's
    /// 250 ms). The hold is looked at again when the wait ends: for a freeze,
    /// `framesync_alarm` paints at the even write or the answer, a request's
    /// timeout (`framesync_tick`) marks the window dirty for the paint after
    /// it; a first frame is dirty until it is committed, so the dirty pass
    /// after the configure, the answer or the bound that ends its wait
    /// (`axes_due`, whose bound is `axes_timeout_ms`'s) paints it, and a
    /// child waiting for that first frame is painted with the dirty windows
    /// after it. The frame-sync deadlines below count for every window,
    /// frozen and suspended ones included: the request's 1 s bound, the
    /// frame-message timer, the odd freeze's log and a changed shadow that
    /// waits for its client's frame are what end a freeze or are due during
    /// one. So does the frame-message timer of each window
    /// the bridge does not show (`unshown`), which has nothing else, and the
    /// 50 ms bound of an invisible first commit whose frame callback has not
    /// come (`frame::Blank::deadline`, v_frozendialog): the transient that
    /// waits for it goes then. So does the time a window an odd value froze
    /// before its first frame is to be placed with an invisible first commit
    /// (`frame::place_due`, v_frozenmap), and the time such a commit waits at
    /// most for the X size its frame is made for (`frame::sized_by`).
    ///
    /// These last three count until a pass over the dirty windows started at or
    /// after them (`dirty_pass`), not until the clock read here passed them:
    /// the pass tries a window before the rest of the turn's work, and one
    /// tried just before its time would then have nothing to wake the loop
    /// for it. The next pass has tried it, so a passed one is a timeout of 0
    /// for one turn at most: a window that could not be placed then (no
    /// configure yet, X being resized, its parent not shown) is by the event
    /// that ends its wait.
    fn commit_timeout_ms(&self) -> Option<i32> {
        let now = (self.commit_clock)();
        let until = |d: Instant| d.saturating_duration_since(now);
        let holds = self
            .windows
            .values()
            .filter(|s| !self.behind_a_wait(s))
            .filter_map(|s| s.commit_hold.remaining(now));
        let frame_sync = self.windows.values().flat_map(|s| {
            let f = &s.frame_sync;
            f.remaining(now)
                .into_iter()
                .chain(f.frame_deadline().map(until))
                .chain(f.odd_log_due().map(until))
                .chain(s.shadow_due.map(until))
        });
        // (`limits_tick` ends these whatever else the window waits for)
        let limits = self.windows.values().filter_map(|s| s.limits.left(now));
        // the frame-message timers of the windows the bridge does not show
        let unshown = self.unshown_deadline().map(until);
        // the invisible first commits not on screen yet, and the windows
        // still frozen without a frame to be placed
        let blanks = self
            .windows
            .values()
            .filter_map(|s| s.blank.as_ref())
            .filter_map(frame::Blank::deadline);
        let placed = self.windows.values().filter_map(frame::place_due);
        // and those whose invisible commit waits for X to have a size
        let sized = self.windows.values().filter_map(frame::sized_by);
        let untried = blanks
            .chain(placed)
            .chain(sized)
            .filter(|due| self.dirty_pass.is_none_or(|pass| pass < *due))
            .map(until);
        let us = holds
            .chain(frame_sync)
            .chain(limits)
            .chain(unshown)
            .chain(untried)
            .min()?
            .as_micros();
        Some(us.div_ceil(1000).min(1000) as i32)
    }

    /// `s`'s `try_paint` returns before [`CommitHold::blocked`] for a wait
    /// whose end wakes the main loop, so its hold's bound is no poll
    /// deadline: it is suspended (the configure that unsuspends it), its
    /// sync counter freezes it (`FrameSync::frozen`: the alarm's write, or
    /// the request's bound), its first frame waits for the configure that
    /// carries a pre-map maximise's axes (`Shown::first_axes`: that
    /// configure, the extension's answer, or `FIRST_AXES_HOLD`, which
    /// `axes_timeout_ms` wakes the loop for), or its first frame waits for
    /// its parent's (review F4: `frame::f4_waits`, the gate's own condition).
    ///
    /// That last one is "the parent has no frame yet" whatever holds the
    /// parent's: its sync counter, its first xdg configure, its own commit
    /// hold (one a configure restarted after the child's started), its
    /// parent in turn. Each of those ends by an event or by a deadline
    /// counted for the parent itself (its hold unless it is behind a wait
    /// of its own, its frame sync's, its invisible first commit's bound), and
    /// the parent's first frame ends the child's wait; the child's own
    /// expired hold must not be a poll timeout of 0 meanwhile (s8small's
    /// verifier). A parent whose invisible first commit is on screen (or
    /// whose 50 ms bound passed) lets the child through: its hold counts
    /// again (v_frozendialog).
    ///
    /// Not `Shown::first_size`: that wait ends in the turn that starts it
    /// (`first_frames_sized`, before the poll timeout is taken), so it is
    /// never one at a poll, and a `Some(0)` would be the right timeout for a
    /// wait the next turn ends.
    fn behind_a_wait(&self, s: &Shown) -> bool {
        if s.suspended || s.frame_sync.frozen() || (s.frames == 0 && s.first_axes.is_some()) {
            return true;
        }
        let now = (self.commit_clock)();
        s.frames == 0
            && s.parent
                .and_then(|p| self.windows.get(&p))
                .is_some_and(|p| frame::f4_waits(p, now))
    }

    /// How long the main loop may sleep before a pending pointer lock's
    /// 250 ms bound passes (the fallback to absolute motion).
    fn pending_lock_timeout_ms(&self) -> Option<i32> {
        let l = self.lock.as_ref().filter(|l| l.pending)?;
        let age = (self.commit_clock)().saturating_duration_since(l.since);
        let left = PENDING_LOCK_TIMEOUT.saturating_sub(age);
        Some(left.as_micros().div_ceil(1000).clamp(1, 1000) as i32)
    }

    /// How long the main loop may sleep before a paced MoveResize or an
    /// opacity update is due.
    fn sync_timeout_ms(&self) -> Option<i32> {
        let now = Instant::now();
        let sync = self.sync.as_ref()?;
        let next = sync.due.values().chain(sync.opacity_due.values()).min()?;
        let us = next.saturating_duration_since(now).as_micros();
        Some(us.div_ceil(1000).min(1000) as i32)
    }

    /// What the extension sent, and the paced MoveResize requests now due.
    fn sync_poll(&mut self) {
        let Some(sync) = self.sync.as_ref() else {
            return;
        };
        let events: Vec<winsync::Event> = sync.client.events().collect();
        for e in events {
            self.sync_event_from(e);
        }
        let now = Instant::now();
        let due: Vec<Window> = self.sync.as_ref().map_or_else(Vec::new, |s| {
            s.due
                .iter()
                .filter(|(_, t)| **t <= now)
                .map(|(w, _)| *w)
                .collect()
        });
        for w in due {
            self.sync_send(w);
        }
        let due: Vec<Window> = self.sync.as_ref().map_or_else(Vec::new, |s| {
            s.opacity_due
                .iter()
                .filter(|(_, t)| **t <= now)
                .map(|(w, _)| *w)
                .collect()
        });
        for w in due {
            self.opacity_now(w);
        }
    }

    /// One event of the extension, in the order they came.
    ///
    /// The layout comes first: a `MonitorsChanged` asks for the monitors
    /// whatever the sync is doing, and the answer decides whether it can
    /// be on (A: before, both were dropped while it was off, so a scale
    /// back to 100 % or a monitor unplugged and plugged again never
    /// brought it back). The rest is about the desktop's windows and has
    /// no meaning while it is off.
    fn sync_event_from(&mut self, e: winsync::Event) {
        use winsync::Event as E;
        match e {
            E::MonitorsChanged(wire) => {
                if let Some(sync) = self.sync.as_mut() {
                    // the desktop's reports after it are in the new layout,
                    // whose S comes with the answer (`winsync::LayoutGate`)
                    sync.layout.changed(wire, sync.monitors_asked);
                    sync.ask_monitors();
                }
            }
            E::MonitorsFailed => {
                // no answer is coming for that ask: ask once more, and what
                // waited for the layout waits on for that answer; a second
                // failure drops it, and the next change asks again
                // (`winsync::LayoutGate::failed`)
                if let Some(sync) = self.sync.as_mut() {
                    sync.monitors_asked = false;
                    if sync.layout.failed() {
                        crate::log!(
                            "-showwindows: the desktop's monitors could not be read: asking once more"
                        );
                        sync.ask_monitors();
                    } else {
                        crate::log!(
                            "-showwindows: the desktop's monitors could not be read again: the next monitor change asks again"
                        );
                    }
                }
            }
            E::WorkArea(_) => {
                if let Some(sync) = self.sync.as_mut()
                    && let E::WorkArea(r) = e
                {
                    sync.work_area_value = Some(r);
                }
                self.publish_work_area();
            }
            E::Monitors(list) => {
                let old = self.scale();
                // the desktop reports that waited for this layout: with the
                // same S they are in X space already, and go before the
                // layout decides whether the sync stays on (it goes off
                // while the X screen is resized, as at any layout change,
                // and would drop them: the X window was then first fitted
                // into the shrunken X screen); with a new S, at that S
                let same = scale_for(&list, self.hidpi) == old;
                let answered = self.sync.as_mut().map(|s| s.layout.answered());
                let (now, later) = match answered {
                    Some(winsync::Answered::Release(held)) if same => (held, None),
                    a => (Vec::new(), a),
                };
                self.take_held(now);
                let turn = self
                    .sync
                    .as_mut()
                    .map(|s| s.got_monitors(list, self.screen, self.hidpi));
                if self.scale() != old {
                    self.rescale_windows(old);
                }
                match turn {
                    Some(Turn::On) => self.sync_turn(true),
                    Some(Turn::Off) => self.sync_turn(false),
                    // (no resync, whose answer they wait for: `show_waiting`)
                    _ if !self.want_extension.is_empty() => {
                        if let Some(sync) = self.sync.as_mut() {
                            sync.tell(Request::GetState);
                        }
                    }
                    _ => {}
                }
                self.publish_work_area();
                match later {
                    Some(winsync::Answered::AskAgain) => {
                        if let Some(sync) = self.sync.as_mut() {
                            sync.ask_monitors();
                        }
                    }
                    Some(winsync::Answered::Release(held)) => self.take_held(held),
                    None => {}
                }
            }
            e => self.sync_event(e),
        }
    }

    /// The desktop's reports that waited for the layout they are in
    /// (`winsync::LayoutGate`), in order, at the S that layout has.
    fn take_held(&mut self, held: Vec<Held>) {
        if held.is_empty() {
            return;
        }
        crate::vlog!(
            "-showwindows: {} desktop report(s) that waited: taken at S = {}",
            held.len(),
            self.scale()
        );
        for h in held {
            match h {
                Held::Geometry {
                    xid,
                    show,
                    rect,
                    flags,
                    wire,
                } => {
                    // v_tagreuse: the window shown again while the report
                    // waited for the layout: it is about the earlier show
                    let current = self
                        .sync
                        .as_ref()
                        .is_some_and(|s| s.shows.get(&xid) == Some(&show));
                    if current && self.synced() {
                        self.desktop_geometry(xid, rect, flags, wire);
                    }
                }
                Held::Event(e) => self.sync_event(e),
            }
        }
    }

    /// S changed (from `old`, `livescale`): XSETTINGS, Xft.dpi, the X
    /// cursor and the headers follow at once (`update_settings`), and every
    /// shown surface is committed again at the new S now, without waiting
    /// for an outstanding frame callback (`try_paint`): the same X-pixel
    /// buffer (no X window is resized; a toolkit that follows the new
    /// XSETTINGS resizes itself) with the viewport destination and window
    /// geometry at X / S (less a client's own shadow, X pixels too, at S), a
    /// framed window's buffer with its frame at S. That
    /// is the surface a window opened at this S has. (0.3.0 left every shown
    /// surface at the old S until the client drew again: an idle window kept
    /// its old logical size, and the pointer mapped up to S times past it.)
    fn rescale_windows(&mut self, old: u32) {
        // (the pointer's position on a window is in the old S)
        self.guess = None;
        self.update_settings();
        let scale = self.scale();
        let shown: Vec<Window> = self
            .windows
            .keys()
            .copied()
            .filter(|w| *w != self.root)
            .collect();
        crate::log!(
            "-showwindows: S = {scale} (was {old}): {} shown surface(s) go to the new S",
            shown.len()
        );
        for w in shown {
            // a client's own shadow is X pixels, as its window is (`csd`)
            self.csd_rescaled(w, old);
            // the size limits are logical too (the X hints / S): the commit
            // below has them at this S, as that of a window shown at it does.
            // They are those the bridge knows, which go with the X size it
            // commits (`limits`): read again here, they could be the ones a
            // quick client has written for its size at the new S
            if let Some(s) = self.windows.get_mut(&w) {
                s.dirty = true;
            }
            self.paint(w);
        }
    }

    /// v_tagreuse: `e` without what is about another show of a window than
    /// the one shown now (None: all of it is), and the line to log about it.
    /// A single-window report (an answer, `Changed`, `WindowGone`,
    /// `CloseDialogResponse`) whose show is not the window's current one is
    /// dropped; `Restacked`, `Stacking` and `State` keep only the entries of
    /// current shows. The desktop sends such a report about the closing
    /// window of an earlier show (or of another client's window that had
    /// the XID) after the bridge has shown the XID again: taking it would
    /// move, minimise or restack the window shown now. The line is only for
    /// that case, a window shown again; a report about a window with no show
    /// now is the normal close (the desktop's `WindowGone` comes after
    /// `hide_one`), and needs none.
    fn current_show_report(&self, e: winsync::Event) -> (Option<winsync::Event>, Option<String>) {
        use winsync::Event as E;
        let shows = self.sync.as_ref().map(|s| &s.shows);
        let now = |xid: Window| shows.and_then(|m| m.get(&xid).copied());
        let current = |xid: Window, show: winsync::Show| now(xid) == Some(show);
        match e {
            E::Applied { xid, show, .. }
            | E::Maximized { xid, show }
            | E::Failed { xid, show, .. }
            | E::Changed { xid, show, .. }
            | E::ShortcutsGrant { xid, show, .. }
            | E::WindowGone(xid, show)
            | E::CloseDialogResponse { xid, show, .. }
                if !current(xid, show) =>
            {
                let line = now(xid).map(|n| {
                    format!(
                        "-showwindows: a desktop report about show {show} of {xid:#x}, not the one shown now (show {n}, previous window): dropped"
                    )
                });
                (None, line)
            }
            E::Restacked(list, wire) => (
                Some(E::Restacked(
                    list.into_iter().filter(|&(x, n)| current(x, n)).collect(),
                    wire,
                )),
                None,
            ),
            E::Stacking(list, wire) => (
                Some(E::Stacking(
                    list.into_iter().filter(|&(x, n)| current(x, n)).collect(),
                    wire,
                )),
                None,
            ),
            E::State(list, wire) => (
                Some(E::State(
                    list.into_iter()
                        .filter(|w| current(w.xid, w.show))
                        .collect(),
                    wire,
                )),
                None,
            ),
            e => (Some(e), None),
        }
    }

    /// One event of the extension's, after the layout's (`sync_event_from`):
    /// each part of it is taken only at a reach where it means something
    /// (`winsync::Reach::takes`): window state whenever the extension is
    /// there, geometry only while the layout fits too.
    fn sync_event(&mut self, e: winsync::Event) {
        use winsync::Event as E;
        // v_tagreuse: a report about another show of a window than the one
        // shown now (the closing desktop window of an earlier show) is not
        // about the window shown now; held reports come back through here
        let (e, line) = self.current_show_report(e);
        if let Some(line) = line {
            crate::vlog!("{line}");
        }
        let Some(e) = e else {
            return;
        };
        // a `NoSuchWindow` retelling is once per window per burst: anything
        // else the extension says starts a new one
        if !matches!(e, E::Failed { .. })
            && let Some(sync) = self.sync.as_mut()
        {
            sync.retried.clear();
        }
        let parts = self.reach().takes(&e);
        // a MoveResize's reply or a resync stamped after a MonitorsChanged
        // is in the new layout: it waits for its S (`winsync::LayoutGate`)
        if parts.geometry
            && let Some(wire) = match &e {
                E::Applied { wire, .. } | E::State(_, wire) => Some(*wire),
                _ => None,
            }
            && let Some(sync) = self.sync.as_mut()
            && sync.layout.holds(wire)
        {
            sync.layout.hold(Held::Event(e));
            return;
        }
        match e {
            E::Available { features, .. } => {
                if let Some(sync) = self.sync.as_mut() {
                    sync.work_area = features.iter().any(|f| f == "work-area");
                    sync.features = features;
                }
                self.sync_available(true);
                // A new (or returning) extension has no grant for any
                // surface: forget what was told and confirmed, and tell the
                // verdicts again (a waiting grab re-tells at once).
                let windows: Vec<Window> = self
                    .windows
                    .iter()
                    .filter(|(_, s)| matches!(s.role, Role::Toplevel(_)))
                    .map(|(w, _)| *w)
                    .collect();
                for w in &windows {
                    if let Some(s) = self.windows.get_mut(w) {
                        s.grant_told = None;
                        s.grant_confirmed = None;
                        s.grant_failed = false;
                    }
                }
                // Before the first rules are read, telling a verdict would
                // wait for them (up to 500 ms): the first apply_grab_rules
                // tells every shown toplevel.
                if self.grab_rules.is_some() {
                    for w in windows {
                        self.announce_shortcuts_grant(w);
                    }
                }
                self.refresh_keyboard_grabs();
            }
            E::Unavailable => {
                self.sync_available(false);
                // No feature: a grab that waited makes its inhibitor now
                // (GNOME's dialog, as without the extension).
                self.refresh_keyboard_grabs();
            }
            E::ShortcutsGrant { xid, granted, .. } => self.shortcuts_grant(xid, granted),
            E::AppsChanged(_) => self.desktop_rematch(),
            E::WorkArea(_) => {
                if let Some(sync) = self.sync.as_mut()
                    && let E::WorkArea(r) = e
                {
                    sync.work_area_value = Some(r);
                }
                self.publish_work_area();
            }
            E::Monitors(list) => {
                let Some(sync) = self.sync.as_mut() else {
                    return;
                };
                if sync.available {
                    sync.monitors = Some(list);
                    self.sync_layout();
                }
            }
            E::Maximized { xid, .. } => self.axes_answered(xid, true),
            E::Failed {
                xid,
                method,
                error,
                answered,
                ..
            } => {
                let mut kick = false;
                if method == "MoveResize"
                    && let Some(sync) = self.sync.as_mut()
                {
                    sync.geo.failed(xid, answered);
                    kick = sync.on && sync.geo.pending(xid);
                    if let Some(d) = self.drag.as_mut().filter(|d| d.window == xid) {
                        d.pointer.failed(answered);
                    }
                }
                crate::vlog!("-showwindows: window sync: {method} of {xid:#x} failed: {error}");
                if method == "SetShortcutsInhibitGrant" {
                    self.shortcuts_grant_failed(xid);
                }
                if kick {
                    self.sync_kick(xid);
                }
                // E10: a SetMaximized that overtook the window's tag got
                // NoSuchWindow: its axes stay asked and it is told again
                // once: after one Wayland roundtrip (`axes_answered`: mutter
                // has the tag by its `done`), or at the desktop's first report
                // of the window if that comes first (at once if it came
                // already: signals and replies reach us on different
                // threads), verifier F2. Any other answered failure did
                // nothing: the axes asked are the desktop's last report's
                // again
                if method == "SetMaximized" {
                    let seen = self.sync.as_ref().is_some_and(|s| s.stamps.seen(xid));
                    let again = error.contains("NoSuchWindow")
                        && self.windows.get_mut(&xid).is_some_and(|s| {
                            let again = s.axes.pending() && !s.axes.was_retold();
                            if again {
                                s.axes.wait();
                            }
                            again
                        });
                    if again {
                        if seen {
                            self.retell_axes(xid);
                        }
                    } else if answered
                        && let Some(s) = self.windows.get_mut(&xid)
                        && let Some([h, v]) = s.axes.failed()
                        && (s.wm.max_horz, s.wm.max_vert) != (h, v)
                    {
                        (s.wm.max_horz, s.wm.max_vert) = (h, v);
                        self.publish_state(xid);
                    }
                    self.axes_answered(xid, answered);
                }
                // A call that overtook the window's tag got NoSuchWindow:
                // what it was told to the desktop is not in force, so forget
                // that it was told and tell it once more (a second failure
                // in the same burst is that retelling failing: no loop).
                let state_method = matches!(
                    method,
                    "SetAbove"
                        | "SetBelow"
                        | "SetDemandsAttention"
                        | "SetInitialState"
                        | "Raise"
                        | "Activate"
                        | "Stick"
                        | "SetWorkspace"
                        | "Minimize"
                );
                let retell = state_method
                    && error.contains("NoSuchWindow")
                    && self.is_toplevel(xid)
                    && self.sync.as_mut().is_some_and(|sync| {
                        if !sync.retried.insert(xid) {
                            return false;
                        }
                        sync.layers.forget_told(xid);
                        sync.below.forget_told(xid);
                        sync.attention.forget_told(xid);
                        true
                    });
                if retell {
                    self.sync_flags(xid);
                }
            }
            E::Changed {
                xid,
                show,
                rect,
                flags,
                workspace,
                wire,
                ..
            } => {
                if parts.state {
                    self.desktop_workspace(xid, workspace);
                    self.desktop_state(xid, flags, wire);
                }
                if parts.geometry {
                    // its rectangle is in the layout of the newest
                    // MonitorsChanged before it (`winsync::LayoutGate`)
                    if let Some(sync) = self.sync.as_mut()
                        && sync.layout.holds(wire)
                    {
                        sync.layout.hold(Held::Geometry {
                            xid,
                            show,
                            rect,
                            flags,
                            wire,
                        });
                    } else {
                        self.desktop_geometry(xid, rect, flags, wire);
                    }
                }
            }
            E::State(list, wire) => {
                if parts.state {
                    self.desktop_snapshot(&list, wire);
                }
                if self.sync.as_ref().is_some_and(|s| !s.monitors_asked) {
                    self.show_waiting();
                }
                if !parts.geometry {
                    return;
                }
                for ws in list.iter().filter(|w| w.shown) {
                    let f = self.frame_of(ws.xid);
                    let guessed = self.pointer_guessed(ws.xid);
                    let Some(sync) = self.sync.as_mut() else {
                        return;
                    };
                    let Some(x) = sync.geo.x_rect(ws.xid) else {
                        continue;
                    };
                    // winsync is content coordinates (logical); the frame is
                    // logical too, so only the desktop position converts.
                    let (cx, cy, cw, ch) =
                        f.window_content_rect(ws.rect.x, ws.rect.y, ws.rect.w, ws.rect.h);
                    let rect =
                        winsync::desktop_position(Rect::new(cx, cy, cw, ch), x, sync.geo.space());
                    let back = sync.geo.resync(ws.xid, rect, ws.flags, wire);
                    self.set_origin(ws.xid);
                    if let Some(r) = back {
                        self.apply_x(ws.xid, r);
                        if guessed {
                            self.pointer_placed(ws.xid);
                        }
                    }
                }
                if let Some(sync) = self.sync.as_mut()
                    && sync
                        .order_stamp
                        .is_none_or(|s| winsync::serial_newer(wire, s))
                {
                    sync.order = list.iter().filter(|w| w.shown).map(|w| w.xid).collect();
                    sync.order_stamp = Some(wire);
                }
                self.restack_x();
                self.publish_client_list();
            }
            // a MoveResize's reply, the stacking order: geometry
            _ if !parts.geometry => {}
            E::Applied {
                xid,
                requested,
                applied,
                wire,
                ..
            } => {
                let f = self.frame_of(xid);
                let to_content = |r: Rect| {
                    let (x, y, w, h) = f.window_content_rect(r.x, r.y, r.w, r.h);
                    Rect::new(x, y, w, h)
                };
                let (requested, applied) = (to_content(requested), to_content(applied));
                let Some(sync) = self.sync.as_mut() else {
                    return;
                };
                let back = sync.geo.applied(xid, requested, applied, Some(wire));
                let pending = sync.geo.pending(xid);
                self.set_origin(xid);
                self.drag_applied(xid, requested, applied);
                if let Some(r) = back {
                    crate::vlog!(
                        "-showwindows: the desktop has {xid:#x} at {}x{}+{}+{} (an edge, a size limit, or a later change)",
                        r.w,
                        r.h,
                        r.x,
                        r.y
                    );
                    self.apply_x(xid, r);
                }
                if pending {
                    self.sync_kick(xid);
                }
            }
            E::Restacked(order, wire) => {
                if let Some(sync) = self.sync.as_mut()
                    && sync
                        .order_stamp
                        .is_none_or(|s| winsync::serial_newer(wire, s))
                {
                    sync.order = order.into_iter().map(|(x, _)| x).collect();
                    sync.order_stamp = Some(wire);
                }
                self.restack_x();
                self.publish_client_list();
            }
            E::Stacking(order, wire) => {
                if let Some(sync) = self.sync.as_mut()
                    && sync
                        .stacking_stamp
                        .is_none_or(|s| winsync::serial_newer(wire, s))
                {
                    sync.stacking = order.into_iter().map(|(x, _)| x).collect();
                    sync.stacking_stamp = Some(wire);
                }
                self.publish_client_list();
            }
            E::WindowGone(xid, _) => {
                // The window shown now (`current_show_report` dropped the
                // WindowGone of an earlier show, the usual case, so a grant
                // told for this show can no longer have landed on the
                // closing desktop window of the last one): the desktop lost
                // it while the bridge shows it.
                crate::vlog!("-showwindows: the desktop's window of {xid:#x} is gone")
            }
            // only about the show shown now (`current_show_report`): a stale
            // FORCE_CLOSE of an earlier show never kills the client that
            // has the XID now; `ping_response` takes it only while the
            // bridge shows a dialog for the window
            E::CloseDialogResponse { xid, response, .. } => self.ping_response(xid, response),
            E::WorkspaceSwitched => {
                if let Some(sync) = self.sync.as_mut() {
                    sync.current_desktop = true;
                }
            }
            E::WorkspacesChanged(_) => {
                if let Some(sync) = self.sync.as_mut()
                    && sync.available
                    && sync.has("workspaces")
                {
                    sync.tell(Request::GetWorkspaces);
                }
            }
            E::Workspaces(ws) => {
                if let Some(sync) = self.sync.as_mut() {
                    sync.workspaces = Some(ws);
                    sync.workspaces_due = false;
                }
                self.publish_workspaces();
                self.publish_work_area();
            }
            // taken before the guard above (sync_event)
            E::MonitorsChanged(_) | E::MonitorsFailed => {}
        }
    }

    /// Writes shown toplevel `xid`'s `_NET_WM_DESKTOP` from the desktop's
    /// workspace (`ALL_WORKSPACES` is `0xFFFFFFFF`), while window state syncs
    /// and the extension mirrors workspaces (`workspaces` feature).
    fn desktop_workspace(&mut self, xid: Window, workspace: i32) {
        if !self.wm_announced
            || !self.state_synced_toplevel(xid)
            || !self.sync.as_ref().is_some_and(|s| s.has("workspaces"))
        {
            return;
        }
        let _ = self.x.change_property32(
            PropMode::REPLACE,
            xid,
            self.atoms.net_wm_desktop,
            AtomEnum::CARDINAL,
            &[desktop_index(workspace)],
        );
    }

    /// The state bits of the desktop's `Changed` for `xid` (`wire`: its
    /// order stamp). Window state needs no coordinates, so this runs whether
    /// or not the layout fits: the user's Always on Top on the desktop is the
    /// window's keep-above (`_NET_WM_STATE_ABOVE`), so a retell repeats it.
    fn desktop_state(&mut self, xid: Window, flags: u32, wire: u32) {
        if !self.is_toplevel(xid) {
            return;
        }
        let first = {
            let Some(sync) = self.sync.as_mut() else {
                return;
            };
            let first = !sync.stamps.seen(xid);
            if !sync.stamps.take(xid, wire) {
                return; // stale, or a repeat
            }
            first
        };
        let on = flags & winsync::st::ABOVE != 0;
        let sticky = flags & winsync::st::STICKY != 0;
        let sticky_changed = self
            .windows
            .get(&xid)
            .is_some_and(|s| s.wm.sticky != sticky);
        if let Some(s) = self.windows.get_mut(&xid) {
            s.wm.sticky = sticky;
        }
        if first {
            self.desktop_first_report(xid, on, flags);
            if sticky_changed {
                self.publish_state(xid);
            }
            return;
        }
        if self.desktop_max_axes(xid, flags) {
            self.publish_state(xid);
        }
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        let above = sync.layers.desktop(xid, on);
        if above {
            if let Some(s) = self.windows.get_mut(&xid) {
                s.wm.above = on;
            }
            self.publish_state(xid);
            crate::vlog!(
                "-showwindows: {xid:#x} {} on the desktop",
                if on {
                    "was made always on top"
                } else {
                    "is no longer always on top"
                }
            );
        }
        if sticky_changed {
            crate::vlog!(
                "-showwindows: {xid:#x} {} on all workspaces by request on the desktop",
                if sticky { "is" } else { "is no longer" }
            );
            self.publish_state(xid);
        }
        self.desktop_showing(xid, flags);
    }

    /// The desktop's maximise axes of shown toplevel `xid` (the window
    /// extension's `maximize-axes` feature): the window manager's follow the
    /// HORZ and VERT bits separately, as mutter has them, also for its
    /// left/right half tiling, which reports VERT (the property says them
    /// from their configure on: `told`). An
    /// axis the bridge asked for and no report carried yet stays as asked: a
    /// report the extension flushed before it handled the request does not
    /// undo it (`wmstate::AskedAxes`). Returns whether the window manager's
    /// state changed.
    fn desktop_max_axes(&mut self, xid: Window, flags: u32) -> bool {
        if !self.sync.as_ref().is_some_and(|s| s.has("maximize-axes")) {
            return false;
        }
        let now = (self.commit_clock)();
        let reported = [
            flags & winsync::st::MAX_HORZ != 0,
            flags & winsync::st::MAX_VERT != 0,
        ];
        let Some(s) = self.windows.get_mut(&xid) else {
            return false;
        };
        let [h, v] = s.axes.report(reported, now);
        let changed = (s.wm.max_horz, s.wm.max_vert) != (h, v);
        (s.wm.max_horz, s.wm.max_vert) = (h, v);
        self.told_reported(xid);
        changed
    }

    /// E10: the maximise axes the window manager has for shown toplevel `w`
    /// (`Shown::wm`) are the bridge's requests' and the desktop's reports'
    /// (`desktop_max_axes`), not its configures': the extension has `maximize-axes`, window state syncs,
    /// and the desktop reported the window already or a request of the
    /// bridge's waits for its report (a window the extension never reports
    /// keeps today's configure-driven axes).
    fn axes_owned(&self, w: Window) -> bool {
        self.state_synced_toplevel(w)
            && self.sync.as_ref().is_some_and(|s| {
                s.has("maximize-axes")
                    && (s.stamps.seen(w) || self.windows.get(&w).is_some_and(|s| s.axes.pending()))
            })
    }

    /// E10: whether a client's `_NET_WM_STATE` maximise of shown toplevel `w`
    /// on `axes` (`Meta.MaximizeFlags`) goes to the extension
    /// (`SetMaximized`) rather than to xdg-shell. Only while window state
    /// syncs (the extension is there; while it is away, at every lock
    /// screen or when it is disabled, xdg-shell does it as without the
    /// feature: verifier F1) and with its `maximize-axes`. One axis always
    /// (xdg-shell has none). Both axes once the desktop has reported the
    /// window, or while a request of the bridge's waits on the extension
    /// (they keep their order there); before, by xdg-shell, in the Wayland
    /// batch of the map: a D-Bus call told in the map's turn reaches the shell
    /// apart from that batch, after mutter's configures for it, so the first
    /// frame could be the state before the request (verifier V2), or before
    /// the desktop knows the window.
    fn maximize_by_extension(&self, w: Window, axes: u32) -> bool {
        self.state_synced_toplevel(w)
            && self.sync.as_ref().is_some_and(|sync| {
                sync.has("maximize-axes")
                    && (axes != winsync::MAXIMIZE_BOTH
                        || sync.stamps.seen(w)
                        || self.windows.get(&w).is_some_and(|s| s.axes.pending()))
            })
    }

    /// E10: the maximise axes of `w` that a `SetMaximized` asked and that did
    /// not reach the desktop (NoSuchWindow: the call overtook the window's
    /// tag, winstate audit C2) are told again, once: at the desktop's first
    /// report of the window, or at once when it came already. They stay asked
    /// meanwhile (`wmstate::AskedAxes::wait`).
    fn retell_axes(&mut self, w: Window) {
        let now = (self.commit_clock)();
        let (Some(s), Some(sync)) = (self.windows.get_mut(&w), self.sync.as_mut()) else {
            return;
        };
        let asked = s.axes.retold(now);
        for on in [false, true] {
            let axes = winsync::maximize_axes(asked[0] == Some(on), asked[1] == Some(on));
            if axes != 0 {
                // (its answer is counted: `axes_answered`)
                s.axes.told();
                sync.tell(Request::SetMaximized { xid: w, axes, on });
            }
        }
        crate::vlog!(
            "-showwindows: {w:#x}'s maximise did not reach the desktop before it knew the window: told again"
        );
    }

    /// E10: the extension's answer to a `SetMaximized` of `w` came
    /// (`carried`: it answered, so what it did is done; a call that timed
    /// out may still be carried out and fences nothing). Once none is
    /// unanswered, a window whose first frame waits for its axes
    /// (`Shown::first_axes`), or whose axes overtook its tag and wait to be
    /// told again, gets one Wayland roundtrip (`AxesMark`): every configure
    /// for the calls comes before its `done`, and mutter has the tag by then.
    fn axes_answered(&mut self, w: Window, carried: bool) {
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if !s.axes.answered() {
            return;
        }
        // a fullscreen request asked after them goes now: mutter reads it
        // after the extension carried them out (`Shown::fullscreen_after`)
        if let Some(on) = s.fullscreen_after.take() {
            self.send_fullscreen(w, on);
        }
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        if !carried || !((s.frames == 0 && s.first_axes.is_some()) || s.axes.held()) {
            return;
        }
        let Role::Toplevel(t) = &s.role else {
            return;
        };
        let Some(b) = t.backend().upgrade() else {
            return;
        };
        let fence = s.axes.fence();
        WlConnection::from_backend(b)
            .display()
            .sync(&self.qh, AxesMark { window: w, fence });
    }

    /// E10: the fullscreen request (`on`) of shown toplevel `w` that waited
    /// for its `SetMaximized` answers (`Shown::fullscreen_after`):
    /// `xdg_toplevel.set_fullscreen` or `unset_fullscreen`, with the sync
    /// right before it that marks where the compositor reads it
    /// (`Shown::fullscreen_due`), as `client_message` sends one.
    fn send_fullscreen(&mut self, w: Window, on: bool) {
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let Role::Toplevel(t) = &s.role else {
            return;
        };
        // the compositor's configures sent before it reads this request
        // still say the state before it
        let mark = t.backend().upgrade().map(|b| {
            WlConnection::from_backend(b)
                .display()
                .sync(&self.qh, FullscreenMark(w))
        });
        if on {
            t.set_fullscreen(None);
        } else {
            t.unset_fullscreen();
        }
        s.fullscreen_due.extend(mark);
        crate::vlog!("-showwindows: {w:#x}'s maximise was answered: its fullscreen {on} goes now");
    }

    /// E10: the roundtrips sent once a window's `SetMaximized` calls were
    /// answered (`AxesMark`) that came back, after the configures that came
    /// before them were worked: every configure of those calls is in, and
    /// mutter has the window's tag (the extension tracks a window as its tag
    /// is set, extension.js `notify::tag`). Axes that overtook the tag are
    /// told again, before any frame (verifier F2, review item 3); otherwise
    /// a first frame still held for the calls goes, as the desktop has it
    /// (unless another call went out since).
    fn axes_fences_done(&mut self) {
        for mark in std::mem::take(&mut self.axes_fenced) {
            let w = mark.window;
            let Some(s) = self.windows.get_mut(&w) else {
                continue;
            };
            if s.axes.held() {
                self.retell_axes(w);
            } else if s.frames == 0 && s.first_axes.is_some() && s.axes.fenced(mark.fence) {
                s.first_axes = None;
                s.dirty = true;
                crate::vlog!(
                    "-showwindows: {w:#x}'s maximise before its first frame: the desktop answered it and its configures are in: its first frame goes"
                );
            }
        }
    }

    /// E10's bounds, once per main-loop turn. A pre-map one-axis maximise
    /// whose first frame waited [`FIRST_AXES_HOLD`] for a configure that
    /// carries its axis is shown as it is (the window's own size), and says
    /// so once; maximise axes the bridge asked for that no report of the
    /// desktop carried within `wmstate::AXES_ASKED_FOR` are the desktop's
    /// last report's (a refusal lands).
    fn axes_due(&mut self) {
        let now = (self.commit_clock)();
        let mut changed = Vec::new();
        let mut released = Vec::new();
        for (w, s) in &mut self.windows {
            if let Some((_, at)) = s.first_axes
                && now.saturating_duration_since(at) >= FIRST_AXES_HOLD
            {
                s.first_axes = None;
                s.dirty = true;
                crate::log!(
                    "-showwindows: {w:#x}'s maximise before its first frame was not configured within {} ms: showing it as it is",
                    FIRST_AXES_HOLD.as_millis()
                );
                released.push(*w);
            }
            if let Some([h, v]) = s.axes.expire(now) {
                crate::vlog!(
                    "-showwindows: {w:#x}: the desktop did not carry out the maximise asked {} ms ago: its axes are the desktop's",
                    wmstate::AXES_ASKED_FOR.as_millis()
                );
                if (s.wm.max_horz, s.wm.max_vert) != (h, v) {
                    (s.wm.max_horz, s.wm.max_vert) = (h, v);
                    changed.push(*w);
                }
            }
        }
        for w in changed {
            self.publish_state(w);
        }
        for w in released {
            self.tell_configured_axes(w);
        }
    }

    /// How long until an E10 bound passes (`axes_due`), for the main loop's
    /// poll timeout.
    fn axes_timeout_ms(&self) -> Option<i32> {
        let now = (self.commit_clock)();
        let hold = self
            .windows
            .values()
            .filter_map(|s| s.first_axes)
            .map(|(_, at)| at + FIRST_AXES_HOLD);
        let asked = self.windows.values().filter_map(|s| s.axes.deadline());
        let due = hold.chain(asked).min()?;
        let us = due.saturating_duration_since(now).as_micros();
        Some(us.div_ceil(1000).min(1000) as i32)
    }

    /// The desktop's showing state of shown toplevel `xid` (the window
    /// extension's `hidden` feature): `_NET_WM_STATE_HIDDEN` follows its
    /// HIDDEN bit, and ICCCM `WM_STATE` is Iconic unless the desktop says
    /// the window is VISIBLE (on its own, active workspace), as mutter
    /// writes it. Without the feature nothing changes (WM_STATE stays
    /// Normal while the window is minimised). A GNOME minimise of a window
    /// in an emulated mode leaves that mode, as the bridge's own minimise
    /// request does. True: the state changed.
    fn desktop_showing(&mut self, xid: Window, flags: u32) -> bool {
        if !self.sync.as_ref().is_some_and(|s| s.has("hidden")) {
            return false;
        }
        let shown = winsync::showing(flags);
        let Some(s) = self.windows.get(&xid) else {
            return false;
        };
        let visible = !shown.iconic;
        if (s.wm.hidden, s.visible) == (shown.hidden, Some(visible)) {
            return false;
        }
        let was_hidden = s.wm.hidden;
        if let Some(s) = self.windows.get_mut(&xid) {
            s.wm.hidden = shown.hidden;
            s.visible = Some(visible);
        }
        if shown.hidden && !was_hidden && flags & winsync::st::MINIMIZED != 0 {
            // the same leave path as `WM_CHANGE_STATE`'s minimise
            let _ = self.x.delete_property(xid, self.atoms.emulated_mode);
        }
        self.publish_state(xid);
        if self.wm_announced {
            let state = if shown.iconic {
                wmstate::Icccm::Iconic
            } else {
                wmstate::Icccm::Normal
            };
            if let Ok(c) = set_wm_state(&self.x, xid, &self.atoms, state) {
                c.ignore_error();
            }
        }
        crate::vlog!(
            "-showwindows: {xid:#x} is {}{} on the desktop",
            if shown.iconic { "iconic" } else { "normal" },
            if shown.hidden { " (hidden)" } else { "" }
        );
        true
    }

    /// The desktop's first report of shown toplevel `xid` since it is shown
    /// (`on`: above there; not since the extension came back:
    /// `StateStamps::seen`): its first `Changed`, or the snapshot for a
    /// window shown while the extension was away (`desktop_snapshot`). It is
    /// never the user's change: what was told before the desktop knew the
    /// window (the tag can come after the call: winstate audit C2) is told
    /// again; demands-attention is not in the report, so it is told again
    /// whenever it was told (a repeat changes nothing there).
    fn desktop_first_report(&mut self, xid: Window, on: bool, flags: u32) {
        self.desktop_showing(xid, flags);
        // E10: a maximise that overtook the tag is told again first, so this
        // report (which predates it) does not undo it
        if self.windows.get(&xid).is_some_and(|s| s.axes.held()) {
            self.retell_axes(xid);
        }
        if self.desktop_max_axes(xid, flags) {
            self.publish_state(xid);
        }
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        let above = sync.layers.first_report(xid, on);
        let attention = sync.attention.told(xid);
        if attention {
            sync.tell(Request::SetDemandsAttention { xid, on: true });
        }
        if above {
            self.sync_flags(xid);
        }
        if above || attention {
            crate::vlog!(
                "-showwindows: {xid:#x}: the desktop's first report missed its {}: told again",
                match (above, attention) {
                    (true, true) => "keep-above and attention",
                    (true, false) => "keep-above",
                    _ => "attention",
                }
            );
        }
    }

    /// The state part of `GetState`'s snapshot (`wire`: its reply's order
    /// stamp), asked for when window state syncs (`state_turn`) and when
    /// geometry does (`sync_turn`): for each listed window the extension
    /// reported to nobody (it has a `serial`, and this bridge took no report
    /// of it), the desktop's first report (`StateStamps::snapshot`: a window
    /// shown while the extension was away had its first `Changed` go to
    /// nobody, so its next one is the user's change).
    fn desktop_snapshot(&mut self, list: &[winsync::WindowState], wire: u32) {
        let mut first = 0;
        for ws in list {
            if !self.is_toplevel(ws.xid) {
                continue;
            }
            self.desktop_workspace(ws.xid, ws.workspace);
            let Some(sync) = self.sync.as_mut() else {
                return;
            };
            if sync.stamps.snapshot(ws.xid, ws.serial, wire) {
                let sticky = ws.flags & winsync::st::STICKY != 0;
                let sticky_changed = self
                    .windows
                    .get(&ws.xid)
                    .is_some_and(|s| s.wm.sticky != sticky);
                if let Some(s) = self.windows.get_mut(&ws.xid) {
                    s.wm.sticky = sticky;
                }
                first += 1;
                self.desktop_first_report(ws.xid, ws.flags & winsync::st::ABOVE != 0, ws.flags);
                if sticky_changed {
                    self.publish_state(ws.xid);
                }
            }
        }
        if first > 0 {
            crate::vlog!(
                "-showwindows: the desktop's snapshot is its first report of {first} window(s)"
            );
        }
    }

    /// The rectangle of the desktop's `Changed` for `xid` (`wire`: its order
    /// stamp; `flags`: whether the user has a grab on it), while the
    /// geometry sync is on: X follows the desktop's move or resize.
    fn desktop_geometry(&mut self, xid: Window, rect: Rect, flags: u32, wire: u32) {
        if self.place_waits(xid, rect, flags, wire) {
            return;
        }
        let f = self.frame_of(xid);
        let guessed = self.pointer_guessed(xid);
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        let Some(x) = sync.geo.x_rect(xid) else {
            return;
        };
        if flags & winsync::st::USER != 0
            && let Some(t) = self.header_press_at.take()
        {
            crate::vlog!(
                "-showwindows: {xid:#x} mutter's grab started {} ms after the header press",
                t.elapsed().as_millis()
            );
        }
        // winsync is content coordinates (logical); the frame is logical
        // too, so the content rectangle stays logical and only the desktop
        // position is converted through Space.
        let (cx, cy, cw, ch) = f.window_content_rect(rect.x, rect.y, rect.w, rect.h);
        crate::vlog!(
            "-showwindows: sync changed {xid:#x} {f:?}: desk {}x{}+{}+{} -> content {}x{}+{}+{} (x {}x{}+{}+{})",
            rect.w,
            rect.h,
            rect.x,
            rect.y,
            cw,
            ch,
            cx,
            cy,
            x.w,
            x.h,
            x.x,
            x.y
        );
        let rect = winsync::desktop_position(Rect::new(cx, cy, cw, ch), x, sync.geo.space());
        let back = sync
            .geo
            .changed(xid, rect, flags, wire, (self.commit_clock)());
        self.set_origin(xid);
        if let Some(r) = back {
            self.apply_x(xid, r);
            if guessed {
                self.pointer_placed(xid);
            }
        }
    }

    /// The extension came (`on`; at start, or back after the lock screen or
    /// a shell restart) or went. When it comes, window state syncs at once
    /// (`state_turn`), and the desktop's monitors are asked for: the
    /// geometry sync goes on once they fit the X screen (`sync_layout`).
    fn sync_available(&mut self, on: bool) {
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        sync.available = on;
        if !on {
            // the desktop's true order goes with it; X's own is the truth
            // until the extension reports again
            sync.stacking.clear();
            sync.stacking_stamp = None;
        }
        sync.monitors = None;
        sync.monitors_asked = false;
        sync.layout.reset();
        // the extension that comes may be a new one (a shell restart): it
        // numbers its messages afresh (the windows it reported stay
        // reported: its first report after a return is no first report)
        sync.stamps.reset();
        if !on {
            self.sync_turn(false);
        }
        self.state_turn(on);
        if on && let Some(sync) = self.sync.as_mut() {
            sync.ask_monitors();
        }
        self.publish_work_area();
        self.publish_client_list();
    }

    /// Window state syncs (`on`: the extension came) or no longer does (it
    /// went), whether or not the desktop's layout fits the X screen: when it
    /// comes, keep-above and attention are told again (the desktop side may
    /// be new; keep-above also to a window no longer above whose client
    /// asked while the extension was away) and every shown toplevel's hints
    /// are read, all else the extension forgets is told again
    /// (`winsync::AfterReturn`) and what was asked meanwhile is told, and then
    /// the desktop's snapshot is asked for (the first report of a window shown
    /// while the extension was away: `desktop_snapshot`); `_NET_SUPPORTED` and
    /// `_NET_ACTIVE_WINDOW` follow both ways.
    fn state_turn(&mut self, on: bool) {
        if on {
            self.ping_available();
        } else {
            self.ping_unavailable();
        }
        if on && let Some(sync) = self.sync.as_mut() {
            // every window's keep-above as it is now, before the first
            // telling (which tells them all): a client may have asked while
            // the extension was away
            for (w, s) in &self.windows {
                if matches!(s.role, Role::Toplevel(_)) {
                    sync.layers.set(*w, s.wm.above, s.parent);
                    sync.below.set(*w, s.wm.below);
                }
            }
            sync.layers.retell();
            sync.below.retell();
            for w in sync.attention.retell() {
                sync.tell(Request::SetDemandsAttention { xid: w, on: true });
            }
            // a new extension holds no opacity: every translucent window is
            // told again below (255 is its default)
            sync.opacity_sent.clear();
            sync.opacity_sent_at.clear();
            sync.opacity_due.clear();
        }
        self.announce_sync();
        let tops: Vec<Window> = self
            .windows
            .iter()
            .filter(|(_, s)| matches!(s.role, Role::Toplevel(_)))
            .map(|(w, _)| *w)
            .collect();
        if !on {
            // what the desktop was told it keeps (the extension's features
            // too): normally nothing to rewrite
            for w in tops {
                self.publish_state(w);
                self.write_allowed_actions(w);
            }
            crate::vlog!("-showwindows: window state no longer follows the desktop");
            return;
        }
        for &w in &tops {
            self.sync_flags(w);
            if self.windows.get(&w).is_some_and(|s| s.opacity != 255) {
                self.opacity_now(w);
            }
        }
        // E9b: a new extension knows neither which windows the bridge hid
        // from the window list (mutter keeps that on the window, and a window
        // shown while the extension was away was never told) nor which ones
        // showing the desktop hides: both are told again
        let has_skip = self.sync.as_ref().is_some_and(|s| s.has("skip-taskbar"));
        for &w in &tops {
            let Some(s) = self.windows.get_mut(&w) else {
                continue;
            };
            s.desktop_hides = None;
            let on = s.skip_taskbar;
            if has_skip && let Some(sync) = self.sync.as_mut() {
                sync.tell(Request::SetSkipTaskbar { xid: w, on });
            }
        }
        self.sync_desktop_hides_all();
        // E14: nor which windows never take the keyboard
        for &w in &tops {
            if let Some(s) = self.windows.get_mut(&w) {
                s.no_focus_told = false;
            }
            self.sync_no_focus(w);
        }
        if let Some(sync) = self.sync.as_mut() {
            for r in std::mem::take(&mut sync.waiting) {
                sync.tell(r);
            }
        }
        // the desktop's report of every window it has (`desktop_snapshot`),
        // after the tellings (one thread sends them in order, so it says
        // what they did): the extension reported each window when it was
        // enabled, before this bridge was its caller, so that went to nobody
        if let Some(sync) = self.sync.as_mut() {
            sync.tell(Request::GetState);
        }
        // a new extension may lack a feature the old one had
        for w in tops {
            self.publish_state(w);
            self.write_allowed_actions(w);
        }
        crate::vlog!(
            "-showwindows: window state follows the desktop (keep-above, attention, activation)"
        );
    }

    /// The X screen changed size: the desktop's monitors are asked for
    /// again, and (with the sync off, where nothing else would) the windows
    /// the new X screen leaves outside it are moved inside it, as a window
    /// manager fits them on a screen change: with the pointer clamped to
    /// the X screen, a window's far part would take its edge's clicks.
    ///
    /// Asking is all: the answer is what the sync follows (a layout that
    /// does not fit it is only a reason to wait for a fitting one). Judging
    /// the new X screen by the previous layout here would turn the sync off
    /// and on for nothing: a MonitorChanged's `GetMonitors` may be in
    /// flight, and the previous layout is all there is until it arrives.
    fn resized(&mut self) {
        if self.screen_mode() {
            return;
        }
        let Some(on) = self.sync.as_mut().map(|sync| {
            sync.ask_monitors();
            sync.on
        }) else {
            return;
        };
        self.publish_work_area();
        if self.sync.as_ref().is_some_and(|s| s.workspaces_published) {
            self.publish_desktop_geometry();
        }
        if on {
            // the desktop's layout is followed, and with it the windows
            return;
        }
        let frames: Vec<Frame> = self
            .windows
            .iter()
            .filter(|(_, s)| matches!(s.role, Role::Toplevel(_)))
            .map(|(w, s)| {
                // (a client's own shadow may lie past the edge)
                let (x, y, fw, fh) = decor::FrameGeom::client_side(self.frame_x(s.frame).csd)
                    .window_rect(
                        i32::from(s.x),
                        i32::from(s.y),
                        i32::from(s.width),
                        i32::from(s.height),
                    );
                (*w, (x, y), (fw, fh))
            })
            .collect();
        let (sw, sh) = (i32::from(self.screen.0), i32::from(self.screen.1));
        for (w, x, y) in off_screen(&frames, (sw, sh)) {
            let csd = self.frame_x(self.frame_of(w)).csd;
            let (x, y) = (x - csd[0], y - csd[2]);
            crate::vlog!(
                "-showwindows: {w:#x} is outside the {sw}x{sh} X screen: moved to {x}+{y}"
            );
            let _ = self
                .x
                .configure_window(w, &ConfigureWindowAux::new().x(x).y(y));
        }
    }

    /// Whether the desktop's monitors (as last reported) fit the X screen
    /// one to one: the sync goes on or off accordingly (each reason to keep
    /// it off is logged when it changes).
    fn sync_layout(&mut self) {
        let screen = self.screen;
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        let Some(monitors) = sync.monitors.as_deref().filter(|_| sync.available) else {
            return;
        };
        let fits = winsync::layout_fits(monitors, screen, sync.scale);
        match sync.follow(fits) {
            Turn::On => self.sync_turn(true),
            Turn::Off => self.sync_turn(false),
            Turn::AsIs => {}
        }
    }

    /// The geometry sync goes on (a full resync) or off (positions and sizes
    /// back to 0.1.2). Window state is not its business (`state_turn`): it
    /// keeps syncing while the extension is there.
    fn sync_turn(&mut self, on: bool) {
        // (it is in the layout before; the full resync has the place)
        self.first_place = None;
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        let was = std::mem::replace(&mut sync.on, on);
        if on {
            sync.tell(Request::GetState);
            // (the work area's atoms come and go with its properties)
            self.publish_work_area();
            crate::vlog!("-showwindows: window sync on: windows and the desktop follow each other");
        } else {
            sync.geo.reset();
            sync.due.clear();
            sync.sent_at.clear();
            sync.opacity_due.clear();
            sync.stack_echo.clear();
            sync.order.clear();
            sync.order_stamp = None;
            self.publish_client_list();
            if !was {
                return;
            }
            self.publish_work_area();
            // back to 0.1.2: the pointer maps from X's positions
            for s in self.windows.values_mut() {
                if matches!(s.role, Role::Toplevel(_)) {
                    (s.x, s.y) = s.at;
                }
            }
            crate::vlog!(
                "-showwindows: window sync off: positions and sizes keep the 0.1.2 behaviour until it is back"
            );
        }
    }

    /// The desktop's keyboard went to shown window `w`: it has the user's
    /// attention, so its demands-attention state ends, as mutter ends it when
    /// a window gets the focus (core/window.c:5054-5055; EWMH makes removing
    /// it the window manager's job; the desktop clears its own flag).
    fn sync_focused(&mut self, w: Window) {
        if let Some(s) = self.windows.get_mut(&w) {
            s.wm.attention = false;
        }
        self.sync_flags(w);
        self.publish_state(w);
    }

    /// `_NET_SUPPORTED` with what the sync carries out now (`reach`), and
    /// `_NET_ACTIVE_WINDOW` (kept while it is announced: while window state
    /// syncs).
    fn announce_sync(&self) {
        if !self.wm_announced {
            return;
        }
        let v = self.supported(self.reach());
        let _ = self.x.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_supported,
            AtomEnum::ATOM,
            &v,
        );
        if self.state_synced() || self.activation_bound() {
            self.set_active(self.keyboard_on);
        } else {
            let _ = self
                .x
                .delete_property(self.root, self.atoms.net_active_window);
        }
    }

    /// `_NET_WORKAREA` (one rectangle: the desktop's work area across its
    /// monitors) and `_GTK_WORKAREAS_D0` (one rectangle per monitor), as
    /// mutter publishes them on its own Xwayland, while the sync is on.
    ///
    /// They say what the desktop reported last: on MonitorsChanged that is
    /// the layout before the change until its answer comes, so they go with
    /// it (and a sync that goes off deletes them). Nothing is published
    /// before the first answer.
    fn publish_work_area(&mut self) {
        if self
            .sync
            .as_ref()
            .is_some_and(|s| s.available && s.has("workspaces"))
        {
            self.publish_workspace_areas();
            return;
        }
        // without the mirror: retire what it wrote (its own root properties
        // and the extra D<i>), but keep _NET_WORKAREA and D0 for the single
        // path below to replace in place, as before the mirror existed
        self.retire_workspaces();
        let screen = self.screen;
        let areas = self
            .sync
            .as_ref()
            .filter(|s| s.available && s.on)
            .and_then(|s| {
                let monitors = s.monitors.as_deref()?;
                let area = s.work_area(screen)?;
                let mut per_monitor = Vec::with_capacity(monitors.len() * 4);
                let space = s.geo.space();
                for m in monitors {
                    let w = space.to_x(m.work_area);
                    per_monitor
                        .extend_from_slice(&[w.x as u32, w.y as u32, w.w as u32, w.h as u32]);
                }
                let area = space.to_x(area);
                let area = [area.x as u32, area.y as u32, area.w as u32, area.h as u32];
                Some((area, per_monitor))
            });
        let (name, gtk) = (self.atoms.net_workarea, self.atoms.gtk_workareas_d0);
        match &areas {
            Some((area, per_monitor)) => {
                let set = |property, v: &[u32]| {
                    let _ = self.x.change_property32(
                        PropMode::REPLACE,
                        self.root,
                        property,
                        AtomEnum::CARDINAL,
                        v,
                    );
                };
                set(name, area);
                set(gtk, per_monitor);
            }
            None => {
                let _ = self.x.delete_property(self.root, name);
                let _ = self.x.delete_property(self.root, gtk);
            }
        }
        self.announce_work_area(areas.is_some());
    }

    /// The workspace mirror (feature `workspaces`): the root's workspace
    /// count, active index, names, X screen geometry and viewport; with
    /// `showing-desktop` also `_NET_SHOWING_DESKTOP`. None of them is a place
    /// on the desktop, so they follow it whether or not the geometry sync is
    /// on (the work areas: `publish_workspace_areas`).
    fn publish_workspaces(&mut self) {
        let Some(sync) = self
            .sync
            .as_ref()
            .filter(|s| s.available && s.has("workspaces"))
        else {
            return;
        };
        let Some(ws) = sync.workspaces.clone() else {
            return;
        };
        let set = |property, v: &[u32]| {
            let _ = self.x.change_property32(
                PropMode::REPLACE,
                self.root,
                property,
                AtomEnum::CARDINAL,
                v,
            );
        };
        let names = ws.list.iter().map(|w| w.name.as_str()).collect::<Vec<_>>();
        let says = (
            ws.list.len() as u32,
            sync.current_desktop.then_some(ws.active.max(0) as u32),
            desktop_names_bytes(&names),
        );
        // each only when it changes, as mutter has a signal for each
        let said = sync.workspaces_said.as_ref();
        if said.is_none() {
            self.publish_desktop_geometry();
            set(self.atoms.net_desktop_viewport, &[0, 0]);
        }
        if said.is_none_or(|s| s.0 != says.0) {
            set(self.atoms.net_number_of_desktops, &[says.0]);
        }
        if let Some(current) = says.1
            && said.is_none_or(|s| s.1 != says.1)
        {
            set(self.atoms.net_current_desktop, &[current]);
        }
        if said.is_none_or(|s| s.2 != says.2) {
            let _ = self.x.change_property8(
                PropMode::REPLACE,
                self.root,
                self.atoms.net_desktop_names,
                self.atoms.utf8_string,
                &says.2,
            );
        }
        // the show-desktop flag too (E9/W13)
        let showing = ws.showing_desktop.filter(|_| sync.has("showing-desktop"));
        if showing != sync.showing_desktop {
            match showing {
                Some(on) => set(self.atoms.net_showing_desktop, &[u32::from(on)]),
                None => {
                    let _ = self
                        .x
                        .delete_property(self.root, self.atoms.net_showing_desktop);
                }
            }
        }
        if let Some(sync) = self.sync.as_mut() {
            sync.workspaces_said = Some(says);
            sync.workspaces_published = true;
            sync.showing_desktop = showing;
        }
    }

    /// The mirror's `_NET_DESKTOP_GEOMETRY`: the X screen's size.
    fn publish_desktop_geometry(&self) {
        let _ = self.x.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_desktop_geometry,
            AtomEnum::CARDINAL,
            &[u32::from(self.screen.0), u32::from(self.screen.1)],
        );
    }

    /// The mirror's work areas: one `_NET_WORKAREA` rectangle per workspace
    /// and `_GTK_WORKAREAS_D<i>` per workspace (the stale ones of a longer
    /// list deleted), logical in the extension and X pixels here, while the
    /// geometry sync is on. While it is off the X screen does not hold the
    /// desktop's monitors and no place on it is one on the desktop: there is
    /// no work area then, and an app takes the whole X monitor.
    ///
    /// A new layout's are published once both its monitors, which decide
    /// whether the sync is on, and its work areas are known.
    fn publish_workspace_areas(&mut self) {
        let Some(sync) = self.sync.as_ref() else {
            return;
        };
        let Some(ws) = sync.workspaces.as_ref() else {
            self.delete_workspace_properties();
            self.announce_work_area(false);
            return;
        };
        if sync.monitors_asked || (sync.on && sync.workspaces_due) {
            return;
        }
        let areas = sync
            .on
            .then(|| workspace_area_properties(ws, sync.geo.space()));
        if areas == sync.workspace_areas {
            return;
        }
        let set = |property, v: &[u32]| {
            let _ = self.x.change_property32(
                PropMode::REPLACE,
                self.root,
                property,
                AtomEnum::CARDINAL,
                v,
            );
        };
        let mut n = 0;
        if let Some((all, per_workspace)) = &areas {
            n = per_workspace.len();
            set(self.atoms.net_workarea, all);
            for (i, per_monitor) in per_workspace.iter().enumerate() {
                if let Some(atom) = self.gtk_workareas_atom(i) {
                    set(atom, per_monitor);
                }
            }
        } else {
            let _ = self.x.delete_property(self.root, self.atoms.net_workarea);
        }
        for i in stale_workspace_slots(n, sync.workspace_slots) {
            if let Some(atom) = self.gtk_workareas_atom(i) {
                let _ = self.x.delete_property(self.root, atom);
            }
        }
        let on = areas.is_some();
        if let Some(sync) = self.sync.as_mut() {
            sync.workspace_slots = n;
            sync.workspace_areas = areas;
        }
        self.announce_work_area(on);
    }

    /// Retires the mirror's root properties when it stops being published:
    /// its own hints and the extra `_GTK_WORKAREAS_D<i>`, leaving
    /// `_NET_WORKAREA` and `_GTK_WORKAREAS_D0` for the single path to replace
    /// (as it did before the mirror).
    fn retire_workspaces(&mut self) {
        let Some(sync) = self.sync.as_ref() else {
            return;
        };
        if !sync.workspaces_published {
            return;
        }
        for property in [
            self.atoms.net_number_of_desktops,
            self.atoms.net_current_desktop,
            self.atoms.net_desktop_names,
            self.atoms.net_desktop_geometry,
            self.atoms.net_desktop_viewport,
            self.atoms.net_showing_desktop,
        ] {
            if property != 0 {
                let _ = self.x.delete_property(self.root, property);
            }
        }
        let slots = sync.workspace_slots;
        for i in stale_workspace_slots(1, slots) {
            if let Some(atom) = self.gtk_workareas_atom(i) {
                let _ = self.x.delete_property(self.root, atom);
            }
        }
        if let Some(sync) = self.sync.as_mut() {
            sync.workspace_slots = 0;
            sync.workspaces_said = None;
            sync.workspace_areas = None;
            sync.workspaces_published = false;
            sync.showing_desktop = None;
        }
    }

    /// Deletes the workspace mirror's root properties (and the per-workspace
    /// `_GTK_WORKAREAS_D<i>` from a list published before).
    fn delete_workspace_properties(&mut self) {
        if !self.sync.as_ref().is_some_and(|s| s.workspaces_published) {
            return;
        }
        for property in [
            self.atoms.net_number_of_desktops,
            self.atoms.net_current_desktop,
            self.atoms.net_desktop_names,
            self.atoms.net_desktop_geometry,
            self.atoms.net_desktop_viewport,
            self.atoms.net_showing_desktop,
            self.atoms.net_workarea,
        ] {
            if property != 0 {
                let _ = self.x.delete_property(self.root, property);
            }
        }
        if let Some(sync) = self.sync.as_ref() {
            let slots = sync.workspace_slots;
            for i in stale_workspace_slots(0, slots) {
                if let Some(atom) = self.gtk_workareas_atom(i) {
                    let _ = self.x.delete_property(self.root, atom);
                }
            }
        }
        if let Some(sync) = self.sync.as_mut() {
            sync.workspace_slots = 0;
            sync.workspaces_said = None;
            sync.workspace_areas = None;
            sync.workspaces_published = false;
            sync.showing_desktop = None;
        }
    }

    /// `_GTK_WORKAREAS_D<i>`'s atom (`D0` is interned at start).
    fn gtk_workareas_atom(&self, i: usize) -> Option<u32> {
        if i == 0 {
            return Some(self.atoms.gtk_workareas_d0);
        }
        let name = format!("_GTK_WORKAREAS_D{i}");
        self.x
            .intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    }

    /// `_NET_SUPPORTED` follows whether the work-area properties are published.
    fn announce_work_area(&mut self, on: bool) {
        if on != self.work_area {
            self.work_area = on;
            let v = self.supported(self.reach());
            let _ = self.x.change_property32(
                PropMode::REPLACE,
                self.root,
                self.atoms.net_supported,
                AtomEnum::ATOM,
                &v,
            );
        }
    }

    /// With window state synced, the root's `_NET_ACTIVE_WINDOW` is the
    /// shown toplevel with the desktop's keyboard (None while it is
    /// elsewhere), as EWMH asks of a window manager that announces it.
    /// (`-verbose` names the caller: the drag-and-drop measurement compares
    /// the writes with GNOME's own Xwayland's.)
    #[track_caller]
    fn set_active(&self, w: Option<Window>) {
        if !self.wm_announced || !(self.state_synced() || self.activation_bound()) {
            return;
        }
        let w = w.filter(|w| self.is_toplevel(*w)).unwrap_or(x11rb::NONE);
        crate::vlog!(
            "-showwindows: dispatch {} _NET_ACTIVE_WINDOW {w:#x} (from {})",
            self.dispatch_tag(),
            std::panic::Location::caller()
        );
        let _ = self.x.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_active_window,
            AtomEnum::WINDOW,
            &[w],
        );
    }

    /// Restacks the shown toplevels in X to the desktop's order (the desktop
    /// is the only stacking authority), the popups staying on top.
    fn restack_x(&mut self) {
        if !self.synced() {
            return;
        }
        let Some(sync) = self.sync.as_ref() else {
            return;
        };
        let desk: Vec<Window> = sync
            .order
            .iter()
            .copied()
            .filter(|w| {
                self.windows
                    .get(w)
                    .is_some_and(|s| matches!(s.role, Role::Toplevel(_)))
            })
            .collect();
        if desk.len() < 2 {
            return;
        }
        let Ok(Ok(tree)) = self.x.query_tree(self.root).map(|c| c.reply()) else {
            return;
        };
        let ops = winsync::restack_plan(&desk, &tree.children);
        if ops.is_empty() {
            return;
        }
        for (w, to) in &ops {
            let aux = match *to {
                winsync::Stack::Above(s) => ConfigureWindowAux::new()
                    .sibling(s)
                    .stack_mode(StackMode::ABOVE),
                winsync::Stack::Below(s) => ConfigureWindowAux::new()
                    .sibling(s)
                    .stack_mode(StackMode::BELOW),
            };
            let asked = self.x.configure_window(*w, &aux);
            if let Some(seq) = asked.ok().map(|c| c.sequence_number()) {
                self.own_restack(*w, seq);
            }
        }
        for p in self.popups.clone() {
            self.raise_x(p);
        }
        crate::vlog!(
            "-showwindows: X's stacking follows the desktop's ({} restack(s))",
            ops.len()
        );
    }

    /// The restack of toplevel `w` just asked of X, request `seq`, is the
    /// bridge's, not the client's (`sync_x_configured`). X stamps an event
    /// with the number of our request that it works on, or worked on last
    /// (`WriteEventsToClient`, dix/events.c), so the restack's event carries
    /// `seq` whatever is in flight behind it, and there is none when `w` is
    /// where it is to go already (`ConfigureWindow`, dix/window.c). The no-op
    /// gives whatever a client does later a later number.
    fn own_restack(&mut self, w: Window, seq: u64) {
        if let Some(sync) = self.sync.as_mut() {
            sync.stack_echo.insert(w, seq);
        }
        let _ = self.x.no_operation();
    }

    /// The client restacked its own toplevel `w`. A raise over what the
    /// desktop has above it is a request for the raise gating, and a lower
    /// below what the desktop has below it is a request to lower it. A
    /// sibling-relative restack in the middle of the shown windows is
    /// X-internal: it is no request to the desktop.
    fn x_restacked(&mut self, w: Window) {
        let Some((order, restack)) = self
            .sync
            .as_ref()
            .map(|sync| (sync.order.clone(), sync.has("restack")))
        else {
            return;
        };
        let Ok(Ok(tree)) = self.x.query_tree(self.root).map(|c| c.reply()) else {
            return;
        };
        let raise = winsync::raised_over_desktop(w, &order, &tree.children)
            && winsync::at_desktop_top(w, &order, &tree.children);
        let lower = winsync::lowered_below_desktop(w, &order, &tree.children)
            && winsync::at_desktop_bottom(w, &order, &tree.children);
        if raise {
            self.raise_request(w, "raises itself");
        } else if lower && restack {
            if let Some(sync) = self.sync.as_mut() {
                sync.tell(Request::Lower { xid: w });
            }
            crate::vlog!("-showwindows: {w:#x} lowers itself: the desktop is asked to lower it");
            // X already has it lowered: the desktop's Restacked brings the
            // order back, without raising it again meanwhile
            return;
        }
        // back to the desktop's order even when the raise activates the
        // window: the desktop may keep something above it (a keep-above
        // palette, its own modal dialog) and then sends no new order; if it
        // does raise it, its Restacked brings X along
        self.restack_x();
    }

    /// `w`'s `_NET_WM_USER_TIME`, as mutter reads it (through its
    /// `_NET_WM_USER_TIME_WINDOW` when the window has one).
    fn user_time(&self, w: Window) -> Option<u32> {
        let target =
            match grabs::read_user_time_window(&self.x, self.atoms.net_wm_user_time_window, w) {
                Some(0) => return None,
                Some(utw) => utw,
                None => w,
            };
        let r = self
            .x
            .get_property(
                false,
                target,
                self.atoms.net_wm_user_time,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?;
        if r.format != 32 {
            return None;
        }
        r.value32()?.next()
    }

    /// Who holds the keyboard, and the focus window's user time.
    fn keyboard_facts(&self) -> (Kbd, Option<u32>) {
        let keyboard = match self.keyboard_on {
            Some(w) => match self.windows.get(&w) {
                Some(s) => Kbd::Ours {
                    xid: w,
                    app: s.client,
                },
                None if w == self.root => Kbd::Ours { xid: w, app: 0 },
                None => Kbd::Foreign,
            },
            None if self.keyboard_away => Kbd::Foreign,
            None => Kbd::None,
        };
        let focus_user_time = self.keyboard_on.and_then(|w| self.user_time(w));
        (keyboard, focus_user_time)
    }

    /// The facts `activation::decide` judges a request of `target_app` on.
    fn activation_facts(&self, target_app: u32) -> Facts {
        let (keyboard, focus_user_time) = self.keyboard_facts();
        let same_app = matches!(keyboard, Kbd::Ours { app, .. } if app == target_app);
        Facts {
            keyboard,
            last_input: self.last_input,
            same_app,
            now_c_ms: monotonic_ms()
                .or_else(|| self.last_input.map(|i| i.c_ms))
                .unwrap_or(0),
            focus_user_time,
        }
    }

    /// An X client asks to raise `w` (design_x_capability_gaps.md A2): raise
    /// only while its application has the keyboard, or when its user time is
    /// not older than the focus window's; else it demands attention.
    fn raise_request(&mut self, w: Window, why: &str) -> Do {
        let Some(app) = self.windows.get(&w).map(|s| s.client) else {
            return Do::Nothing;
        };
        let user_time = self.user_time(w);
        let facts = self.activation_facts(app);
        let d = activation::decide(&ActRequest::Raise { user_time }, &facts);
        self.apply_activation(w, d, why)
    }

    /// `w`'s user time as the extension's `RaiseIf` compares it: in
    /// compositor time, translated through the last input's paired clocks
    /// as A1 translates an activation's X timestamp. Without a user time
    /// (or without a pair to translate it with) it is now, which is what
    /// A1 uses then.
    fn raise_timestamp(&self, w: Window) -> u32 {
        let now = monotonic_ms()
            .or_else(|| self.last_input.map(|i| i.c_ms))
            .unwrap_or(0);
        match self.user_time(w) {
            Some(0) => 0,
            Some(time) => self
                .last_input
                .map_or(now, |input| activation::translate(time, input)),
            None => now,
        }
    }

    /// Tells the desktop to raise `w` without taking the focus: `RaiseIf`
    /// with its user time when the extension has `restack` (mutter's rule
    /// against the real focus window, native or not), else the old `Raise`.
    fn send_raise(&mut self, w: Window) {
        let timestamp = self.raise_timestamp(w);
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        if sync.has("restack") {
            sync.tell(Request::RaiseIf { xid: w, timestamp });
        } else {
            sync.tell(Request::Raise { xid: w });
        }
    }

    /// Uses the tray's GNOME activation token for `w`'s client, if there is
    /// one: mutter checks the token itself, so the request skips A1's rule.
    fn tray_activation(&mut self, w: Window, why: &str) -> bool {
        let Some(activation) = self.activation.clone() else {
            return false;
        };
        let Some(surface) = self.windows.get(&w).map(|s| s.surface.clone()) else {
            return false;
        };
        let Some(token) = self.tray_tokens.take(self.client_of(w)) else {
            return false;
        };
        if !send_activate(&activation, &token, &surface) {
            return false;
        }
        crate::vlog!(
            "-showwindows: {w:#x} {why}: activated with the tray's GNOME activation token"
        );
        true
    }

    /// `_NET_ACTIVE_WINDOW` of `w`: mutter's activation rule, with the
    /// request's source indication and X timestamp. The tray's token comes
    /// first: it is the native check.
    fn net_active_window(&mut self, w: Window, source: u32, x_time: u32, why: &str) -> Do {
        let Some(app) = self.windows.get(&w).map(|s| s.client) else {
            return Do::Nothing;
        };
        if self.tray_activation(w, why) {
            return Do::Activate(monotonic_ms().unwrap_or(0));
        }
        let facts = self.activation_facts(app);
        let d = activation::decide(&ActRequest::Activate { source, x_time }, &facts);
        self.apply_activation(w, d, why)
    }

    /// The shown window that has the input (and the serial an xdg_activation
    /// token can name): the keyboard's focus window with its enter serial
    /// (valid for as long as that focus lasts), else the pointer's window
    /// with the last button press serial. None: no input a token could claim,
    /// so GNOME shows the window is ready (attention) instead.
    fn activation_input(&self) -> Option<(Window, u32)> {
        if !self.keyboard_away
            && let Some(f) = self.keyboard_on
            && self.windows.contains_key(&f)
        {
            return Some((f, self.keyboard_enter_serial));
        }
        if self.press_serial != 0
            && let Some(p) = self.pointer_on
            && self.windows.contains_key(&p)
        {
            return Some((p, self.press_serial));
        }
        None
    }

    /// Hands shown toplevel `w`'s GNOME startup id to `xdg_activation_v1`
    /// (A4), so the launch completes and GNOME focuses the window by its own
    /// rule, as on its Xwayland. Each id is used once per bridge (an app that
    /// keeps its property must not activate on every PropertyNotify).
    fn hand_startup_id(&mut self, w: Window) {
        self.hand_startup_id_from(w, None);
    }

    /// [`State::hand_startup_id`] reading the property from `source` (the
    /// window whose PropertyNotify named it), or from `w` and its client
    /// leader at map.
    fn hand_startup_id_from(&mut self, w: Window, source: Option<Window>) {
        if !self.activation_toplevel(w) {
            return;
        }
        let id = match source {
            Some(source) => self.startup_id_property(source),
            None => self.startup_id_for(w),
        };
        let Some(id) = id else {
            return;
        };
        if !self.startup_ids.take(&id) {
            return;
        }
        let Some(activation) = self.activation.clone() else {
            return;
        };
        let Some(surface) = self.windows.get(&w).map(|s| s.surface.clone()) else {
            return;
        };
        if send_activate(&activation, &id, &surface) {
            crate::vlog!("-showwindows: {w:#x}: startup id {id} handed to the desktop");
        }
    }

    /// Asks xdg_activation for a token for shown toplevel `w`, with the input
    /// the activation claims (`activation_input`: the surface with the input
    /// and its serial) or without one (attention: GNOME shows the window is
    /// ready instead of focusing it). The target surface is only named in the
    /// `activate` that uses the token: mutter checks the token's surface and
    /// serial against the surface that has the input. `ActivationTarget`
    /// keeps the X window to check it is still shown, and the token is used
    /// once and destroyed.
    fn request_activation_token(
        &mut self,
        w: Window,
        input: Option<(Window, u32)>,
        why: &str,
    ) -> bool {
        let Some(activation) = self.activation.clone() else {
            return false;
        };
        let Some(surface) = self.windows.get(&w).map(|s| s.surface.clone()) else {
            return false;
        };
        let token = activation.get_activation_token(
            &self.qh,
            ActivationTarget {
                window: w,
                surface: surface.clone(),
            },
        );
        let named = input.and_then(|(source, serial)| {
            let source = self.windows.get(&source)?;
            Some((source.surface.clone(), serial, self.seat.clone()?))
        });
        let with_serial = named.is_some();
        if let Some((source, serial, seat)) = named {
            token.set_serial(serial, &seat);
            token.set_surface(&source);
        }
        token.commit();
        self.activation_tokens.push(token);
        crate::vlog!(
            "-showwindows: {w:#x} {why}: asked xdg_activation for a token{}",
            if with_serial {
                " with the input's surface and serial"
            } else {
                " without a serial (attention)"
            }
        );
        true
    }

    /// Carries an activation decision out against the desktop. With window
    /// state synced the extension is the path; otherwise xdg_activation is
    /// (a granted activation activates, a refusal demands attention).
    fn apply_activation(&mut self, w: Window, d: Do, why: &str) -> Do {
        match d {
            Do::Activate(timestamp) => {
                if !self.state_synced() {
                    if !self.activation_bound() {
                        return Do::Nothing;
                    }
                    // Already focused: there is nothing GNOME could show.
                    if self.keyboard_on == Some(w) {
                        crate::vlog!("-showwindows: {w:#x} {why}: already focused");
                        return Do::Nothing;
                    }
                    let input = self.activation_input();
                    if self.request_activation_token(w, input, why) {
                        crate::vlog!(
                            "-showwindows: {w:#x} {why}: activation token asked (timestamp {timestamp})"
                        );
                        return Do::Activate(timestamp);
                    }
                    return Do::Nothing;
                }
                // Already focused: raising is enough, and only if something
                // is above it (calling Activate again would cost a roundtrip
                // for nothing).
                if self.keyboard_on == Some(w) {
                    let top = self.sync.as_ref().and_then(|s| s.order.last().copied()) == Some(w);
                    if top {
                        crate::vlog!("-showwindows: {w:#x} {why}: already focused");
                        return Do::Nothing;
                    }
                    self.send_raise(w);
                    crate::vlog!("-showwindows: {w:#x} {why}: already focused, raised");
                    return Do::RaiseOnly;
                }
                let Some(sync) = self.sync.as_mut() else {
                    return Do::Nothing;
                };
                sync.tell(Request::Activate { xid: w, timestamp });
                crate::vlog!("-showwindows: {w:#x} {why}: activated with timestamp {timestamp}");
                Do::Activate(timestamp)
            }
            Do::RaiseOnly => {
                if self.sync.is_none() {
                    crate::vlog!(
                        "-showwindows: {w:#x} {why}: no extension, a raise alone is not carried out"
                    );
                    return Do::Nothing;
                }
                self.send_raise(w);
                crate::vlog!("-showwindows: {w:#x} {why}: raised");
                Do::RaiseOnly
            }
            Do::DemandAttention => {
                if !self.state_synced() {
                    if !self.activation_bound() {
                        crate::vlog!(
                            "-showwindows: {w:#x} {why}: no extension or xdg_activation, ignored"
                        );
                        return Do::Nothing;
                    }
                    crate::vlog!(
                        "-showwindows: {w:#x} {why}: refused by GNOME's rule, it demands attention instead"
                    );
                    // the window manager's own demands-attention, as mutter
                    // sets it for an activation it refuses
                    if let Some(s) = self.windows.get_mut(&w) {
                        s.wm.attention = true;
                    }
                    self.sync_flags(w);
                    return Do::DemandAttention;
                }
                let forward = self
                    .sync
                    .as_mut()
                    .is_some_and(|s| s.gate.refuse(w, Instant::now()));
                if !forward {
                    crate::vlog!("-showwindows: {w:#x} {why}: refused again, ignored");
                    return Do::Nothing;
                }
                crate::vlog!(
                    "-showwindows: {w:#x} {why}: refused by GNOME's rule, it demands attention instead"
                );
                // the window manager's own demands-attention, as mutter sets
                // it for an activation it refuses (core/window.c:3850)
                if let Some(s) = self.windows.get_mut(&w) {
                    s.wm.attention = true;
                }
                self.ask_attention(w);
                self.sync_flags(w);
                Do::DemandAttention
            }
            other => other,
        }
    }

    /// The window manager is asked to make shown toplevel `w` demand
    /// attention (a refused activation, the client's `_NET_WM_STATE`
    /// request): its next `sync_flags` tells the desktop again even when it
    /// was told so already, because the desktop decides at each request
    /// (`winsync::Attention::ask`). Only while window state syncs: when the
    /// extension comes back, `state_turn` tells what the state has then.
    fn ask_attention(&mut self, w: Window) {
        if self.state_synced_toplevel(w)
            && let Some(sync) = self.sync.as_mut()
        {
            sync.attention.ask(w);
        }
    }

    /// Tells the desktop whether shown toplevel `w` is never focusable (E14): an
    /// override-redirect toplevel, or a window whose WM_HINTS input is false and that has no
    /// WM_TAKE_FOCUS. Sent again when the hints change after map.
    fn sync_no_focus(&mut self, w: Window) {
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        if !matches!(s.role, Role::Toplevel(_)) {
            return;
        }
        let told = s.no_focus_told;
        let on = s.or_toplevel || self.takes_no_input(w);
        if on == told || !self.has_no_focus() {
            return;
        }
        if let Some(sync) = self.sync.as_mut() {
            sync.tell(Request::SetNoFocus { xid: w, on });
        }
        if let Some(s) = self.windows.get_mut(&w) {
            s.no_focus_told = on;
        }
    }

    /// Keep-above and attention of shown toplevel `w`, from the window
    /// manager's state (`Shown::wm`: what the client asked, the desktop's
    /// Always on Top) and WM_HINTS urgency, told to the desktop on change (a
    /// transient child of an above window is above too: `winsync::Layers`);
    /// what the desktop then carries out is published in `_NET_WM_STATE`.
    /// Without the extension an attention request asks xdg_activation for a
    /// token without a serial (it cannot be withdrawn once GNOME shows it).
    fn sync_flags(&mut self, w: Window) {
        let synced = self.state_synced_toplevel(w);
        if !synced && !self.activation_toplevel(w) {
            return;
        }
        let focused = self.keyboard_on == Some(w);
        let urgent = winsync::urgent(&self.wm_hints(w));
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        // a window with the desktop's keyboard has the user's attention: its
        // demands-attention ends, as mutter's does at focus
        if focused {
            s.wm.attention = false;
        }
        let (parent, above, below) = (s.parent, s.wm.above, s.wm.below);
        let attention = !focused && (s.wm.attention || urgent);
        if !synced {
            let told = self.xdg_attention.hint(w, attention);
            if told == Some(true) {
                self.request_activation_token(w, None, "demands attention");
            }
            self.publish_state(w);
            return;
        }
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        sync.layers.set(w, above, parent);
        let told = sync.layers.changes();
        for &(x, on) in &told {
            sync.tell(Request::SetAbove { xid: x, on });
            crate::log!(
                "-showwindows: {x:#x} {}",
                if on {
                    "stays above other windows"
                } else {
                    "no longer stays above other windows"
                }
            );
        }
        let mut told_below = Vec::new();
        if sync.has("below") {
            sync.below.set(w, below);
            told_below = sync.below.changes();
            for &(x, on) in &told_below {
                sync.tell(Request::SetBelow { xid: x, on });
                crate::log!(
                    "-showwindows: {x:#x} {}",
                    if on {
                        "stays below other windows"
                    } else {
                        "no longer stays below other windows"
                    }
                );
            }
        }
        let attention = sync.attention.hint(w, attention);
        if let Some(on) = attention {
            sync.tell(Request::SetDemandsAttention { xid: w, on });
            crate::log!(
                "-showwindows: {w:#x} {}",
                if on {
                    "demands attention"
                } else {
                    "no longer demands attention"
                }
            );
        }
        for (x, _) in told.iter().chain(told_below.iter()) {
            if *x != w {
                self.publish_state(*x);
            }
        }
        self.publish_state(w);
    }

    /// Shown window `w` went away.
    fn sync_forget(&mut self, w: Window) {
        if self.held_on == Some(w) {
            self.held_on = None;
        }
        self.xdg_attention.forget(w);
        let state = self.state_synced();
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        sync.geo.forget(w);
        sync.gate.forget_window(w);
        sync.attention.forget(w);
        sync.layers.forget(w);
        sync.below.forget(w);
        sync.stamps.forget(w);
        sync.stack_echo.remove(&w);
        sync.sent_at.remove(&w);
        sync.retried.remove(&w);
        sync.waiting.retain(|r| r.xid() != Some(w));
        sync.shows.remove(&w);
        sync.due.remove(&w);
        sync.opacity_sent.remove(&w);
        sync.opacity_sent_at.remove(&w);
        sync.opacity_due.remove(&w);
        sync.order.retain(|x| *x != w);
        if state {
            // its transient children no longer inherit its keep-above
            for (x, on) in sync.layers.changes() {
                sync.tell(Request::SetAbove { xid: x, on });
            }
        }
    }

    // ---- -showscreen ----

    fn show_screen(&mut self, qh: &QueueHandle<State>, display: u32) -> Result<(), AnyError> {
        let (sw, sh) = self.screen;
        if frame_bytes(sw, sh).is_none() {
            return Err("the X screen is too big to show".into());
        }
        let formats = self.x.render_query_pict_formats()?.reply()?;
        let mut by_visual = HashMap::new();
        for s in &formats.screens {
            for d in &s.depths {
                for v in &d.visuals {
                    by_visual.insert(v.visual, v.format);
                }
            }
        }
        let root_visual = self
            .x
            .setup()
            .roots
            .iter()
            .find(|s| s.root == self.root)
            .map(|s| s.root_visual);
        let canvas_format = root_visual
            .and_then(|v| by_visual.get(&v).copied())
            .ok_or("no picture format for the root")?;
        let pixmap = self.x.generate_id()?;
        let depth = self
            .x
            .setup()
            .roots
            .iter()
            .find(|s| s.root == self.root)
            .map_or(24, |s| s.root_depth);
        self.x.create_pixmap(depth, pixmap, self.root, sw, sh)?;
        let picture = self.x.generate_id()?;
        self.x.render_create_picture(
            picture,
            pixmap,
            canvas_format,
            &render::CreatePictureAux::new(),
        )?;
        self.canvas = Some(Canvas {
            pixmap,
            picture,
            members: HashMap::new(),
            order: Vec::new(),
            restacked: true,
            formats: by_visual,
            focus: None,
            scale: 1.0,
        });
        let compositor = self.compositor.as_ref().expect("checked at start");
        let wm_base = self.wm_base.as_ref().expect("checked at start");
        let surface = self.surfaces.create(compositor, qh, self.root);
        let xdg_surface = wm_base.get_xdg_surface(&surface, qh, self.root);
        let toplevel = xdg_surface.get_toplevel(qh, self.root);
        self.tag(&toplevel, self.root);
        send_title(&toplevel, &screen_title(display));
        send_app_id(&toplevel, SCREEN_APP_ID);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&surface, qh, ()));
        if viewport.is_some() {
            // fill the work area, scaled to fit (the X screen is the
            // desktop's size, which a window on it can't be)
            toplevel.set_maximized();
        }
        surface.commit();
        crate::log!("-showscreen: showing the {sw}x{sh} X screen as one window");
        let scales = self.next_scales();
        self.windows.insert(
            self.root,
            Shown {
                x: 0,
                y: 0,
                width: sw,
                height: sh,
                at: (0, 0),
                border: 0,
                above: None,
                depth: 24,
                shape: None,
                input: None,
                input_shaped: false,
                input_for: None,
                auto_empty: false,
                damage: 0,
                pixmap: None,
                source_picture: None,
                opaque_told: None,
                render_failed: false,
                #[cfg(test)]
                force_render: None,
                #[cfg(test)]
                render_fallbacks: 0,
                #[cfg(test)]
                render_frames: 0,
                #[cfg(test)]
                mask_frames: 0,
                surface,
                xdg_surface,
                viewport: None,
                fractional: None,
                role: Role::Screen { toplevel, viewport },
                or_toplevel: false,
                tag_show: 0,
                no_focus_told: false,
                configured: false,
                buffers: None,
                dirty: true,
                damage_rects: Vec::new(),
                frames: 0,
                frame_pending: false,
                suspended: false,
                suspended_damage: 0,
                reposition_token: None,
                committed_at: None,
                client: 0,
                client_leader: None,
                app_id: String::new(),
                app_matched: false,
                gtk_surface: None,
                gtk_props: gtkshell::Properties::default(),
                iconic: false,
                initial_minimized: false,
                parent: None,
                dialog: None,
                maximized: false,
                fullscreen: false,
                tiles: 0,
                resizing: false,
                dragged: DraggedSide::default(),
                wm: wmstate::WinState::default(),
                visible: None,
                opacity: 255,
                kind: wmstate::Type::Normal,
                skip_taskbar: false,
                skip_pager: false,
                desktop_hides: None,
                property: wmstate::Property::default(),
                edges: csd::EdgeHint::default(),
                allowed: wmstate::AllowedHint::default(),
                answers: wmstate::Answers::default(),
                asked: (false, false),
                fullscreen_due: Vec::new(),
                fullscreen_after: None,
                told: told::Told::default(),
                told_due: None,
                first_size: false,
                first_axes: None,
                axes: wmstate::AskedAxes::default(),
                own_size: None,
                bounds: None,
                bounds_used: false,
                capabilities: None,
                resized: None,
                state_sizes: StateSizes::default(),
                p1_grouped: false,
                p1_waiting: false,
                p2_moves: 0,
                present: None,
                frame: decor::FrameGeom::NONE,
                frame_target: None,
                reheaded: None,
                decision: decor::Decision::NONE,
                csd: None,
                rescaled: None,
                shadow_due: None,
                press_serial: 0,
                chrome: None,
                window_geometry: None,
                may_grab_keyboard: None,
                shortcuts: None,
                grant_told: None,
                grant_confirmed: None,
                grant_failed: false,
                scales,
                ack: configack::ConfigureAck::default(),
                commit_hold: CommitHold::default(),
                limits: Limits::default(),
                ping: ping::Ping::default(),
                frame_sync: framesync::FrameSync::default(),
                deferred_resize: None,
                blank: None,
            },
        );
        self.resolve_pending_keyboard_grabs();
        Ok(())
    }

    /// The compositor's size for the screen window: scale to fit it.
    fn rescale(&mut self, width: i32, height: i32) {
        let (scale, (dw, dh)) = screen_fit(self.screen, (width, height));
        let Some(c) = self.canvas.as_mut() else {
            return;
        };
        if (scale - c.scale).abs() < 1e-6 {
            return;
        }
        c.scale = scale;
        if let Some(Shown {
            role: Role::Screen {
                viewport: Some(v), ..
            },
            ..
        }) = self.windows.get(&self.root)
        {
            v.set_destination(dw, dh);
            crate::log!("-showscreen: shown at {dw}x{dh} (scale {scale:.3})");
        }
        self.screen_dirty();
    }

    fn screen_dirty(&mut self) {
        if let Some(s) = self.windows.get_mut(&self.root) {
            s.dirty = true;
        }
        self.paint(self.root);
    }

    fn add_member(
        &mut self,
        w: Window,
        override_redirect: bool,
        visual: u32,
    ) -> Result<(), AnyError> {
        if self
            .canvas
            .as_ref()
            .is_some_and(|c| c.members.contains_key(&w))
        {
            return Ok(());
        }
        let format = self
            .canvas
            .as_ref()
            .and_then(|c| c.formats.get(&visual).copied())
            .ok_or("no picture format")?;
        let (mut x, mut y, mut width, mut height, depth, damage, _, _) = self.watch(w)?;
        if !override_redirect {
            // no window manager keeps a managed window on the screen: one
            // bigger than the screen (OBS asks for 1280x960 on 1280x720) or
            // off it has parts no pointer can reach, so fit it, as a window
            // manager would
            let (sw, sh) = self.screen;
            let (fw, fh) = (width.min(sw), height.min(sh));
            let (fx, fy) = (fit(x, fw, i32::from(sw)), fit(y, fh, i32::from(sh)));
            if (fx, fy, fw, fh) != (x, y, width, height) {
                let g = self.x.get_geometry(w)?.reply()?;
                let b = 2 * g.border_width;
                crate::log!(
                    "-showscreen: fitting {w:#x} {width}x{height}+{x}+{y} into the screen: {fw}x{fh}+{fx}+{fy}"
                );
                self.x.configure_window(
                    w,
                    &ConfigureWindowAux::new()
                        .x(i32::from(fx))
                        .y(i32::from(fy))
                        .width(u32::from(fw.saturating_sub(b).max(1)))
                        .height(u32::from(fh.saturating_sub(b).max(1))),
                )?;
                (x, y, width, height) = (fx, fy, fw, fh);
            }
        }
        let no_input = !override_redirect && self.takes_no_input(w);
        if !override_redirect {
            self.adopt_client(w);
        }
        crate::log!(
            "-showscreen: compositing {w:#x} {:?} {}x{}+{}+{}{}",
            self.title(w),
            width,
            height,
            x,
            y,
            if override_redirect {
                " (override-redirect)"
            } else {
                ""
            }
        );
        let c = self.canvas.as_mut().expect("screen mode");
        c.members.insert(
            w,
            Member {
                x,
                y,
                width,
                height,
                depth,
                format,
                damage,
                pixmap: None,
                picture: None,
                override_redirect,
                no_input,
                may_grab_keyboard: None,
            },
        );
        c.restacked = true;
        // a new managed window gets the keyboard, as under a window manager
        if !override_redirect && !no_input {
            c.focus = Some(w);
            if self.keyboard_on == Some(self.root) {
                self.focus_x(w);
            }
        }
        if !override_redirect {
            self.note_grab_verdict(w);
        }
        self.screen_dirty();
        Ok(())
    }

    fn drop_pixmap(x: &RustConnection, m: &mut Member) {
        if let Some(p) = m.picture.take() {
            let _ = x.render_free_picture(p);
        }
        if let Some(p) = m.pixmap.take() {
            let _ = x.free_pixmap(p);
        }
    }

    fn remove_member(&mut self, w: Window) {
        let Some(c) = self.canvas.as_mut() else {
            return;
        };
        let Some(mut m) = c.members.remove(&w) else {
            return;
        };
        // as in hide(): the window and its Damage may be gone already
        super::destroy_damage(&self.x, m.damage);
        Self::drop_pixmap(&self.x, &mut m);
        c.restacked = true;
        if c.focus == Some(w) {
            // the topmost managed window left takes the keyboard
            c.focus = c
                .order
                .iter()
                .rev()
                .find(|o| {
                    c.members
                        .get(o)
                        .is_some_and(|m| !m.override_redirect && !m.no_input)
                })
                .copied();
            if let Some(f) = c.focus
                && self.keyboard_on == Some(self.root)
            {
                self.focus_x(f);
            }
        }
        if self.x_focus == Some(w) {
            self.x_focus = None;
        }
        self.screen_dirty();
    }

    /// Composites the screen's windows onto the canvas; the canvas pixmap.
    fn compose(&mut self) -> Result<u32, AnyError> {
        let (sw, sh) = self.screen;
        let restack = self.canvas.as_ref().is_some_and(|c| c.restacked);
        if restack {
            let order = self.x.query_tree(self.root)?.reply()?.children;
            let c = self.canvas.as_mut().expect("screen mode");
            c.order = order
                .into_iter()
                .filter(|w| c.members.contains_key(w))
                .collect();
            c.restacked = false;
        }
        let c = self.canvas.as_mut().expect("screen mode");
        self.x.render_fill_rectangles(
            render::PictOp::SRC,
            c.picture,
            SCREEN_BG,
            &[x11rb::protocol::xproto::Rectangle {
                x: 0,
                y: 0,
                width: sw,
                height: sh,
            }],
        )?;
        for w in c.order.clone() {
            let Some(m) = c.members.get_mut(&w) else {
                continue;
            };
            if m.picture.is_none() {
                let p = self.x.generate_id()?;
                if composite::name_window_pixmap(&self.x, w, p)?
                    .check()
                    .is_err()
                {
                    continue;
                }
                let pic = self.x.generate_id()?;
                self.x
                    .render_create_picture(pic, p, m.format, &render::CreatePictureAux::new())?;
                m.pixmap = Some(p);
                m.picture = Some(pic);
            }
            let op = if m.depth == 32 {
                render::PictOp::OVER
            } else {
                render::PictOp::SRC
            };
            self.x.render_composite(
                op,
                m.picture.expect("named above"),
                x11rb::NONE,
                c.picture,
                0,
                0,
                0,
                0,
                m.x,
                m.y,
                m.width,
                m.height,
            )?;
        }
        Ok(c.pixmap)
    }

    /// `-showscreen`: a click gives the keyboard to (and raises) the
    /// managed window under the pointer, as a click-to-focus window manager.
    /// Returns the window under the pointer, managed or not.
    fn click_to_focus(&mut self) -> Option<Window> {
        let (px, py) = self.last_pos.or_else(|| self.query_pointer())?;
        let c = self.canvas.as_mut()?;
        let hit = c.order.iter().rev().copied().find(|w| {
            c.members.get(w).is_some_and(|m| {
                px >= m.x
                    && py >= m.y
                    && i32::from(px) < i32::from(m.x) + i32::from(m.width)
                    && i32::from(py) < i32::from(m.y) + i32::from(m.height)
            })
        });
        let w = hit?;
        let m = &c.members[&w];
        if m.override_redirect || m.no_input {
            return hit; // a menu, or a window that never takes the keyboard
        }
        c.focus = Some(w);
        // the click through the seat goes after the raise and the focus
        self.x_requests_sent();
        let _ = self
            .x
            .configure_window(w, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        self.focus_x(w);
        hit
    }
}

fn memfd(len: usize) -> Result<OwnedFd, AnyError> {
    let fd = unsafe { libc::memfd_create(c"xwlbridge-window".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(fd)
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &WlConnection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            // The seat's devices come and go (a pointer is a capability only
            // while some pointer device exists: on a headless or remote
            // desktop that may be a remote-desktop session's virtual one), and
            // a wl_pointer of a capability that went away gets no events any
            // more: let it go, and take a new one when it is back.
            if caps.contains(wl_seat::Capability::Pointer) {
                if state.pointer.is_none() {
                    let p = seat.get_pointer(qh, ());
                    state.cursor_shape = state
                        .cursor_shape_manager
                        .as_ref()
                        .map(|m| m.get_pointer(&p, qh, ()));
                    state.pointer = Some(p);
                    state.ensure_relative_pointer();
                }
            } else if let Some(p) = state.pointer.take() {
                crate::vlog!("-showwindows: the seat has no pointer now");
                state.release_buttons();
                state.pointer_on = None;
                state.pointer_entered = false;
                state.pointer_target = None;
                // (mutter sends no leave then: the title bar's own presses
                // end here, their releases do not come)
                state.frame_buttons.clear();
                state.control_left();
                scroll_forgets(
                    &mut state.axis_rest,
                    &mut state.axis_source,
                    &mut state.axis_discrete_seen,
                );
                if state.lock.is_some() {
                    state.unlock();
                }
                // the relative pointer goes before its wl_pointer
                state.drop_relative_pointer();
                if p.version() >= 3 {
                    p.release();
                }
            }
            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
            } else if let Some(k) = state.keyboard.take() {
                crate::vlog!("-showwindows: the seat has no keyboard now");
                // (the XTest releases after what the seat was sent, as for
                // the keyboard's leave)
                state.x_input_follows();
                state.release_keys();
                state.keyboard_on = None;
                if k.version() >= 3 {
                    k.release();
                }
            }
            if caps.contains(wl_seat::Capability::Touch) {
                if state.touch.is_none() {
                    state.touch = Some(seat.get_touch(qh, ()));
                }
            } else if let Some(t) = state.touch.take() {
                crate::vlog!("-showwindows: the seat has no touch now");
                state.touch_down = 0;
                if touch_emulation_ends(&mut state.touch_emulating) {
                    state.button(0x110, false);
                }
                if t.version() >= 3 {
                    t.release();
                }
            }
        }
    }
}

/// Answers the compositor's xdg_wm_base pings on a queue and thread of its
/// own (see `spawn_pinger`).
struct Pinger;

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Pinger {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
            crate::vlog!("-showwindows: answered the compositor's ping {serial}");
        }
    }
}

/// The compositor pings this client to see that it is alive, and offers to
/// force-quit one that does not answer within seconds - which would kill the
/// bridge and every X client on its display at once. The main loop can wait
/// on the X server (a reply held up while another X client grabs the
/// server, e.g. a screenshot tool selecting a region), so pings are answered
/// here, on a queue of their own: xdg_wm_base is bound to it (objects made
/// from it name their own queue, the main one). Meanwhile shown windows just
/// do not update, as every X window freezes on Xorg during a server grab.
fn spawn_pinger(wl: &WlConnection) -> std::io::Result<QueueHandle<Pinger>> {
    let queue: EventQueue<Pinger> = wl.new_event_queue();
    let qh = queue.handle();
    serve_pings(queue)?;
    Ok(qh)
}

/// The ping thread, on `queue`. Both threads read the connection, so a ping
/// is often read by the reverse thread and only queued here: the thread waits
/// with the queue's wake-up (wlwait), not with `EventQueue::blocking_dispatch`,
/// which can sleep through such a ping.
fn serve_pings(mut queue: EventQueue<Pinger>) -> std::io::Result<()> {
    let wake = wlwait::QueueWake::new()?;
    std::thread::Builder::new()
        .name("showwindows-ping".into())
        .spawn(move || {
            let e = wake.serve(&mut queue, &mut Pinger);
            crate::vlog!("-showwindows: the ping thread stopped: {e}");
        })?;
    Ok(())
}

impl Dispatch<xdg_surface::XdgSurface, Window> for State {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        w: &Window,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            let root = *w == state.root;
            match state.windows.get_mut(w) {
                // a toplevel shown from its own buffers acks with the commit
                // that answers the configure: the next one, after X's answer
                // when the configure asked X for a size (configack.rs)
                Some(s) if !root && matches!(s.role, Role::Toplevel(_)) && s.present.is_none() => {
                    s.ack.configured(serial);
                    s.configured = true;
                    s.dirty = true;
                }
                Some(s) => {
                    xdg_surface.ack_configure(serial);
                    s.configured = true;
                    // an ack must be followed by a commit; a fresh frame does it
                    s.dirty = true;
                }
                None => xdg_surface.ack_configure(serial),
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, Window> for State {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        w: &Window,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Close => state.close.push((*w, None)),
            xdg_toplevel::Event::ConfigureBounds { width, height } => {
                // xdg-shell v4: the largest window geometry the compositor
                // recommends (its monitor's work area). It comes before the
                // first configure; the initial clamp uses it once.
                if state.wm_base.as_ref().is_some_and(|wm| wm.version() >= 4)
                    && let Some(s) = state.windows.get_mut(w)
                    && !s.bounds_used
                {
                    s.bounds = (width > 0 && height > 0).then_some((width, height));
                }
            }
            xdg_toplevel::Event::WmCapabilities { capabilities } => {
                // xdg-shell v5: what the compositor carries out. Its buttons
                // and _NET_WM_ALLOWED_ACTIONS follow.
                if state.wm_base.as_ref().is_some_and(|wm| wm.version() >= 5) {
                    let has = |c: xdg_toplevel::WmCapabilities| capabilities.contains(&(c as u8));
                    let caps = WmCapabilities {
                        window_menu: has(xdg_toplevel::WmCapabilities::WindowMenu),
                        maximize: has(xdg_toplevel::WmCapabilities::Maximize),
                        fullscreen: has(xdg_toplevel::WmCapabilities::Fullscreen),
                        minimize: has(xdg_toplevel::WmCapabilities::Minimize),
                    };
                    if let Some(s) = state.windows.get_mut(w) {
                        s.capabilities = Some(caps);
                    }
                    state.refresh_actions(*w);
                }
            }
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                // surface-local (logical) pixels; X is logical x S. What the
                // size is, as mutter makes it (livescale.rs): a copy of the
                // configure before it (a state change while that one is not
                // answered), an echo of a geometry the bridge committed (the
                // compositor repeats the window's size on every configure),
                // or a size it asks for. Only that last one resizes X;
                // converting it here is what keeps an X window from
                // shrinking by S each time.
                use livescale::Configure;
                let kind = state
                    .windows
                    .get_mut(w)
                    .map_or(Configure::Request, |s| s.scales.configure(width, height));
                match kind {
                    Configure::Copy => crate::vlog!(
                        "-showwindows: configure {w:#x}: {width}x{height} as the configure before it, not answered yet when it was sent: nothing new"
                    ),
                    Configure::Repeat => crate::vlog!(
                        "-showwindows: configure {w:#x}: {width}x{height} repeats the committed geometry: X keeps its size"
                    ),
                    Configure::NoSize | Configure::Request => {}
                }
                let size = winsync::Space::new(state.scale()).configure_size(width, height);
                // -showscreen fits the X screen into the size; its own
                // geometry repeated is the full size (scale 1)
                let size = if *w == state.root && kind == Configure::Repeat {
                    (0, 0)
                } else {
                    size
                };
                // the first configure (0x0) of an over-tall window: the
                // size GNOME's own Xwayland gives it at manage is its
                // geometry cut to the compositor's configure_bounds
                let size = if *w == state.root {
                    size
                } else {
                    state.first_bounds_size(*w, size)
                };
                if *w != state.root
                    && kind == Configure::Request
                    && let Some(s) = state.windows.get_mut(w)
                {
                    s.ack.request();
                }
                // sent before the compositor read a fullscreen request of
                // the client's (`Shown::fullscreen_due`), or before it was
                // even sent (`Shown::fullscreen_after`)
                let before = state
                    .windows
                    .get(w)
                    .is_some_and(|s| !s.fullscreen_due.is_empty() || s.fullscreen_after.is_some());
                let states = toplevel_states(&states);
                let dragged = state
                    .windows
                    .get_mut(w)
                    .map_or(Dragged::Corner, |s| s.dragged.configure(states.resizing));
                state.configures.push(Configured {
                    window: *w,
                    size,
                    states,
                    dragged,
                    before,
                    // a copy or an echo asks for no size, so it cannot undo
                    // a request of the same dispatch (`superseded`)
                    asks: matches!(kind, Configure::NoSize | Configure::Request),
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_region::WlRegion, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_region::WlRegion,
        _: wl_region::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1,
        _: xdg_toplevel_tag_manager_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<xdg_wm_dialog_v1::XdgWmDialogV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &xdg_wm_dialog_v1::XdgWmDialogV1,
        _: xdg_wm_dialog_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<xdg_dialog_v1::XdgDialogV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &xdg_dialog_v1::XdgDialogV1,
        _: xdg_dialog_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<xdg_popup::XdgPopup, Window> for State {
    fn event(
        state: &mut Self,
        _: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        w: &Window,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_popup::Event::Configure { x, y, .. } => state.place_popup(*w, x, y),
            xdg_popup::Event::Repositioned { token } => state.popup_repositioned(*w, token),
            xdg_popup::Event::PopupDone => state.popup_done.push(*w),
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, (Window, usize)> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        data: &(Window, usize),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.released.push(*data);
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, BufferMark> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        data: &BufferMark,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        let (w, i, shadow) = match *data {
            BufferMark::Header(w, i) => (w, i, false),
            BufferMark::Shadow(w, i) => (w, i, true),
        };
        if let wl_buffer::Event::Release = event
            && i < 2
            && let Some(c) = state.windows.get_mut(&w).and_then(|s| s.chrome.as_mut())
        {
            let b = if shadow {
                c.shadow_buffers.as_mut()
            } else {
                c.buffers.as_mut()
            };
            if let Some(b) = b {
                b.busy[i] = false;
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, BlankShown> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        data: &BlankShown,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(b) = state
                .windows
                .get_mut(&data.0)
                .and_then(|s| s.blank.as_mut())
            && !b.shown
        {
            // (a callback for a window whose blank is gone came after its
            // first frame: ignored)
            b.shown = true;
            crate::vlog!(
                "-showwindows: {:#x}'s invisible first commit is on screen",
                data.0
            );
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, BlankBuffer> for State {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &BlankBuffer,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        // the shared buffer is on several surfaces at once, a blank's own
        // one is no frame's slot: a release needs nothing
        let _ = event;
    }
}

impl Dispatch<wl_callback::WlCallback, Window> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        data: &Window,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_done.push(*data);
        }
    }
}

/// A `wl_display.sync` sent right after a shown surface's commit of a new S
/// or window geometry (its user data): when it comes back, the compositor
/// has that commit (`livescale::SurfaceScale::fenced`). `showing` tells the
/// window's showings apart: one unmapped and shown again within a round trip
/// numbers its fences afresh.
struct Fence {
    window: Window,
    showing: u32,
    fence: u32,
}

impl Dispatch<wl_callback::WlCallback, Fence> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        data: &Fence,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(s) = state.windows.get_mut(&data.window)
        {
            s.scales.fenced(data.showing, data.fence);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, DragMark> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        data: &DragMark,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(d) = state.drag.as_mut().filter(|d| d.id == data.drag)
        {
            d.pointer.laid_out(data.origin);
        }
    }
}

/// A `wl_display.sync` sent right after the `start_drag` of this source: when
/// it comes back, the compositor has read it (`dnd::Dnd::start_read`).
struct DndStarted(super::dnd::SourceId);

impl Dispatch<wl_callback::WlCallback, DndStarted> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        mark: &DndStarted,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            let (_, cmds) = state.dnd.start_read(mark.0);
            state.dnd_apply(cmds);
            // the enter that came meanwhile raised nothing over P, and no
            // drag runs: it was refused, or the button was let go before
            if !state.dnd.start_asked()
                && std::mem::take(&mut state.raise_due)
                && !state.dnd.drag_runs()
                && let Some(w) = state.pointer_on.filter(|w| *w != state.root)
            {
                state.raise_for_pointer(w);
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, FullscreenMark> for State {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        mark: &FullscreenMark,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        // the compositor has read the fullscreen request sent after it (a
        // window shown again since has marks of its own)
        if let wl_callback::Event::Done { .. } = event
            && let Some(s) = state.windows.get_mut(&mark.0)
        {
            s.fullscreen_due.retain(|c| c != callback);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, AxesMark> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        mark: &AxesMark,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        // E10: worked once the configures that came before it are
        // (`after_dispatch` works them: `State::axes_fences_done`)
        if let wl_callback::Event::Done { .. } = event {
            state.axes_fenced.push(*mark);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, told::ToldMark> for State {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        mark: &told::ToldMark,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        // (worked after the configures, as `AxesMark`: `told_reports_due`)
        if let wl_callback::Event::Done { .. } = event {
            state.told_back.push((mark.0, callback.clone()));
        }
    }
}

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => state.lock_events.push(true),
            zwp_locked_pointer_v1::Event::Unlocked => state.lock_events.push(false),
            _ => {}
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, DragRel> for State {
    fn event(
        state: &mut Self,
        _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &DragRel,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        // accelerated, as the desktop's pointer moves; part of the
        // wl_pointer frame it comes in
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            utime_hi,
            utime_lo,
            dx,
            dy,
            ..
        } = event
            && state
                .drag
                .as_ref()
                .is_some_and(|d| d.of_pointer(state.pointer_on))
        {
            let us = (u64::from(utime_hi) << 32) | u64::from(utime_lo);
            state.drag_parts.relative((dx, dy), (us / 1000) as u32);
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        // for mouse-look (`relative_motion`): both pairs, the seat's step
        // moves by the accelerated one as GNOME's Xwayland does, XTest's by
        // the unaccelerated one (not accelerated by the X server)
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            utime_hi,
            utime_lo,
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
        } = event
        {
            let utime = (u64::from(utime_hi) << 32) | u64::from(utime_lo);
            state.relative.push(RelMotion {
                utime,
                d: (dx, dy),
                du: (dx_unaccel, dy_unaccel),
            });
            // -engine xwayland: in the seat's frame with the motion, both
            // pairs, as mutter sends them to its Xwayland (`seatroute`)
            if state.seat_active() {
                state.seat_desktop_event();
                state.seat_relative(utime, (dx, dy), (dx_unaccel, dy_unaccel));
            }
        }
    }
}

/// xdg_activation_v1's tokens: its `done` carries the token that activates
/// the surface once. A token asked for a window that went in the meantime is
/// not used (a request on a destroyed surface is a protocol error, and one
/// connection carries every shown window); either way it is destroyed.
impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, ActivationTarget> for State {
    fn event(
        state: &mut Self,
        token: &xdg_activation_token_v1::XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        target: &ActivationTarget,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        let xdg_activation_token_v1::Event::Done {
            token: activation_token,
        } = event
        else {
            return;
        };
        let id = token.id();
        state.activation_tokens.retain(|t| t.id() != id);
        let live = state
            .windows
            .get(&target.window)
            .is_some_and(|s| s.surface.id() == target.surface.id());
        if live
            && let Some(activation) = state.activation.as_ref()
            && send_activate(activation, &activation_token, &target.surface)
        {
            crate::vlog!(
                "-showwindows: {:#x}: xdg_activation token used",
                target.window
            );
        }
        token.destroy();
    }
}

impl Dispatch<wl_surface::WlSurface, Target> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &Target,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(State: ignore gtk_shell1::GtkShell1);
wayland_client::delegate_noop!(State: ignore gtk_surface1::GtkSurface1);
wayland_client::delegate_noop!(State: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(State: ignore wl_subcompositor::WlSubcompositor);
wayland_client::delegate_noop!(State: ignore wl_subsurface::WlSubsurface);
wayland_client::delegate_noop!(State: ignore wl_shm::WlShm);
impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        idx: &usize,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.get_mut(*idx) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                out.x = x;
                out.y = y;
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if let WEnum::Value(flags) = flags
                    && flags.contains(wl_output::Mode::Current)
                {
                    out.w = width;
                    out.h = height;
                }
            }
            wl_output::Event::Name { name } => out.name = name,
            _ => {}
        }
    }
}

impl Dispatch<wp_presentation::WpPresentation, ()> for State {
    fn event(
        state: &mut Self,
        _: &wp_presentation::WpPresentation,
        event: wp_presentation::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event
            && clk_id != libc::CLOCK_MONOTONIC as u32
        {
            crate::warning!("-showwindows: presentation clock {clk_id} is not CLOCK_MONOTONIC");
        }
        let _ = state;
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, FeedbackMark> for State {
    fn event(
        state: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        mark: &FeedbackMark,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation_feedback::Event::Presented {
            tv_sec_hi,
            tv_sec_lo,
            tv_nsec,
            refresh,
            ..
        } = event
        {
            let at = (u64::from(tv_sec_hi) << 32 | u64::from(tv_sec_lo))
                .saturating_mul(1_000_000_000)
                .saturating_add(u64::from(tv_nsec));
            if mark.stats {
                let lat = at.saturating_sub(mark.at_ns);
                let samples = state.present_latency.entry(mark.window).or_default();
                samples.push(lat);
                if samples.len() >= 120 {
                    samples.sort_unstable();
                    let n = samples.len();
                    let p50 = samples[n / 2] / 1000;
                    let p95 = samples[(n * 95 / 100).min(n - 1)] / 1000;
                    crate::log!(
                        "-showwindows: {:#x} commit-to-presentation over {n} frames: p50 {p50} us, p95 {p95} us, min {} us, max {} us",
                        mark.window,
                        samples[0] / 1000,
                        samples[n - 1] / 1000
                    );
                    samples.clear();
                }
            }
            // the compositor's refresh interval, for the timers of windows
            // with no surface (`unshown`)
            if refresh != 0 {
                state.refresh_us = ((u64::from(refresh) + 500) / 1000) as u32;
            }
            // (wp_presentation's clock is CLOCK_MONOTONIC on mutter, the X
            // server's and mutter's own for the frame timings)
            if let Some(id) = mark.frame {
                state.framesync_presented(mark.window, id, Some((at / 1000, refresh)));
            }
        } else if let wp_presentation_feedback::Event::Discarded = event
            && let Some(id) = mark.frame
        {
            state.framesync_presented(mark.window, id, None);
        }
    }
}

impl State {
    /// `wl_data_device_manager.get_data_device`: the one data device of our
    /// seat exists (`registry`).
    fn data_device_bound(&self) {
        crate::vlog!("dnd: data device bound");
    }

    /// A property of `w` as its reply has it: (type, format, 32-bit items).
    fn dnd_prop(&self, w: Window, property: u32, ty: u32, len: u32) -> Option<(u32, u8, Vec<u32>)> {
        let r = self
            .x
            .get_property(false, w, property, ty, 0, len)
            .ok()?
            .reply()
            .ok()?;
        Some((r.type_, r.format, r.value32()?.collect()))
    }

    /// The XDND target a shown window is: its `XdndProxy` when it is valid
    /// (XDND's rule), its `XdndAware` version (3 or later).
    fn dnd_target(&self, w: Window) -> Option<super::dnd::XTarget> {
        use super::dnd::codec;
        let window_type = u32::from(AtomEnum::WINDOW);
        let atom_type = u32::from(AtomEnum::ATOM);
        let proxy = self
            .dnd_prop(w, self.dnd_atoms.proxy, window_type, 1)
            .and_then(|(t, f, v)| codec::window_prop(t, f, &v));
        let proxy_of_proxy = proxy.and_then(|p| {
            self.dnd_prop(p, self.dnd_atoms.proxy, window_type, 1)
                .and_then(|(t, f, v)| codec::window_prop(t, f, &v))
        });
        super::dnd::XTarget::read(w, proxy, proxy_of_proxy, |dest| {
            self.dnd_prop(dest, self.dnd_atoms.aware, atom_type, 1)
                .and_then(|(t, f, v)| codec::aware(t, f, &v))
        })
    }

    /// Whether a shown window is still tracked (a destroyed surface's enter
    /// is then no drop target).
    fn dnd_shown(&self, w: Window) -> bool {
        if self.screen_mode() {
            self.canvas
                .as_ref()
                .is_some_and(|c| c.members.contains_key(&w))
        } else {
            self.windows.contains_key(&w)
        }
    }

    /// The machine's id of a `wl_data_source` object, one of the bridge's
    /// X -> Wayland drags: the protocol id it has is not the machine's.
    fn dnd_source_id(&self, object: &wl_data_source::WlDataSource) -> Option<super::dnd::SourceId> {
        self.dnd_sources
            .iter()
            .find(|(_, o)| o.id() == object.id())
            .map(|(&id, _)| id)
    }

    /// The button held on a shown window, for an X source taking
    /// `XdndSelection` (the outbound machine's [`super::dnd::Held`]).
    fn dnd_held(&self) -> Option<super::dnd::Held> {
        if self.buttons_down.is_empty() {
            return None;
        }
        let window = self.held_on?;
        let s = self.windows.get(&window)?;
        Some(super::dnd::Held {
            window,
            origin: s.surface.id().protocol_id(),
            serial: if s.press_serial != 0 {
                s.press_serial
            } else {
                self.press_serial
            },
            touch: self.touch_emulating.is_some() || self.touch_down > 0,
            self_drag: self.drag.is_some(),
        })
    }

    /// The pointer left the window its button went down on: the outbound
    /// machine maps P (if it is still only armed) and nudges the X pointer so
    /// the X source talks XDND to it.
    fn dnd_origin_left(&mut self) {
        let cmds = self.dnd.left_origin(monotonic_millis());
        self.dnd_apply(cmds);
    }

    /// The type names of an X source's `XdndTypeList`.
    fn dnd_source_types(&self, owner: Window) -> Option<Vec<String>> {
        let (t, f, v) = self.dnd_prop(
            owner,
            self.dnd_atoms.type_list,
            u32::from(AtomEnum::ATOM),
            256,
        )?;
        let atoms = super::dnd::codec::type_list(t, f, &v)?;
        Some(self.dnd_atom_names(&atoms))
    }

    /// The names of `atoms`, as the X server has them.
    fn dnd_atom_names(&self, atoms: &[u32]) -> Vec<String> {
        let mut names = Vec::with_capacity(atoms.len());
        for &a in atoms {
            if a == 0 {
                continue;
            }
            if let Ok(c) = self.x.get_atom_name(a)
                && let Ok(r) = c.reply()
            {
                names.push(String::from_utf8_lossy(&r.name).into_owned());
            }
        }
        names
    }

    /// Reads the probed X source's types: its `XdndTypeList`, else a TARGETS
    /// conversion of `XdndSelection` (the answer comes to
    /// [`super::dnd::Dnd::types_fetched`]).
    fn dnd_fetch_types(&mut self, owner: Window, fetch: u32) {
        if let Some(names) = self.dnd_source_types(owner) {
            let cmds = self.dnd.types_fetched(fetch, names);
            self.dnd_apply(cmds);
            return;
        }
        let target = match self.x.intern_atom(false, b"TARGETS") {
            Ok(c) => c.reply().ok().map(|r| r.atom),
            Err(e) => {
                crate::vlog!("dnd: can't intern TARGETS: {e}");
                None
            }
        };
        let Some(target) = target else {
            let cmds = self.dnd.types_fetched(fetch, Vec::new());
            self.dnd_apply(cmds);
            return;
        };
        let Ok((rd, wr)) = std::io::pipe() else {
            crate::warning!("dnd: can't make a pipe for a TARGETS conversion");
            let cmds = self.dnd.types_fetched(fetch, Vec::new());
            self.dnd_apply(cmds);
            return;
        };
        match self.xsel.start_read(
            &self.x,
            self.dnd_atoms.selection,
            target,
            self.dnd_atoms.type_list,
            self.dnd_window,
            self.dnd_owned_at,
            OwnedFd::from(wr),
        ) {
            Ok(id) => {
                self.dnd_fetches.insert(id.0, (fetch, OwnedFd::from(rd)));
            }
            Err(e) => {
                crate::warning!("dnd: can't ask for the X source's TARGETS: {e}");
                let cmds = self.dnd.types_fetched(fetch, Vec::new());
                self.dnd_apply(cmds);
            }
        }
    }

    /// An atom by name, on the bridge's X connection.
    fn dnd_intern(&self, name: &str) -> Result<u32, AnyError> {
        let c = self.x.intern_atom(false, name.as_bytes())?;
        Ok(c.reply()?.atom)
    }

    /// A fresh property atom for one outbound conversion (several run at
    /// once for one drop).
    fn dnd_conversion_property(&mut self) -> Option<u32> {
        let name = format!("_XWLBRIDGE_DND_SEND_{}", self.dnd_send_props);
        self.dnd_send_props = self.dnd_send_props.wrapping_add(1);
        match self.dnd_intern(&name) {
            Ok(atom) => Some(atom),
            Err(e) => {
                crate::warning!("dnd: can't intern {name}: {e}");
                None
            }
        }
    }

    /// The time an outbound conversion names: when the X source took
    /// XdndSelection.
    fn dnd_source_time(&self) -> u32 {
        if self.dnd_source_owned_at == 0 {
            x11rb::CURRENT_TIME
        } else {
            self.dnd_source_owned_at
        }
    }

    /// An outbound conversion ended without a transfer (the target or the
    /// property could not be made): the machine is told so its drop can
    /// finish.
    fn dnd_send_failed(&mut self, send: u64) {
        let cmds = self.dnd.source_send_done(send, monotonic_millis());
        self.dnd_apply(cmds);
    }

    /// `wl_data_source.send`: convert the X source's `XdndSelection` to
    /// `target` and stream it into the fd the machine kept under `send`.
    fn dnd_convert(&mut self, target: &str, send: u64) {
        let Some(fd) = self.dnd_sends.remove(&send) else {
            crate::warning!("dnd: conversion {send} has no fd");
            return;
        };
        let target = match self.dnd_intern(target) {
            Ok(atom) => atom,
            Err(e) => {
                crate::warning!("dnd: can't intern a conversion target: {e}");
                drop(fd);
                self.dnd_send_failed(send);
                return;
            }
        };
        let Some(property) = self.dnd_conversion_property() else {
            drop(fd);
            self.dnd_send_failed(send);
            return;
        };
        match self.xsel.start_read(
            &self.x,
            self.dnd_atoms.selection,
            target,
            property,
            self.dnd_proxy,
            self.dnd_source_time(),
            fd,
        ) {
            Ok(id) => {
                self.dnd_send_reads.insert(id.0, send);
            }
            Err(e) => {
                crate::warning!("dnd: can't convert XdndSelection: {e}");
                self.dnd_send_failed(send);
            }
        }
    }

    /// `Cmd::ConvertDelete`: the source deletes a move's data; its
    /// SelectionNotify is only consumed (no transfer).
    fn dnd_convert_delete(&mut self) {
        let target = match self.dnd_intern("DELETE") {
            Ok(atom) => atom,
            Err(e) => {
                crate::warning!("dnd: can't intern DELETE: {e}");
                return;
            }
        };
        let Some(property) = self.dnd_conversion_property() else {
            return;
        };
        if let Err(e) = self.x.convert_selection(
            self.dnd_proxy,
            self.dnd_atoms.selection,
            target,
            property,
            self.dnd_source_time(),
        ) {
            crate::warning!("dnd: can't convert XdndSelection to DELETE: {e}");
        }
    }

    /// A TARGETS conversion of a probed X source's types ended.
    fn dnd_fetch_done(&mut self, id: u64, result: Result<(), AnyError>) {
        let Some((fetch, rd)) = self.dnd_fetches.remove(&id) else {
            return;
        };
        let mut names = Vec::new();
        if result.is_ok() {
            use std::io::Read as _;
            let mut bytes = Vec::new();
            let mut file = std::fs::File::from(rd);
            if let Err(e) = file.read_to_end(&mut bytes) {
                crate::vlog!("dnd: can't read an X source's TARGETS: {e}");
            }
            let atoms: Vec<u32> = bytes
                .chunks_exact(4)
                .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            names = self.dnd_atom_names(&atoms);
        }
        let cmds = self.dnd.types_fetched(fetch, names);
        self.dnd_apply(cmds);
    }

    /// `XdndEnter`, `XdndPosition`, `XdndLeave` and `XdndDrop` to P from an X
    /// source.
    fn dnd_proxy_message(&mut self, e: ClientMessageEvent) {
        use super::dnd::codec::{Message, Xdnd};
        let m = Message {
            window: e.window,
            type_: e.type_,
            format: e.format,
            data: e.data.as_data32(),
        };
        match Xdnd::decode(&self.dnd_atoms, &m) {
            Some(Xdnd::Enter {
                source,
                version,
                more_types,
                types,
            }) => {
                let atoms = if more_types {
                    self.dnd_prop(
                        source,
                        self.dnd_atoms.type_list,
                        u32::from(AtomEnum::ATOM),
                        256,
                    )
                    .and_then(|(t, f, v)| super::dnd::codec::type_list(t, f, &v))
                    .unwrap_or_default()
                } else {
                    types.into_iter().filter(|&a| a != 0).collect()
                };
                let names = self.dnd_atom_names(&atoms);
                let cmds = self.dnd.p_enter(source, version, names);
                self.dnd_apply(cmds);
            }
            Some(Xdnd::Position { source, root, .. }) => {
                self.drag_icon_pointed(root);
                let cmds = self.dnd.p_position(source, monotonic_millis());
                self.dnd_apply(cmds);
            }
            Some(Xdnd::Leave { source }) => {
                let cmds = self.dnd.p_leave(source, monotonic_millis());
                self.dnd_apply(cmds);
            }
            Some(Xdnd::Drop { source, .. }) => {
                let cmds = self.dnd.p_drop(source, monotonic_millis());
                self.dnd_apply(cmds);
            }
            _ => {}
        }
    }

    /// Applies the machines' commands, in order.
    #[allow(clippy::disallowed_methods)] // the guarded sender (wire::text)
    fn dnd_apply(&mut self, cmds: Vec<super::dnd::Cmd>) {
        use super::dnd::Cmd;
        use super::dnd::codec::Xdnd;
        for cmd in cmds {
            match cmd {
                Cmd::Accept {
                    offer,
                    serial,
                    mime,
                } => {
                    if let Some(object) = self.dnd_offer_objects.get(&offer) {
                        let mime = mime
                            .as_deref()
                            .map(|m| wire::text(m, wire::ACCEPT).to_owned());
                        object.accept(serial, mime);
                    }
                }
                Cmd::SetActions {
                    offer,
                    actions,
                    preferred,
                } => {
                    if let Some(object) = self.dnd_offer_objects.get(&offer) {
                        use wl_data_device_manager::DndAction;
                        object.set_actions(
                            DndAction::from_bits_retain(actions),
                            DndAction::from_bits_retain(preferred),
                        );
                    }
                }
                Cmd::Finish { offer } => {
                    if let Some(object) = self.dnd_offer_objects.get(&offer) {
                        object.finish();
                    }
                }
                Cmd::DestroyOffer { offer } => {
                    if let Some(object) = self.dnd_offer_objects.remove(&offer) {
                        object.destroy();
                    }
                }
                Cmd::Receive {
                    offer,
                    mime,
                    request,
                } => {
                    let Some(req) = self.dnd_requests.remove(&request) else {
                        crate::warning!(
                            "dnd: conversion {request} of offer {} has no requestor",
                            offer.0
                        );
                        return;
                    };
                    let Some(mime) = wire::ident(&mime, wire::RECEIVE).map(str::to_owned) else {
                        self.dnd_refuse(&req);
                        return;
                    };
                    let Some(object) = self.dnd_offer_objects.get(&offer) else {
                        self.dnd_refuse(&req);
                        return;
                    };
                    let Ok((rd, wr)) = std::io::pipe() else {
                        crate::warning!("dnd: can't make a pipe for a conversion");
                        self.dnd_refuse(&req);
                        return;
                    };
                    object.receive(mime, wr.as_fd());
                    // the request must reach the compositor before the write
                    // end is closed here (the read end streams into the
                    // property, INCR when large)
                    if let Err(e) = self.wl.flush() {
                        crate::vlog!("dnd: can't flush an offer receive: {e}");
                    }
                    drop(wr);
                    match self.xsel.answer(&self.x, &req, OwnedFd::from(rd)) {
                        Ok(id) => {
                            self.dnd_transfers.insert(id.0, offer);
                        }
                        Err(e) => {
                            crate::warning!("dnd: can't answer a conversion: {e}");
                            self.dnd_refuse(&req);
                        }
                    }
                }
                Cmd::OwnSelection => {
                    if let Err(e) = self.x.set_selection_owner(
                        self.dnd_window,
                        self.dnd_atoms.selection,
                        x11rb::CURRENT_TIME,
                    ) {
                        crate::warning!("dnd: can't take XdndSelection: {e}");
                    }
                }
                Cmd::CreateSource {
                    source,
                    mimes,
                    actions,
                } => {
                    let Some(manager) = self.data_device_manager.as_ref() else {
                        crate::warning!("dnd: no wl_data_device_manager for an X source");
                        return;
                    };
                    let object = manager.create_data_source(&self.qh, ());
                    for mime in mimes {
                        match wire::ident(&mime, wire::OFFER) {
                            Some(m) => object.offer(m.to_owned()),
                            None => crate::vlog!("dnd: X type {mime:?} cannot be offered"),
                        }
                    }
                    use wl_data_device_manager::DndAction;
                    object.set_actions(DndAction::from_bits_retain(actions));
                    self.dnd_sources.insert(source, object);
                }
                Cmd::StartDrag {
                    source,
                    origin,
                    serial,
                } => {
                    let Some(object) = self.dnd_sources.get(&source) else {
                        crate::warning!("dnd: start_drag of unknown source {}", source.0);
                        return;
                    };
                    let surface = self
                        .windows
                        .values()
                        .find(|s| s.surface.id().protocol_id() == origin)
                        .map(|s| s.surface.clone());
                    let Some(surface) = surface else {
                        crate::warning!("dnd: start_drag from unknown surface {origin}");
                        return;
                    };
                    let object = object.clone();
                    let Some(device) = self.data_device.clone() else {
                        crate::warning!("dnd: no wl_data_device for start_drag");
                        return;
                    };
                    let icon = self.new_desk_icon();
                    device.start_drag(Some(&object), &surface, icon.as_ref(), serial);
                    self.wl.display().sync(&self.qh, DndStarted(source));
                }
                Cmd::DestroySource { source } => {
                    if let Some(object) = self.dnd_sources.remove(&source) {
                        object.destroy();
                    }
                    self.desk_icon_source_gone();
                }
                Cmd::MapProxy => {
                    let _ = self.x.configure_window(
                        self.dnd_proxy,
                        &ConfigureWindowAux::new()
                            .x(0)
                            .y(0)
                            .width(u32::from(self.screen.0))
                            .height(u32::from(self.screen.1))
                            .stack_mode(StackMode::ABOVE),
                    );
                    let _ = self.x.map_window(self.dnd_proxy);
                }
                Cmd::UnmapProxy => {
                    // (a drag that ended off our windows: the X pointer was
                    // on P, and does not go to the window below it)
                    self.pointer_away();
                    let _ = self.x.unmap_window(self.dnd_proxy);
                }
                Cmd::SendStatus {
                    to,
                    version,
                    accept,
                    action,
                } => self.dnd_send(
                    to,
                    Xdnd::Status {
                        target: self.dnd_proxy,
                        accept,
                        want_position: true,
                        rect: super::dnd::codec::Rect::default(),
                        action,
                    }
                    .encode(&self.dnd_atoms, to, version),
                ),
                Cmd::SendFinished {
                    to,
                    version,
                    accepted,
                    action,
                } => self.dnd_send(
                    to,
                    Xdnd::Finished {
                        target: self.dnd_proxy,
                        accepted,
                        action,
                    }
                    .encode(&self.dnd_atoms, to, version),
                ),
                Cmd::FetchTypes { owner, fetch } => self.dnd_fetch_types(owner, fetch),
                Cmd::Convert { target, send } => {
                    self.dnd_convert(&target, send);
                }
                Cmd::ConvertDelete => {
                    self.dnd_convert_delete();
                }
                Cmd::SendEnter { to, types } => self.dnd_send_enter(to, &types),
                Cmd::SendPosition {
                    to,
                    root,
                    time,
                    action,
                } => self.dnd_send(
                    to.dest,
                    Xdnd::Position {
                        source: self.dnd_window,
                        root,
                        time,
                        action,
                    }
                    .encode(&self.dnd_atoms, to.window, to.version),
                ),
                Cmd::SendLeave { to } => self.dnd_send(
                    to.dest,
                    Xdnd::Leave {
                        source: self.dnd_window,
                    }
                    .encode(&self.dnd_atoms, to.window, to.version),
                ),
                Cmd::SendDrop { to, time } => self.dnd_send(
                    to.dest,
                    Xdnd::Drop {
                        source: self.dnd_window,
                        time,
                    }
                    .encode(&self.dnd_atoms, to.window, to.version),
                ),
                Cmd::RaiseWindow { window } => self.dnd_raise(window),
                Cmd::MovePointer { root } => {
                    // (one in place is a motion too: `Outbound::own_drop`)
                    self.seat_forget_motion();
                    self.fake_motion(0, root.0, root.1);
                    let _ = self.x.flush();
                }
                Cmd::NudgePointer => {
                    if let Some((x, y)) = self.last_pos.or_else(|| self.query_pointer()) {
                        let x2 = if x + 1 < self.screen.0 as i16 {
                            x + 1
                        } else {
                            x - 1
                        };
                        self.fake_motion(0, x2, y);
                        self.fake_motion(0, x, y);
                        let _ = self.x.flush();
                    }
                }
                Cmd::Modifier { which, down } => self.dnd_modifier(which, down),
                Cmd::KeyEscape => {
                    self.x_input_follows();
                    // X keycode 9 (evdev 1 + 8): the X source sees the key
                    // mutter's drag grab swallowed, so it cancels itself
                    let kc = 9u8;
                    let release = std::mem::take(&mut self.dnd_escape_release);
                    if !self.keys_held.contains(kc) {
                        let _ = xtest::fake_input(&self.x, KEY_PRESS, kc, 0, self.root, 0, 0, 0);
                        if !release {
                            self.keys_held.press(kc, coreroute::Device::Reverse);
                        }
                    }
                    if release {
                        // its release came in the same dispatch, after the
                        // enter: press and release at once, or Escape would
                        // stay down and autorepeat
                        let _ = xtest::fake_input(&self.x, KEY_RELEASE, kc, 0, self.root, 0, 0, 0);
                    }
                    let _ = self.x.flush();
                }
                Cmd::ReleaseButtons => self.release_buttons(),
            }
        }
    }

    /// Sends an encoded XDND message to `dest` (the target or its proxy).
    fn dnd_send(&self, dest: Window, m: super::dnd::codec::Message) {
        let ev = ClientMessageEvent::new(32, m.window, m.type_, m.data);
        if let Err(e) = self.x.send_event(false, dest, EventMask::NO_EVENT, ev) {
            crate::vlog!("dnd: can't send an XDND message to {dest:#x}: {e}");
        }
    }

    /// `XdndEnter` to `to`, with `XdndTypeList` on D when there are more than
    /// three types (the target reads it, then the message).
    fn dnd_send_enter(&self, to: super::dnd::XTarget, types: &[String]) {
        use super::dnd::codec::Xdnd;
        let mut atoms = Vec::with_capacity(types.len());
        for name in types {
            match self.x.intern_atom(false, name.as_bytes()) {
                Ok(cookie) => match cookie.reply() {
                    Ok(r) => atoms.push(r.atom),
                    Err(e) => {
                        crate::vlog!("dnd: can't intern type {name}: {e}");
                        return;
                    }
                },
                Err(e) => {
                    crate::vlog!("dnd: can't intern type {name}: {e}");
                    return;
                }
            }
        }
        let more = atoms.len() > 3;
        if more
            && let Err(e) = self.x.change_property32(
                PropMode::REPLACE,
                self.dnd_window,
                self.dnd_atoms.type_list,
                AtomEnum::ATOM,
                &atoms,
            )
        {
            crate::vlog!("dnd: can't set XdndTypeList: {e}");
            return;
        }
        let inline = |i: usize| atoms.get(i).copied().unwrap_or(0);
        let msg = Xdnd::Enter {
            source: self.dnd_window,
            version: to.version,
            more_types: more,
            types: [inline(0), inline(1), inline(2)],
        };
        self.dnd_send(to.dest, msg.encode(&self.dnd_atoms, to.window, to.version));
    }

    /// Raises `w` in X with the pointer-enter path's stack bookkeeping, so a
    /// target that hit-tests the XdndPosition point finds itself.
    fn dnd_raise(&mut self, w: Window) {
        if w == self.root {
            return;
        }
        if let Some(seq) = self.raise_x(w)
            && self.synced_toplevel(w)
        {
            self.own_restack(w, seq);
        }
        for p in self.popups.clone() {
            if p != w {
                self.raise_x(p);
            }
        }
    }

    /// The engine's X server time for a drop: when D took XdndSelection (a
    /// valid past time), or CurrentTime when the notify has not come yet.
    fn dnd_x_time(&self) -> u32 {
        self.dnd_owned_at
    }

    /// `wl_data_device.enter`: the surface's shown window, whether it is the
    /// content, whether the bridge already destroyed it, and the root point.
    fn dnd_enter(
        &mut self,
        serial: u32,
        surface: &wl_surface::WlSurface,
        x: f64,
        y: f64,
        offer: Option<super::dnd::OfferId>,
    ) {
        let window = self.surface_window(surface);
        let content = surface.data::<Window>().is_some()
            || matches!(surface.data::<Target>(), Some(Target::Content(_)));
        let point = self.surface_point(surface, x, y);
        let root = point
            .and_then(|(w, (sx, sy))| self.to_desk(w, sx, sy))
            .map(|p| selfdrag::root_position(p, self.screen, f64::from(self.scale())))
            .unwrap_or((0, 0));
        let destroyed = window.is_some_and(|w| !self.dnd_shown(w));
        let target = if content && !destroyed {
            window.and_then(|w| self.dnd_target(w))
        } else {
            None
        };
        let e = super::dnd::Enter {
            serial,
            offer,
            window,
            content,
            destroyed,
            root,
            // a valid X server time for the first XdndPosition (the drop's
            // too); 0 is CurrentTime until the ownership notify is in
            time: self.dnd_x_time(),
        };
        let cmds = self.dnd.enter(e, monotonic_millis(), |_| target);
        self.dnd_apply(cmds);
        self.dnd_surface = Some(surface.clone());
        match window {
            Some(w) => crate::vlog!(
                "dnd: drag entered window {w:#x} (content {content}, offer {})",
                offer.map_or("none".to_owned(), |o| format!("{}", o.0))
            ),
            None => crate::vlog!("dnd: drag entered other surface with no offer"),
        }
    }

    /// `wl_data_device.motion`: the surface-local point through the pointer
    /// mapping.
    fn dnd_motion(&mut self, x: f64, y: f64, _time: u32) {
        let Some(surface) = self.dnd_surface.clone() else {
            return;
        };
        let root = self
            .surface_point(&surface, x, y)
            .and_then(|(w, (sx, sy))| self.to_desk(w, sx, sy))
            .map(|p| selfdrag::root_position(p, self.screen, f64::from(self.scale())))
            .unwrap_or((0, 0));
        // the XdndPosition time is an X server time, not the compositor's
        let cmds = self.dnd.motion(root, self.dnd_x_time(), monotonic_millis());
        self.dnd_apply(cmds);
    }

    fn dnd_leave(&mut self) {
        self.dnd_surface = None;
        let cmds = self.dnd.leave();
        self.dnd_apply(cmds);
        crate::vlog!("dnd: drag left");
    }

    fn dnd_drop(&mut self) {
        self.dnd_surface = None;
        let cmds = self.dnd.drop(self.dnd_x_time(), monotonic_millis());
        self.dnd_apply(cmds);
    }

    /// An `XdndStatus` or `XdndFinished` ClientMessage to D.
    fn dnd_client_message(&mut self, e: ClientMessageEvent) {
        use super::dnd::codec::{Message, Xdnd};
        let m = Message {
            window: e.window,
            type_: e.type_,
            format: e.format,
            data: e.data.as_data32(),
        };
        match Xdnd::decode(&self.dnd_atoms, &m) {
            Some(Xdnd::Status {
                target,
                accept,
                action,
                ..
            }) => {
                let cmds = self.dnd.status(target, accept, action, monotonic_millis());
                self.dnd_apply(cmds);
            }
            Some(Xdnd::Finished {
                target,
                accepted,
                action,
            }) => {
                let cmds = self.dnd.finished(target, accepted, action);
                self.dnd_apply(cmds);
            }
            _ => {}
        }
    }

    /// A SelectionRequest on D's `XdndSelection`: TARGETS, TIMESTAMP, DELETE
    /// and the source's types are answered; data targets stream from the
    /// Wayland offer through the selection engine, and a refusal is a
    /// SelectionNotify with property None (as mutter refuses).
    fn dnd_selection_request(&mut self, e: SelectionRequestEvent) {
        let Some(name) = self
            .x
            .get_atom_name(e.target)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.name).into_owned())
        else {
            self.dnd_refuse(&e);
            return;
        };
        let request = self.dnd_request_seq;
        self.dnd_request_seq += 1;
        let (serve, cmds) = self.dnd.request(e.time, &name, request);
        match serve {
            super::dnd::Serve::Receive(_) => {
                self.dnd_requests.insert(request, e);
            }
            super::dnd::Serve::Targets(names) => {
                let mut atoms = Vec::with_capacity(names.len());
                for name in &names {
                    match self.x.intern_atom(false, name.as_bytes()) {
                        Ok(c) => match c.reply() {
                            Ok(r) => atoms.push(r.atom),
                            Err(err) => {
                                crate::vlog!("dnd: can't intern target {name}: {err}");
                                self.dnd_refuse(&e);
                                return;
                            }
                        },
                        Err(err) => {
                            crate::vlog!("dnd: can't intern target {name}: {err}");
                            self.dnd_refuse(&e);
                            return;
                        }
                    }
                }
                self.dnd_answer(&e, AtomEnum::ATOM.into(), &atoms);
            }
            super::dnd::Serve::Timestamp => {
                let time = if self.dnd_owned_at == 0 {
                    e.time
                } else {
                    self.dnd_owned_at
                };
                self.dnd_answer(&e, AtomEnum::INTEGER.into(), &[time]);
            }
            // DELETE asks for no data: a SelectionNotify with property None
            // is the success mutter answers (the source deletes the file).
            super::dnd::Serve::Delete | super::dnd::Serve::Refuse => self.dnd_refuse(&e),
        }
        self.dnd_apply(cmds);
    }

    /// Writes `values` as the answer to `e` and tells the requestor.
    fn dnd_answer(&self, e: &SelectionRequestEvent, ty: u32, values: &[u32]) {
        let property = if e.property == x11rb::NONE {
            e.target
        } else {
            e.property
        };
        if let Err(err) =
            self.x
                .change_property32(PropMode::REPLACE, e.requestor, property, ty, values)
        {
            crate::vlog!("dnd: can't answer a conversion of XdndSelection: {err}");
            self.dnd_refuse(e);
            return;
        }
        self.dnd_notify(e, property);
    }

    /// A SelectionNotify with property None: the conversion is refused.
    fn dnd_refuse(&self, e: &SelectionRequestEvent) {
        self.dnd_notify(e, x11rb::NONE);
    }

    /// Sends `e`'s SelectionNotify with `property`.
    fn dnd_notify(&self, e: &SelectionRequestEvent, property: u32) {
        let ev = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: e.time,
            requestor: e.requestor,
            selection: e.selection,
            target: e.target,
            property,
        };
        if let Err(err) = self
            .x
            .send_event(false, e.requestor, EventMask::NO_EVENT, ev)
        {
            crate::vlog!("dnd: can't answer a conversion of XdndSelection: {err}");
        }
    }

    /// Feeds one X event to the selection engine and carries out what it
    /// finished.
    fn xsel_event(&mut self, ev: &Event) {
        let done = self.xsel.on_event(&self.x, ev);
        self.xsel_done(done);
    }

    /// Lets the engine read or write the fds that are ready.
    #[cfg(test)]
    fn xsel_pump(&mut self) {
        for (fd, _) in self.xsel.fds() {
            self.xsel_ready(fd);
        }
    }

    /// One of the engine's fds is ready.
    fn xsel_ready(&mut self, fd: i32) {
        let done = self.xsel.on_ready(&self.x, fd);
        self.xsel_done(done);
    }

    /// The engine's timeouts at `now`.
    fn xsel_deadline(&mut self, now: Instant) {
        let done = self.xsel.on_deadline(&self.x, now);
        self.xsel_done(done);
    }

    /// A conversion is over: the drop may now finish (its target's
    /// `XdndFinished` waited for it).
    fn xsel_done(&mut self, done: Vec<super::xsel::Done>) {
        for d in done {
            let id = d.id();
            let result = match d {
                super::xsel::Done::Read(_, result) => {
                    if self.dnd_fetches.contains_key(&id) {
                        self.dnd_fetch_done(id, result);
                    } else if let Some(send) = self.dnd_send_reads.remove(&id) {
                        if let Err(e) = &result {
                            crate::vlog!("dnd: an X -> Wayland conversion ended: {e:?}");
                        }
                        self.dnd_send_failed(send);
                    }
                    continue;
                }
                super::xsel::Done::Write(_, result) => result,
            };
            if result.is_err() {
                crate::vlog!("dnd: a conversion of XdndSelection ended: {result:?}");
            }
            let Some(offer) = self.dnd_transfers.remove(&id) else {
                continue;
            };
            let cmds = self.dnd.transfer_done(offer, monotonic_millis());
            self.dnd_apply(cmds);
        }
    }

    /// The machines' timeouts at the loop's clock.
    fn dnd_tick(&mut self) {
        let cmds = self.dnd.tick(monotonic_millis());
        self.dnd_apply(cmds);
        if self.dnd_deferred_leave.is_some() && !self.dnd.holds_buttons() {
            self.apply_deferred_leave();
        }
        self.xsel_deadline(Instant::now());
    }

    /// The shipped window a surface is, if any.
    fn surface_window(&self, surface: &wl_surface::WlSurface) -> Option<Window> {
        if let Some(w) = surface.data::<Window>() {
            return Some(*w);
        }
        match surface.data::<Target>() {
            Some(Target::Content(w) | Target::Header(w) | Target::Shadow(w)) => Some(*w),
            None => None,
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        state.leave_now();
        match event {
            wl_data_device::Event::DataOffer { id } => {
                let offer = super::dnd::OfferId(id.id().protocol_id());
                state.dnd.data_offer(offer);
                state.dnd_offer_objects.insert(offer, id);
            }
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                let offer = id.map(|o| super::dnd::OfferId(o.id().protocol_id()));
                crate::vlog!(
                    "-showwindows: dispatch {} wl_data_device enter (serial {serial}) offer {offer:?}",
                    state.dispatch_tag()
                );
                state.dnd_enter(serial, &surface, x, y, offer);
            }
            wl_data_device::Event::Leave => {
                crate::vlog!(
                    "-showwindows: dispatch {} wl_data_device leave",
                    state.dispatch_tag()
                );
                state.dnd_leave()
            }
            wl_data_device::Event::Motion { time, x, y } => state.dnd_motion(x, y, time),
            wl_data_device::Event::Drop => {
                crate::vlog!(
                    "-showwindows: dispatch {} wl_data_device drop",
                    state.dispatch_tag()
                );
                state.dnd_drop()
            }
            wl_data_device::Event::Selection { id } => {
                // the Xwayland clipboard relay owns the clipboard: selection
                // offers are destroyed at once (CLP-5 may fall back to them)
                let offer = id.map(|o| super::dnd::OfferId(o.id().protocol_id()));
                let cmds = state.dnd.selection(offer);
                state.dnd_apply(cmds);
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(State, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for State {
    fn event(
        state: &mut Self,
        offer: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        let id = super::dnd::OfferId(offer.id().protocol_id());
        match event {
            wl_data_offer::Event::Offer { mime_type } => state.dnd.offer_mime(id, mime_type),
            wl_data_offer::Event::SourceActions { source_actions } => {
                state.dnd.offer_source_actions(id, source_actions.into())
            }
            wl_data_offer::Event::Action { dnd_action } => {
                crate::vlog!(
                    "-showwindows: dispatch {} wl_data_offer {:?} action {:?}",
                    state.dispatch_tag(),
                    id,
                    dnd_action
                );
                let cmds = state
                    .dnd
                    .offer_action(id, dnd_action.into(), monotonic_millis());
                state.dnd_apply(cmds);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for State {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        state.leave_now();
        let Some(id) = state.dnd_source_id(source) else {
            crate::vlog!(
                "dnd: event {:?} of an unknown wl_data_source {}",
                event,
                source.id().protocol_id()
            );
            return;
        };
        match event {
            wl_data_source::Event::Target { mime_type } => {
                crate::vlog!(
                    "-showwindows: dispatch {} wl_data_source target {mime_type:?}",
                    state.dispatch_tag()
                );
                let cmds = state.dnd.source_target(id, mime_type.as_deref());
                state.dnd_apply(cmds);
            }
            wl_data_source::Event::Send { mime_type, fd } => {
                let send = state.dnd_send_seq;
                state.dnd_send_seq += 1;
                let (started, cmds) = state.dnd.source_send(id, &mime_type, send);
                if started {
                    state.dnd_sends.insert(send, fd);
                }
                state.dnd_apply(cmds);
            }
            wl_data_source::Event::Cancelled => {
                crate::vlog!(
                    "-showwindows: dispatch {} wl_data_source cancelled",
                    state.dispatch_tag()
                );
                state.desk_icon_ended();
                let cmds = state.dnd.source_cancelled(id, monotonic_millis());
                state.dnd_apply(cmds);
            }
            wl_data_source::Event::DndDropPerformed => {
                crate::vlog!(
                    "-showwindows: dispatch {} wl_data_source dnd_drop_performed",
                    state.dispatch_tag()
                );
                state.desk_icon_ended();
                let cmds = state.dnd.source_drop_performed(id, monotonic_millis());
                state.dnd_apply(cmds);
            }
            wl_data_source::Event::DndFinished => {
                crate::vlog!(
                    "-showwindows: dispatch {} wl_data_source dnd_finished",
                    state.dispatch_tag()
                );
                let cmds = state.dnd.source_finished(id, monotonic_millis());
                state.dnd_apply(cmds);
            }
            wl_data_source::Event::Action { dnd_action } => {
                crate::vlog!(
                    "-showwindows: dispatch {} wl_data_source action {:?}",
                    state.dispatch_tag(),
                    dnd_action
                );
                let cmds = state.dnd.source_action(id, dnd_action.into());
                state.dnd_apply(cmds);
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ignore xdg_activation_v1::XdgActivationV1);
wayland_client::delegate_noop!(State: ignore xdg_positioner::XdgPositioner);
wayland_client::delegate_noop!(State: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
wayland_client::delegate_noop!(State: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);
wayland_client::delegate_noop!(State: ignore wp_viewporter::WpViewporter);
wayland_client::delegate_noop!(State: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
wayland_client::delegate_noop!(State: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
wayland_client::delegate_noop!(State: ignore wp_viewport::WpViewport);
wayland_client::delegate_noop!(State: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
wayland_client::delegate_noop!(State: ignore wp_fractional_scale_v1::WpFractionalScaleV1);
wayland_client::delegate_noop!(State: ignore zwp_tablet_manager_v2::ZwpTabletManagerV2);
wayland_client::delegate_noop!(State: ignore wl_data_device_manager::WlDataDeviceManager);
wayland_client::delegate_noop!(State: ignore zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2);
wayland_client::delegate_noop!(State: ignore zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2);

/// The touch screen drives the reverse pointer, as Xwayland's pointer
/// emulation does for core and XI 1 clients: the first touch point moves the
/// pointer and holds button 1 until it lifts. (The engines have no XI 2.2
/// touch device for real touch events.)
impl Dispatch<wl_touch::WlTouch, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_touch::WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        state.leave_now();
        match event {
            wl_touch::Event::Down {
                surface,
                id,
                x,
                y,
                time,
                ..
            } => {
                state.touch_down += 1;
                let Some((w, (x, y))) = state.surface_point(&surface, x, y) else {
                    return;
                };
                // P2: a touch begin on a window pings it, as a press does
                // (`meta_window_handle_ungrabbed_event`)
                state.ping_press(w, time);
                // only the first point of a touch sequence emulates
                if let Some(w) =
                    touch_emulation_starts(&mut state.touch_emulating, state.touch_down, id, w)
                {
                    state.pointer_on = Some(w);
                    state.input_time = time;
                    state.motion(w, x, y, Some(time));
                    state.button(0x110, true);
                }
            }
            wl_touch::Event::Motion { time, id, x, y } => {
                if touch_motion_drives(state.touch_emulating, id)
                    && let Some((_, w)) = state.touch_emulating
                {
                    state.motion(w, x, y, Some(time));
                }
            }
            wl_touch::Event::Up { id, .. } => {
                state.touch_down = state.touch_down.saturating_sub(1);
                if touch_lift_ends(&mut state.touch_emulating, id) {
                    state.button(0x110, false);
                }
            }
            wl_touch::Event::Cancel => {
                state.touch_down = 0;
                if touch_emulation_ends(&mut state.touch_emulating) {
                    state.button(0x110, false);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_tablet_v2::ZwpTabletV2, ()> for State {
    fn event(
        _: &mut Self,
        tablet: &zwp_tablet_v2::ZwpTabletV2,
        event: zwp_tablet_v2::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_v2::Event::Removed = event {
            tablet.destroy();
        }
    }
}

impl Dispatch<zwp_tablet_seat_v2::ZwpTabletSeatV2, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwp_tablet_seat_v2::ZwpTabletSeatV2,
        _: zwp_tablet_seat_v2::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }

    wayland_client::event_created_child!(State, zwp_tablet_seat_v2::ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (zwp_tablet_v2::ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (zwp_tablet_tool_v2::ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (zwp_tablet_pad_v2::ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<zwp_tablet_pad_v2::ZwpTabletPadV2, ()> for State {
    fn event(
        _: &mut Self,
        pad: &zwp_tablet_pad_v2::ZwpTabletPadV2,
        event: zwp_tablet_pad_v2::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_pad_v2::Event::Removed = event {
            pad.destroy();
        }
    }

    wayland_client::event_created_child!(State, zwp_tablet_pad_v2::ZwpTabletPadV2, [
        zwp_tablet_pad_v2::EVT_GROUP_OPCODE => (zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2, ()),
    ]);
}

impl Dispatch<zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2,
        _: zwp_tablet_pad_group_v2::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }

    wayland_client::event_created_child!(State, zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2, [
        zwp_tablet_pad_group_v2::EVT_RING_OPCODE => (zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2, ()),
        zwp_tablet_pad_group_v2::EVT_STRIP_OPCODE => (
            zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
            ()
        ),
    ]);
}

/// A pen or eraser on a shown window drives the reverse pointer the way
/// Xwayland's stylus device moves the core pointer: the tip is button 1,
/// BTN_STYLUS / BTN_STYLUS2 / BTN_STYLUS3 are 2 / 3 / 8. Pressure and tilt
/// can't go through XTest; an engine with a real tablet device would be
/// needed for them.
impl Dispatch<zwp_tablet_tool_v2::ZwpTabletToolV2, ()> for State {
    fn event(
        state: &mut Self,
        tool: &zwp_tablet_tool_v2::ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        state.leave_now();
        match event {
            zwp_tablet_tool_v2::Event::ProximityIn { surface, .. } => {
                let Some((w, _)) = state.surface_point(&surface, 0.0, 0.0) else {
                    return;
                };
                if w == 0 || state.tool_on.is_some() {
                    return; // another tool drives the pointer
                }
                state.tool_on = Some((tool.id(), w));
                state.pointer_on = Some(w);
            }
            _ if state
                .tool_on
                .as_ref()
                .is_none_or(|(id, _)| *id != tool.id()) =>
            {
                if matches!(event, zwp_tablet_tool_v2::Event::Removed) {
                    tool.destroy();
                }
            }
            zwp_tablet_tool_v2::Event::ProximityOut => state.tool_gone(),
            zwp_tablet_tool_v2::Event::Motion { x, y } => state.tool_motion = Some((x, y)),
            zwp_tablet_tool_v2::Event::Down { .. } => state.tool_presses.push((0x110, true)),
            zwp_tablet_tool_v2::Event::Up => state.tool_presses.push((0x110, false)),
            zwp_tablet_tool_v2::Event::Button {
                button,
                state: WEnum::Value(bs),
                ..
            } => {
                if let Some(code) = tool_button(button) {
                    state
                        .tool_presses
                        .push((code, bs == zwp_tablet_tool_v2::ButtonState::Pressed));
                }
            }
            zwp_tablet_tool_v2::Event::Frame { time } => {
                if state.tool_presses.iter().any(|(_, pressed)| *pressed) {
                    state.input_time = time;
                }
                state.tool_frame(time);
            }
            zwp_tablet_tool_v2::Event::Removed => {
                state.tool_gone();
                tool.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, Window> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &Window,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        // enter/leave (which output) matter for HiDPI, not yet handled
    }
}

#[cfg(test)]
mod tests {
    /// A monitor at `x` (1280x800), unscaled.
    fn monitor(x: i32) -> winsync::MonitorInfo {
        let r = winsync::Rect::new(x, 0, 1280, 800);
        winsync::MonitorInfo {
            index: x / 1024,
            rect: r,
            work_area: r,
            scale: 1.0,
            primary: x == 0,
        }
    }

    /// The sync's layout state (`Sync::follow`, without the D-Bus client).
    struct Layout {
        why: Option<String>,
        on: bool,
        scale: u32,
    }

    impl Layout {
        fn got(&mut self, monitors: &[winsync::MonitorInfo], screen: (u16, u16)) -> Turn {
            let fits = winsync::layout_fits(monitors, screen, self.scale);
            self.why = fits.clone().err();
            let turn = match (fits.is_ok(), self.on) {
                (true, false) => Turn::On,
                (false, true) => Turn::Off,
                _ => Turn::AsIs,
            };
            if let Turn::On | Turn::Off = turn {
                self.on = fits.is_ok();
            }
            turn
        }
    }

    #[test]
    fn the_sync_comes_back_when_the_layout_fits_again() {
        // A: the scale round trip, with the X screen in physical pixels.
        // 100 %: the sync is on; 125 %: off, with the reason logged once;
        // 100 % again: the answer alone brings it back (before, it was
        // dropped while the sync was off and it never came back)
        let screen = (2304, 800);
        let mut l = Layout {
            why: None,
            on: false,
            scale: 1,
        };
        let mut scaled = monitor(0);
        scaled.scale = 1.25;
        assert_eq!(l.got(&[monitor(0)], screen), Turn::On);
        assert_eq!(l.got(&[scaled.clone()], screen), Turn::Off);
        assert!(l.why.as_deref().unwrap().contains("HiDPI off"));
        assert_eq!(l.got(&[monitor(0)], screen), Turn::On);
        assert_eq!(l.why, None);
        // and the same twice in a row: nothing to do
        assert_eq!(l.got(&[monitor(0)], screen), Turn::AsIs);
        // an answer that does not fit while it is off: still off
        let mut l = Layout {
            why: None,
            on: false,
            scale: 1,
        };
        assert_eq!(l.got(&[scaled], screen), Turn::AsIs);
        // two monitors, the second one scaled (a scale is per monitor)
        let mut two = vec![monitor(0), monitor(1024)];
        let mut second = two[1].clone();
        second.scale = 2.0;
        two[1] = second;
        let mut l = Layout {
            why: None,
            on: true,
            scale: 1,
        };
        assert_eq!(l.got(&two, screen), Turn::Off);
        two[1].scale = 1.0;
        assert_eq!(l.got(&two, screen), Turn::On);
        // B: the X screen shrank below the layout and grew back (no
        // engine resize is coming: the answer alone decides)
        let mut l = Layout {
            why: None,
            on: true,
            scale: 1,
        };
        assert_eq!(l.got(&two, (1024, 800)), Turn::Off);
        assert_eq!(l.got(&two, screen), Turn::On);
        // the desktop names no monitor (never seen yet): not a layout
        let mut l = Layout {
            why: None,
            on: true,
            scale: 1,
        };
        assert_eq!(l.got(&[], screen), Turn::Off);
    }

    #[test]
    fn the_work_area_covers_the_monitors_work_areas() {
        // the VM's two heads: the top bar takes the top 32 pixels of the first, so a _NET_WORKAREA of the first
        // monitor's work area alone would cut the second monitor off
        let mut a = monitor(0);
        a.work_area = winsync::Rect::new(0, 32, 1280, 768);
        // (the second monitor's work area is a pixel short of its monitor: a monitor whose work area is the
        // whole of it takes nothing off the work area)
        let mut b = monitor(0);
        b.index = 1;
        b.rect = winsync::Rect::new(1280, 32, 1024, 700);
        b.work_area = winsync::Rect::new(1280, 32, 1024, 699);
        b.primary = false;
        let monitors = vec![a.clone(), b];
        // what the desktop says (GetWorkArea): as it is, cut to the X screen
        let all = winsync::Rect::new(0, 32, 2304, 768);
        assert_eq!(work_area(&monitors, Some(all), (2304, 800)), all);
        assert_eq!(
            work_area(&monitors, Some(all), (2048, 780)),
            winsync::Rect::new(0, 32, 2048, 748)
        );
        // without it, the first monitor's work area grown to hold the second's
        let primary = Some(a.work_area);
        assert_eq!(
            work_area(&monitors, primary, (2304, 800)),
            winsync::Rect::new(0, 32, 2304, 768)
        );
        // the X screen cuts it
        assert_eq!(
            work_area(&monitors, primary, (1280, 800)),
            winsync::Rect::new(0, 32, 1280, 768)
        );
        // no monitor yet: nothing to publish, and nothing published
        assert_eq!(
            work_area(&[], None, (2304, 800)),
            winsync::Rect::new(0, 0, 0, 0)
        );
    }

    #[test]
    fn desktop_names_are_utf8_each_followed_by_nul() {
        // as mutter writes _NET_DESKTOP_NAMES: UTF8_STRING, every name then NUL; an
        // empty name is its own NUL, and a non-ASCII name keeps its UTF-8 bytes
        assert_eq!(
            super::desktop_names_bytes(&["First", "Ünïcode", ""]),
            b"First\0\xc3\x9cn\xc3\xafcode\0\0"
        );
        assert_eq!(super::desktop_names_bytes(&[]), b"");
    }

    #[test]
    fn all_workspaces_is_the_u32_desktop_sentinel() {
        assert_eq!(super::desktop_index(-1), u32::MAX);
        assert_eq!(super::desktop_index(0), 0);
        assert_eq!(super::desktop_index(7), 7);
    }

    #[test]
    fn workspace_areas_are_one_work_area_per_desktop_and_stale_ones_go() {
        let ws = winsync::Workspaces {
            active: 1,
            showing_desktop: None,
            list: vec![
                winsync::WorkspaceInfo {
                    name: "one".into(),
                    area: winsync::Rect::new(0, 32, 2304, 768),
                    monitors: vec![winsync::Rect::new(0, 32, 1280, 768)],
                },
                winsync::WorkspaceInfo {
                    name: "two".into(),
                    area: winsync::Rect::new(0, 0, 2304, 800),
                    monitors: vec![
                        winsync::Rect::new(0, 0, 1280, 800),
                        winsync::Rect::new(1280, 0, 1024, 800),
                    ],
                },
            ],
        };
        let (areas, per) = super::workspace_area_properties(&ws, winsync::Space::new(2));
        assert_eq!(
            areas,
            [0, 64, 4608, 1536, 0, 0, 4608, 1600],
            "one _NET_WORKAREA rectangle per workspace, in X pixels"
        );
        assert_eq!(
            per,
            vec![
                vec![0, 64, 2560, 1536],
                vec![0, 0, 2560, 1600, 2560, 0, 2048, 1600],
            ],
            "each workspace's _GTK_WORKAREAS_D<i>: one rectangle per monitor"
        );
        // a longer list published before leaves D2..D4 stale
        assert_eq!(
            super::stale_workspace_slots(2, 5).collect::<Vec<_>>(),
            [2, 3, 4]
        );
        assert!(super::stale_workspace_slots(5, 2).next().is_none());
    }

    #[test]
    fn net_supported_names_window_state_whether_or_not_the_layout_fits() {
        let a = super::Atoms {
            net_supported: 1,
            net_wm_state: 2,
            net_wm_state_skip_taskbar: 9,
            net_active_window: 10,
            net_wm_state_above: 11,
            net_wm_state_demands_attention: 12,
            net_wm_state_sticky: 14,
            net_workarea: 20,
            gtk_workareas: 21,
            gtk_workareas_d0: 22,
            net_frame_extents: 30,
            net_request_frame_extents: 31,
            gtk_show_window_menu: 40,
            net_wm_desktop: 50,
            net_number_of_desktops: 51,
            net_current_desktop: 52,
            net_desktop_names: 53,
            net_desktop_geometry: 54,
            net_desktop_viewport: 55,
            net_showing_desktop: 56,
            ..Default::default()
        };
        let state = [10, 11, 12];
        let area = [20, 21, 22];
        let workspace = [50, 51, 52, 53, 54, 55];
        let has = |v: &[u32], atoms: &[u32]| atoms.iter().all(|x| v.contains(x));
        let none = |v: &[u32], atoms: &[u32]| !atoms.iter().any(|x| v.contains(x));
        let features = features_030();
        let at = |decorations, reach, work_area| super::Carries {
            decorations,
            reach,
            features: &features,
            work_area,
            activation: false,
            sync: false,
        };
        // no extension: what 0.1.2 carries out
        let v = super::supported(&a, at(false, winsync::Reach::default(), false));
        assert!(has(&v, &[1, 2, 40]) && none(&v, &state) && none(&v, &area) && none(&v, &[30, 31]));
        // the extension, the layout does not fit (C1): activation, keep-above
        // and attention are carried out, so they are announced; no work area
        let v = super::supported(&a, at(false, winsync::Reach::new(true, false), false));
        assert!(has(&v, &state) && none(&v, &area), "{v:?}");
        // the layout fits too: the work area once it is published
        let v = super::supported(&a, at(true, winsync::Reach::new(true, true), false));
        assert!(has(&v, &state) && none(&v, &area) && has(&v, &[30, 31]));
        let v = super::supported(&a, at(false, winsync::Reach::new(true, true), true));
        assert!(has(&v, &state) && has(&v, &area));
        // E7: the workspace mirror's hints follow its feature (the 0.3.0
        // features have no `workspaces`)
        assert!(none(&v, &workspace), "{v:?}");
        let mut with_workspaces = features_030();
        with_workspaces.push("workspaces".to_owned());
        let v = super::supported(
            &a,
            super::Carries {
                decorations: false,
                reach: winsync::Reach::new(true, true),
                features: &with_workspaces,
                work_area: false,
                activation: false,
                sync: false,
            },
        );
        assert!(has(&v, &workspace), "{v:?}");
        // E9: _NET_SHOWING_DESKTOP follows `showing-desktop` (an E7
        // extension's GetWorkspaces does not carry the flag)
        assert!(none(&v, &[56]), "{v:?}");
        let mut with_showing = with_workspaces.clone();
        with_showing.push("showing-desktop".to_owned());
        let v = super::supported(
            &a,
            super::Carries {
                decorations: false,
                reach: winsync::Reach::new(true, true),
                features: &with_showing,
                work_area: false,
                activation: false,
                sync: false,
            },
        );
        assert!(has(&v, &workspace) && has(&v, &[56]), "{v:?}");
        // the extension went (the lock screen) while the layout still fits
        let v = super::supported(
            &a,
            super::Carries {
                decorations: false,
                reach: winsync::Reach::new(false, true),
                features: &with_workspaces,
                work_area: false,
                activation: false,
                sync: false,
            },
        );
        assert!(none(&v, &state) && none(&v, &workspace), "{v:?}");
        // W6/E2: SKIP_TASKBAR is announced only when the extension carries
        // it out (`skip-taskbar`); an old extension leaves it out
        let mut with = features_030();
        with.push("skip-taskbar".to_owned());
        let v = super::supported(
            &a,
            super::Carries {
                decorations: false,
                reach: winsync::Reach::new(true, false),
                features: &with,
                work_area: false,
                activation: false,
                sync: false,
            },
        );
        assert!(v.contains(&9), "{v:?}");
        let v = super::supported(&a, at(false, winsync::Reach::new(true, false), false));
        assert!(!v.contains(&9), "{v:?}");
        // E8/W4: STICKY only with the extension's `sticky` feature
        let mut with = features_030();
        with.push("sticky".to_owned());
        let v = super::supported(
            &a,
            super::Carries {
                decorations: false,
                reach: winsync::Reach::new(true, false),
                features: &with,
                work_area: false,
                activation: false,
                sync: false,
            },
        );
        assert!(v.contains(&14), "{v:?}");
        let v = super::supported(&a, at(false, winsync::Reach::new(true, false), false));
        assert!(!v.contains(&14), "{v:?}");
    }

    #[test]
    fn the_frame_messages_are_announced_with_the_sync_extension_and_the_request_never() {
        // mutter lists _NET_WM_FRAME_DRAWN and _NET_WM_FRAME_TIMINGS (R
        // measured), and its "Oddities" (atomnames.h) keep
        // _NET_WM_SYNC_REQUEST and _NET_WM_SYNC_REQUEST_COUNTER off the list
        let a = super::Atoms {
            net_supported: 1,
            net_wm_frame_drawn: 30,
            net_wm_frame_timings: 31,
            net_wm_sync_request: 32,
            net_wm_sync_request_counter: 33,
            ..Default::default()
        };
        let no_features: Vec<String> = Vec::new();
        let at = |sync| super::Carries {
            decorations: false,
            reach: winsync::Reach::default(),
            features: &no_features,
            work_area: false,
            activation: false,
            sync,
        };
        let v = super::supported(&a, at(true));
        assert!(v.contains(&30) && v.contains(&31), "{v:?}");
        assert!(!v.contains(&32) && !v.contains(&33), "{v:?}");
        let v = super::supported(&a, at(false));
        assert!(!v.contains(&30) && !v.contains(&31), "no SYNC: {v:?}");
    }

    #[test]
    fn xdg_activation_announces_activation_and_attention_without_the_extension() {
        // A2: xdg_activation alone carries both, so their hints are
        // announced even when no extension is there.
        let a = super::Atoms {
            net_supported: 1,
            net_active_window: 10,
            net_wm_state_demands_attention: 12,
            ..Default::default()
        };
        let no_features: Vec<String> = Vec::new();
        let at = |activation| super::Carries {
            decorations: false,
            reach: winsync::Reach::default(),
            features: &no_features,
            work_area: false,
            activation,
            sync: false,
        };
        let v = super::supported(&a, at(true));
        assert!(v.contains(&10) && v.contains(&12), "{v:?}");
        let v = super::supported(&a, at(false));
        assert!(!v.contains(&10) && !v.contains(&12), "{v:?}");
        // an extension without the feature does not take it away when
        // xdg_activation is bound
        let less = vec!["above".to_owned()];
        let v = super::supported(
            &a,
            super::Carries {
                decorations: false,
                reach: winsync::Reach::new(true, false),
                features: &less,
                work_area: false,
                activation: true,
                sync: false,
            },
        );
        assert!(v.contains(&10) && v.contains(&12), "{v:?}");
    }

    /// The 0.3.0 extension's `Features`.
    fn features_030() -> Vec<String> {
        [
            "move-resize",
            "clamp-work-area",
            "initial-position",
            "activate",
            "raise",
            "above",
            "demands-attention",
            "stick",
            "workspace",
            "minimize",
            "state",
            "monitors",
            "restacked",
            "work-area",
            "pointer",
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn net_supported_is_one_table_of_what_is_carried_out() {
        let a = super::Atoms {
            net_supported: 1,
            net_wm_state: 2,
            net_wm_state_modal: 3,
            net_wm_state_max_vert: 4,
            net_wm_state_max_horz: 5,
            net_wm_state_fullscreen: 6,
            net_wm_state_focused: 7,
            net_wm_state_hidden: 8,
            net_wm_state_skip_taskbar: 9,
            net_wm_state_below: 13,
            net_wm_state_sticky: 14,
            net_wm_state_skip_pager: 15,
            net_active_window: 10,
            net_wm_state_above: 11,
            net_wm_state_demands_attention: 12,
            ..Default::default()
        };
        let all = features_030();
        let at = |reach, features: &[String]| {
            super::supported(
                &a,
                super::Carries {
                    decorations: false,
                    reach,
                    features,
                    work_area: false,
                    activation: false,
                    sync: false,
                },
            )
        };
        let state = winsync::Reach::new(true, false);
        // _NET_WM_STATE_FOCUSED is the desktop's focus (xdg_toplevel's
        // activated): announced with or without the extension (W14)
        for v in [at(winsync::Reach::default(), &[]), at(state, &all)] {
            assert!([1, 2, 3, 4, 5, 6, 7].iter().all(|x| v.contains(x)), "{v:?}");
            // without the extension's `hidden` feature nothing carries out
            // HIDDEN; SKIP_*, BELOW and STICKY are never announced (a
            // HIDDEN request is ignored, as mutter does)
            assert!(![8, 9, 13, 14, 15].iter().any(|x| v.contains(x)), "{v:?}");
        }
        // the extension's `hidden` feature reports minimises: HIDDEN is
        // announced with it, and only with it
        let mut with_hidden = all.clone();
        with_hidden.push("hidden".to_owned());
        assert!(at(state, &with_hidden).contains(&8));
        assert!(!at(state, &all).contains(&8));
        // E12: BELOW is announced only with the window extension's `below`
        // feature (keep-below is emulated there over `win.lower()`)
        let mut with_below = all.clone();
        with_below.push("below".to_owned());
        assert!(at(state, &with_below).contains(&13));
        assert!(!at(state, &all).contains(&13));
        // each window-state hint by its own extension feature: an extension
        // without one leaves that hint out
        assert!([10, 11, 12].iter().all(|x| at(state, &all).contains(x)));
        for (feature, atom) in [("activate", 10), ("above", 11), ("demands-attention", 12)] {
            let less: Vec<String> = all.iter().filter(|f| *f != feature).cloned().collect();
            let v = at(state, &less);
            assert!(!v.contains(&atom), "{feature}: {v:?}");
            assert_eq!(v.len(), at(state, &all).len() - 1, "{feature}");
        }
        assert!(![10, 11, 12].iter().any(|x| at(state, &[]).contains(x)));
        // no atom twice (the atoms left 0 here aside)
        let v: Vec<u32> = at(state, &all).into_iter().filter(|x| *x != 0).collect();
        let mut u = v.clone();
        u.sort_unstable();
        u.dedup();
        assert_eq!(u.len(), v.len());
    }

    #[test]
    fn net_supported_has_the_net_wm_ping_row_only_with_not_responding() {
        let a = super::Atoms {
            net_supported: 1,
            net_wm_ping: 60,
            ..Default::default()
        };
        let at = |features: &[String]| {
            super::supported(
                &a,
                super::Carries {
                    decorations: false,
                    reach: winsync::Reach::new(true, false),
                    features,
                    work_area: false,
                    activation: false,
                    sync: false,
                },
            )
        };
        let with = vec!["not-responding".to_owned()];
        assert!(at(&with).contains(&60));
        assert!(!at(&[]).contains(&60));
    }

    #[test]
    fn net_supported_announces_allowed_actions_and_the_actions_it_offers() {
        let a = super::Atoms {
            net_supported: 1,
            net_wm_allowed_actions: 50,
            net_wm_action_move: 51,
            net_wm_action_resize: 52,
            net_wm_action_minimize: 53,
            net_wm_action_maximize_horz: 54,
            net_wm_action_maximize_vert: 55,
            net_wm_action_fullscreen: 56,
            net_wm_action_close: 57,
            net_wm_action_change_desktop: 58,
            net_wm_action_above: 59,
            net_wm_action_below: 60,
            ..Default::default()
        };
        let features = ["workspace".to_owned(), "below".to_owned()];
        let at = |reach, features: &[String]| {
            super::supported(
                &a,
                super::Carries {
                    decorations: false,
                    reach,
                    features,
                    work_area: false,
                    activation: false,
                    sync: false,
                },
            )
        };
        let state = winsync::Reach::new(true, false);
        for v in [at(winsync::Reach::default(), &[]), at(state, &features)] {
            assert!(
                [50, 51, 52, 53, 54, 55, 56, 57, 59]
                    .iter()
                    .all(|x| v.contains(x)),
                "{v:?}"
            );
        }
        // BELOW and CHANGE_DESKTOP only with their extension features
        assert!(!at(winsync::Reach::default(), &[]).contains(&58));
        assert!(!at(winsync::Reach::default(), &[]).contains(&60));
        assert!(at(state, &features).contains(&58));
        assert!(at(state, &features).contains(&60));
        assert!(!at(state, &["workspace".to_owned()]).contains(&60));
        assert!(!at(state, &["below".to_owned()]).contains(&58));
    }

    #[test]
    fn the_window_sync_is_turned_off_by_extension_off_only() {
        assert!(super::sync_turned_off(Some("off")));
        assert!(super::sync_turned_off(Some(" OFF\n")));
        assert!(!super::sync_turned_off(Some("auto")));
        assert!(!super::sync_turned_off(Some("")));
        assert!(!super::sync_turned_off(None));
    }

    #[test]
    fn a_window_that_opened_maximised_is_restored_to_its_clients_own_size() {
        use super::restore_size;
        let own = Some((220, 140));
        // mutter 50.1's restore configure: 0x0, "the client decides" (the
        // desktop never had another size for the window)
        assert_eq!(restore_size(own, (0, 0), (1280, 688)), own);
        // a compositor that repeats the maximised size instead
        assert_eq!(restore_size(own, (1280, 688), (1280, 688)), own);
        assert_eq!(restore_size(own, (0, 688), (1280, 688)), own);
        // a size of the compositor's own choice is followed
        assert_eq!(restore_size(own, (640, 480), (1280, 688)), None);
        // already the client's size: nothing to do
        assert_eq!(restore_size(own, (220, 140), (220, 140)), None);
        // any other window, or a later restore (the desktop knows a size of
        // its own by then): the configure is followed
        assert_eq!(restore_size(None, (1280, 688), (1280, 688)), None);
        assert_eq!(restore_size(None, (0, 0), (1280, 688)), None);
        // never a size that cannot be shown
        assert_eq!(
            restore_size(Some((u16::MAX, u16::MAX)), (0, 0), (1280, 688)),
            None
        );
    }

    #[test]
    fn the_own_size_lasts_until_a_configure_the_compositor_does_not_size() {
        use super::{TopStates, first_restore};
        let own = Some((220, 140));
        let st = |maximized, fullscreen, tiled: bool| TopStates {
            constrained: 0,
            maximized,
            fullscreen,
            tiles: if tiled {
                decor::TILE_LEFT | decor::TILE_TOP
            } else {
                0
            },
            activated: false,
            resizing: false,
            suspended: false,
        };
        // Wine's SW_SHOWMAXIMIZED, then SetWindowPlacement right after the
        // map: mutter answers both in one batch, (1280x688, maximized) then
        // (0x0, none). The maximised configure keeps the own size; the
        // restore, compared with what X was just told (1280x688, not the
        // 220x140 X still reports), gives it back
        assert_eq!(
            first_restore(own, false, st(true, false, true), (1280, 688), (220, 140)),
            (None, own)
        );
        assert_eq!(
            first_restore(own, true, st(false, false, false), (0, 0), (1280, 688)),
            (own, None)
        );
        // a restore of the compositor's own size is followed, and the own
        // size goes
        assert_eq!(
            first_restore(own, true, st(false, false, false), (640, 480), (1280, 688)),
            (None, None)
        );
        // a compositor that did not maximise the window: its first configure
        // is a normal one, and the own size goes unused
        assert_eq!(
            first_restore(own, false, st(false, false, false), (0, 0), (220, 140)),
            (None, None)
        );
        // fullscreen to maximised (mutter keeps both) is no restore
        assert_eq!(
            first_restore(own, true, st(true, false, true), (0, 0), (1280, 720)),
            (None, own)
        );
        // tiled from maximised (Super+Left): the compositor's size, and the
        // own size stays for the restore from there
        assert_eq!(
            first_restore(own, true, st(false, false, true), (640, 688), (1280, 688)),
            (None, own)
        );
        assert_eq!(
            first_restore(own, true, st(false, false, false), (0, 0), (640, 688)),
            (own, None)
        );
        // any other window
        assert_eq!(
            first_restore(None, true, st(false, false, false), (0, 0), (1280, 688)),
            (None, None)
        );
    }

    #[test]
    fn a_state_the_compositor_sizes_keeps_its_size_over_a_0x0_configure() {
        use super::{StateSizes, TopStates};
        let st = |maximized, fullscreen| TopStates {
            constrained: 0,
            maximized,
            fullscreen,
            tiles: 0,
            activated: false,
            resizing: false,
            suspended: false,
        };
        // a window that opened maximised and fullscreen: mutter 50.1 sizes
        // both, then answers the client leaving fullscreen with a maximised
        // 0x0 (its saved rectangle predates any size)
        let mut z = StateSizes::default();
        assert_eq!(z.work(st(true, false), (1280, 688), 1), (1280, 688));
        assert_eq!(z.work(st(true, true), (1280, 720), 1), (1280, 720));
        assert_eq!(z.work(st(true, false), (0, 0), 1), (1280, 688));
        assert_eq!(z.work(st(true, true), (0, 0), 1), (1280, 720));
        // one dimension left to the client
        assert_eq!(z.work(st(true, false), (1000, 0), 1), (1000, 688));
        // the last size counts
        assert_eq!(z.work(st(true, false), (1024, 600), 1), (1024, 600));
        assert_eq!(z.work(st(true, false), (0, 0), 1), (1024, 600));
        // in the S of now (X pixels are logical x S)
        assert_eq!(z.work(st(true, false), (0, 0), 2), (2048, 1200));
        // no size known for the state: as it came
        let mut z = StateSizes::default();
        assert_eq!(z.work(st(true, false), (0, 0), 1), (0, 0));
        // a normal configure is the client's to size: as it came, kept for
        // nothing
        assert_eq!(z.work(st(false, false), (0, 0), 1), (0, 0));
        assert_eq!(z.work(st(false, false), (300, 200), 1), (300, 200));
        assert_eq!(z, StateSizes::default());
    }

    #[test]
    fn wm_state_is_normal_while_shown_and_withdrawn_once_the_client_withdrew() {
        use x11rb::protocol::xproto::{AtomEnum, CreateWindowAux};
        let Some(xvfb) = crate::xvfb::tests::TestXvfb::start() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let x = xvfb.connect();
        let atom = |n: &[u8]| x.intern_atom(false, n).unwrap().reply().unwrap().atom;
        let a = super::Atoms {
            wm_state: atom(b"WM_STATE"),
            net_wm_state: atom(b"_NET_WM_STATE"),
            net_wm_desktop: atom(b"_NET_WM_DESKTOP"),
            net_wm_fullscreen_monitors: atom(b"_NET_WM_FULLSCREEN_MONITORS"),
            ..Default::default()
        };
        let root = x.setup().roots[0].root;
        let w = x.generate_id().unwrap();
        x.create_window(
            0,
            w,
            root,
            0,
            0,
            100,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap();
        // what a client reads back, as from mutter: type WM_STATE, format
        // 32, [state, None]
        let read = |p: u32| {
            let r = x
                .get_property(false, w, p, AtomEnum::ANY, 0, 16)
                .unwrap()
                .reply()
                .unwrap();
            (
                r.type_,
                r.format,
                r.value32().map(|v| v.collect::<Vec<u32>>()),
            )
        };
        super::set_wm_state(&x, w, &a, wmstate::Icccm::Normal)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(read(a.wm_state), (a.wm_state, 32, Some(vec![1, 0])));
        // the state the window manager keeps on the window, as a client
        // that wrote it before map (or the bridge) left it
        x.change_property32(
            PropMode::REPLACE,
            w,
            a.net_wm_state,
            AtomEnum::ATOM,
            &[a.wm_state],
        )
        .unwrap();
        x.change_property32(
            PropMode::REPLACE,
            w,
            a.net_wm_desktop,
            AtomEnum::CARDINAL,
            &[2],
        )
        .unwrap();
        x.change_property32(
            PropMode::REPLACE,
            w,
            a.net_wm_fullscreen_monitors,
            AtomEnum::CARDINAL,
            &[0, 0, 0, 0],
        )
        .unwrap();
        // the client withdraws it: the state goes, WM_STATE says Withdrawn
        super::withdraw(&x, w, &a);
        let none = (x11rb::NONE, 0, None);
        assert_eq!(read(a.net_wm_state), none);
        assert_eq!(read(a.net_wm_desktop), none);
        assert_eq!(read(a.net_wm_fullscreen_monitors), none);
        assert_eq!(read(a.wm_state), (a.wm_state, 32, Some(vec![0, 0])));
        // mapped again: Normal again
        super::set_wm_state(&x, w, &a, wmstate::Icccm::Normal)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(read(a.wm_state), (a.wm_state, 32, Some(vec![1, 0])));
        // a destroy unmaps too: withdrawing a window that is gone raises no
        // error on the connection (each BadWindow is the window's, ignored)
        x.destroy_window(w).unwrap().check().unwrap();
        super::withdraw(&x, w, &a);
        x.get_input_focus().unwrap().reply().unwrap();
        assert!(
            x.poll_for_event().unwrap().is_none(),
            "an X error from withdrawing a window that is gone"
        );
    }

    #[test]
    fn the_synthetic_configure_notify_is_icccm_4_1_5s() {
        let e = super::synthetic_configure(0x400001, -20, 30, 640, 480, 1);
        assert_eq!(
            e.response_type,
            x11rb::protocol::xproto::CONFIGURE_NOTIFY_EVENT
        );
        assert_eq!((e.event, e.window), (0x400001, 0x400001));
        assert_eq!(e.above_sibling, x11rb::NONE);
        assert_eq!(
            (e.x, e.y, e.width, e.height, e.border_width),
            (-20, 30, 640, 480, 1)
        );
        assert!(!e.override_redirect);
        // root coordinates beyond X's 16 bits are clamped, not wrapped
        let e = super::synthetic_configure(1, 70000, -70000, 1 << 20, 5, 0);
        assert_eq!((e.x, e.y, e.width), (i16::MAX, i16::MIN, u16::MAX));
        // the wire form: a ConfigureNotify (22) the server forwards as is
        let bytes: [u8; 32] = e.into();
        assert_eq!(bytes[0], 22);
    }

    #[test]
    fn size_hints_become_limits() {
        use super::size_limits;
        // flags PMinSize|PMaxSize, min 640x480, max 1800x1200
        let mut v = [0u32; 18];
        v[0] = (1 << 4) | (1 << 5);
        (v[5], v[6], v[7], v[8]) = (640, 480, 1800, 1200);
        assert_eq!(size_limits(&v), ((640, 480), (1800, 1200)));
        // Qt's "no maximum" (16777215) is none
        (v[7], v[8]) = (16_777_215, 16_777_215);
        assert_eq!(size_limits(&v), ((640, 480), (0, 0)));
        // flags off: none
        v[0] = 0;
        assert_eq!(size_limits(&v), ((0, 0), (0, 0)));
        assert_eq!(size_limits(&[]), ((0, 0), (0, 0)));
    }

    #[test]
    fn a_resize_snaps_down_to_the_hints_increments_and_base() {
        let snap_resize =
            |v: &[u32], w, h| super::snap_resize(v, (w, h), (w, h), 1, super::Dragged::Corner);
        // xterm/urxvt: PResizeInc|PBaseSize, a cell 10x17, base 4x8
        let mut v = [0u32; 18];
        v[0] = (1 << 6) | (1 << 8);
        (v[9], v[10], v[15], v[16]) = (10, 17, 4, 8);
        assert_eq!(snap_resize(&v, 225, 350), (224, 348));
        // never below the base
        assert_eq!(snap_resize(&v, 2, 3), (4, 8));
        // without PBaseSize, ICCCM's base is the minimum size
        let mut v = [0u32; 18];
        v[0] = (1 << 6) | (1 << 4);
        (v[5], v[6], v[9], v[10]) = (50, 30, 6, 13);
        assert_eq!(snap_resize(&v, 101, 100), (98, 95));
        // no hints: the configured size
        assert_eq!(snap_resize(&[], 333, 201), (333, 201));
        assert_eq!(snap_resize(&[0; 18], 333, 201), (333, 201));
    }

    #[test]
    fn a_resize_under_an_aspect_ratio_gives_the_size_gnomes_own_xwayland_gives() {
        use super::Dragged::{self, Corner, Height, Width};
        // measured on GNOME 50.1's own Xwayland (S = 1): real drags of a
        // corner or a side of a window `now` big, by the drag's distance
        type Row = ((i32, i32), Dragged, (i32, i32));
        let check = |name: &str, v: &[u32], now: (i32, i32), rows: &[Row]| {
            for &(by, dragged, r) in rows {
                let want = (now.0 + by.0, now.1 + by.1);
                let b = super::snap_resize(v, want, now, 1, dragged);
                assert_eq!(b, r, "{name}: {now:?} dragged by {by:?} ({dragged:?})");
            }
        };
        let ratio = |min: (u32, u32), max: (u32, u32)| {
            let mut v = [0u32; 18];
            v[0] = 1 << 7;
            (v[11], v[12], v[13], v[14]) = (min.0, min.1, max.0, max.1);
            v
        };
        let rows = [
            ((60, 10), Corner, (449, 253)),
            ((10, 60), Corner, (433, 243)),
            ((-60, 30), Corner, (367, 206)),
            ((-50, -50), Corner, (340, 191)),
            ((83, 0), Width, (483, 271)),
            ((-83, 0), Width, (317, 177)),
            ((0, 57), Height, (502, 282)),
            ((0, -57), Height, (298, 168)),
        ];
        check("16/9", &ratio((16, 9), (16, 9)), (400, 225), &rows);
        // what a real GTK 3 window writes for 16/9: numbers over 16384,
        // which are no sizes to be capped (capped, the ratio is 1/1)
        let gtk3 = ratio((65536, 36864), (65536, 36864));
        check("GTK 3's 16/9", &gtk3, (400, 225), &rows);
        let rows = [
            ((60, 10), Corner, (460, 270)),
            ((-60, 30), Corner, (356, 267)),
            ((83, 0), Width, (483, 272)),
            ((0, 57), Height, (422, 317)),
        ];
        check("4/3..16/9", &ratio((4, 3), (16, 9)), (400, 260), &rows);
        // 0/0 is no lower bound
        let rows = [
            ((60, 10), Corner, (449, 253)),
            ((-60, 30), Corner, (340, 255)),
            ((0, 57), Height, (400, 282)),
        ];
        check("0/0..16/9", &ratio((0, 0), (16, 9)), (400, 225), &rows);
        let mut grid = ratio((16, 9), (16, 9));
        grid[0] |= (1 << 6) | (1 << 8);
        (grid[9], grid[10]) = (10, 10);
        let rows = [
            ((60, 10), Corner, (440, 240)),
            ((-60, 30), Corner, (350, 200)),
            ((83, 0), Width, (470, 260)),
            ((0, 57), Height, (480, 270)),
        ];
        check("16/9 and a 10x10 grid", &grid, (390, 220), &rows);
        // (a ratio no window can have ends at the largest side X is asked for)
        let thin = ratio((1, 1000), (1, 1000));
        check(
            "1/1000",
            &thin,
            (400, 225),
            &[((83, 0), Width, (483, 16384))],
        );
        // computed with mutter's arithmetic, not measured: at S = 2 the same
        // as at 1 in logical pixels
        let twice = |(w, h)| (2 * w, 2 * h);
        for (want, dragged, r) in [
            ((460, 235), Corner, (449, 253)),
            ((483, 225), Width, (483, 271)),
            ((400, 282), Height, (502, 282)),
        ] {
            let b = super::snap_resize(&gtk3, twice(want), twice((400, 225)), 2, dragged);
            assert_eq!(b, twice(r), "S = 2: {want:?} ({dragged:?})");
        }
    }

    #[test]
    fn an_aspect_window_moves_both_dimensions_to_the_aspect_line() {
        // (a title bar height change is no drag)
        let constrain_aspect = |v: &[u32], w, h, sc| {
            super::constrain_aspect(v, (w, h), (w, h), sc, super::Dragged::Corner)
        };
        let hints = |min: (u32, u32), max: (u32, u32)| {
            let mut v = [0u32; 18];
            v[0] = 1 << 7;
            (v[11], v[12], v[13], v[14]) = (min.0, min.1, max.0, max.1);
            v
        };
        // measured on GNOME 50.1's own Xwayland, S = 1:
        // 16/9, mapped 400x225 under a 45 px title bar: 403x226 under a
        // 37 px one, both dimensions at the closest point of the ratio line
        let v = hints((16, 9), (16, 9));
        assert_eq!(constrain_aspect(&v, 400, 233, 1), Some((403, 226)));
        // the same size already on the line: kept (R at 24 pt: 400x225)
        assert_eq!(constrain_aspect(&v, 400, 225, 1), Some((400, 225)));
        // 4/3 .. 16/9 at its 400x300 minimum edge: 400x308 wanted
        let r = hints((4, 3), (16, 9));
        assert_eq!(constrain_aspect(&r, 400, 308, 1), Some((403, 302)));
        assert_eq!(constrain_aspect(&r, 400, 300, 1), Some((400, 300)));
        // 16/9 and a 10x10 grid: the point on the line leaves the grid, and
        // the grid snaps it back (R: 390x220 at 45 and at 37 px, from
        // 390x228 and 400x228 wanted; 400x220 from 400x238 and 400x230)
        let mut g = v;
        g[0] |= (1 << 6) | (1 << 8);
        (g[9], g[10], g[15], g[16]) = (10, 10, 0, 0);
        assert_eq!(constrain_aspect(&g, 390, 228, 1), Some((390, 220)));
        assert_eq!(constrain_aspect(&g, 400, 228, 1), Some((390, 220)));
        assert_eq!(constrain_aspect(&g, 400, 238, 1), Some((400, 220)));
        assert_eq!(constrain_aspect(&g, 400, 230, 1), Some((400, 220)));
        // computed with mutter's arithmetic, not measured:
        // GTK 3 writes a ratio over 65536: the same 16/9, not capped to 1/1
        let v = hints((65536, 36864), (65536, 36864));
        assert_eq!(constrain_aspect(&v, 400, 233, 1), Some((403, 226)));
        // where the point is a whole number, mutter's own form of the
        // formula says which side of it the cut falls
        let v = hints((5, 4), (5, 4));
        assert_eq!(constrain_aspect(&v, 216, 181, 1), Some((220, 175)));
        let v = hints((21, 9), (21, 9));
        assert_eq!(constrain_aspect(&v, 242, 112, 1), Some((244, 105)));
        // a minimum of 0/0 is no lower bound, the maximum still holds
        let v = hints((0, 0), (16, 9));
        assert_eq!(constrain_aspect(&v, 500, 233, 1), Some((479, 269)));
        // S = 2: whole logical pixels (403x226 logical)
        let v = hints((1920, 1080), (1920, 1080));
        assert_eq!(constrain_aspect(&v, 800, 466, 2), Some((806, 452)));
        // no aspect ratio: the plain path, the width of the window kept
        assert_eq!(constrain_aspect(&[0u32; 18], 400, 233, 1), None);
        assert_eq!(constrain_aspect(&[], 400, 233, 1), None);
        // both sides 0/0: no ratio
        let n = hints((0, 0), (0, 0));
        assert_eq!(constrain_aspect(&n, 400, 233, 1), None);
        // and an inconsistent one (min > max)
        let n = hints((2, 1), (1, 1));
        assert_eq!(constrain_aspect(&n, 400, 233, 1), None);
    }

    #[test]
    fn configure_states_are_read() {
        use super::{TopStates, toplevel_states};
        let b = |v: &[u32]| v.iter().flat_map(|x| x.to_ne_bytes()).collect::<Vec<u8>>();
        let t = |maximized, fullscreen, tiles, activated, resizing| TopStates {
            constrained: 0,
            maximized,
            fullscreen,
            tiles,
            activated,
            resizing,
            suspended: false,
        };
        // xdg_toplevel_state: 1 maximized, 2 fullscreen, 3 resizing,
        // 4 activated, 5..8 tiled, 9 suspended
        assert_eq!(toplevel_states(&b(&[4, 1])), t(true, false, 0, true, false));
        assert_eq!(toplevel_states(&b(&[2, 4])), t(false, true, 0, true, false));
        assert_eq!(
            toplevel_states(&b(&[5])),
            t(false, false, decor::TILE_LEFT, false, false)
        );
        assert_eq!(
            toplevel_states(&b(&[5, 8])),
            t(
                false,
                false,
                decor::TILE_LEFT | decor::TILE_BOTTOM,
                false,
                false
            )
        );
        assert_eq!(
            toplevel_states(&b(&[3, 9])),
            TopStates {
                resizing: true,
                suspended: true,
                ..TopStates::default()
            }
        );
        assert_eq!(toplevel_states(&b(&[])), t(false, false, 0, false, false));
        // the desktop's focus alone (an unfocused window has no 4)
        assert_eq!(toplevel_states(&b(&[4])), t(false, false, 0, true, false));
    }

    #[test]
    fn helpers_are_not_popups() {
        use super::helper_window;
        // GTK 3's drag-and-drop IPC window: 1x1 at -99,-99
        assert!(helper_window(-99, -99, 1, 1, (1600, 900)));
        // wholly off the screen
        assert!(helper_window(-200, 10, 100, 30, (1600, 900)));
        assert!(helper_window(1600, 10, 100, 30, (1600, 900)));
        // a normal menu is shown
        assert!(!helper_window(570, 32, 90, 356, (1600, 900)));
        // hanging off one edge is still shown
        assert!(!helper_window(-10, 10, 100, 30, (1600, 900)));
        // a 24x24 on-screen window passes this check: it is skipped later,
        // only if its _NET_WM_WINDOW_TYPE says it is a drag-and-drop icon
        assert!(!helper_window(100, 100, 24, 24, (1600, 900)));
    }

    #[test]
    fn smooth_scroll_becomes_clicks() {
        use super::scroll_steps;
        let mut rest = 0.0;
        assert_eq!(scroll_steps(&mut rest, 4.0), 0);
        assert_eq!(scroll_steps(&mut rest, 7.0), 1);
        assert!((rest - 1.0).abs() < 1e-9);
        assert_eq!(scroll_steps(&mut rest, -31.0), -3);
        assert_eq!(scroll_steps(&mut rest, 25.0), 2);
        assert!((rest - 5.0).abs() < 1e-9);
        // a direction change reverses the carried remainder first: nothing is
        // sent until the new direction reaches a whole step of its own
        let mut rest = 8.0;
        assert_eq!(scroll_steps(&mut rest, -8.0), 0);
        assert!((rest - 0.0).abs() < 1e-9);
        let mut rest = -15.0;
        assert_eq!(scroll_steps(&mut rest, 15.0), 0);
        assert_eq!(scroll_steps(&mut rest, 10.0), 1);
    }

    use super::*;

    #[test]
    fn or_role_classifies_override_redirect_toplevels_and_popups() {
        for kind in [
            "notification",
            "splash",
            "dock",
            "desktop",
            "toolbar",
            "utility",
            "normal",
            "dialog",
        ] {
            assert_eq!(
                or_role(kind, true),
                OrRole::Toplevel,
                "{kind} with a parent"
            );
            assert_eq!(
                or_role(kind, false),
                OrRole::Toplevel,
                "{kind} without a parent"
            );
        }
        for kind in [
            "untyped",
            "menu",
            "popup_menu",
            "dropdown_menu",
            "tooltip",
            "combo",
        ] {
            assert_eq!(or_role(kind, true), OrRole::Popup, "{kind} with a parent");
            assert_eq!(
                or_role(kind, false),
                OrRole::Toplevel,
                "{kind} without a parent"
            );
        }
    }

    #[test]
    fn add_master_length_counts_header_and_padding() {
        // "xwlbridge-reverse": 4 + 4 + 17 = 25 bytes, padded to 28
        assert_eq!(add_master_len(MASTER_NAME.len()), 7);
        assert_eq!(add_master_len(0), 2);
        assert_eq!(add_master_len(4), 3);
        assert_eq!(add_master_len(5), 4);
    }

    #[test]
    fn windows_are_moved_wholly_on_screen() {
        assert_eq!(fit(40, 320, 1280), 40);
        assert_eq!(fit(1200, 320, 1280), 960);
        assert_eq!(fit(-30, 320, 1280), 0);
        assert_eq!(fit(100, 2000, 1280), 0); // bigger than the screen: its origin at least
    }

    #[test]
    fn linux_buttons_map_to_x_buttons() {
        assert_eq!(x_button(0x110), Some(1));
        assert_eq!(x_button(0x111), Some(3));
        assert_eq!(x_button(0x112), Some(2));
        // BTN_SIDE.. in order from 8, as Xwayland's formula numbers them
        // (BTN_SIDE 8, BTN_EXTRA 9, BTN_FORWARD 10, BTN_BACK 11 ...)
        for (code, b) in (0x113..=0x20a).zip(8u16..=255) {
            assert_eq!(x_button(code), Some(b as u8), "code {code:#x}");
        }
        assert_eq!(x_button(0x118), Some(13)); // BTN_MOUSE + 8
        assert_eq!(x_button(0x11f), Some(20)); // BTN_MOUSE + 15
        assert_eq!(x_button(0x120), Some(21)); // BTN_JOYSTICK
        assert_eq!(x_button(0x20a), Some(255));
        assert_eq!(x_button(0x20b), None); // past 255
        assert_eq!(x_button(0x100), None); // below BTN_LEFT: no button
    }

    #[test]
    fn the_event_clock_is_the_servers_choice() {
        let res = |s: i64, ns: i64| {
            Some(libc::timespec {
                tv_sec: s as libc::time_t,
                tv_nsec: ns as libc::c_long,
            })
        };
        const COARSE: libc::clockid_t = libc::CLOCK_MONOTONIC_COARSE;
        const MONOTONIC: libc::clockid_t = libc::CLOCK_MONOTONIC;
        // Xvfb and Xvnc: os/utils.c's `tv_nsec / 1000 <= 1000`
        assert_eq!(event_clock(false, res(0, 1_000_000)), COARSE); // HZ=1000
        assert_eq!(event_clock(false, res(0, 1_000_999)), COARSE);
        assert_eq!(event_clock(false, res(0, 1_001_000)), MONOTONIC);
        assert_eq!(event_clock(false, res(0, 4_000_000)), MONOTONIC); // HZ=250
        assert_eq!(event_clock(false, None), MONOTONIC);
        // Xwayland forces CLOCK_MONOTONIC whatever the jiffy
        assert_eq!(event_clock(true, res(0, 1_000_000)), MONOTONIC);
        assert_eq!(event_clock(true, None), MONOTONIC);
    }

    #[test]
    fn buttons_above_the_reverse_pointer_count_are_dropped() {
        assert_eq!(injectable_button(0x115, 10), Some(10)); // BTN_FORWARD
        assert_eq!(injectable_button(0x116, 10), None); // BTN_BACK: 11
        assert_eq!(injectable_button(0x116, 12), Some(11));
        assert_eq!(injectable_button(0x11f, 20), Some(20)); // BTN_MOUSE + 15
        assert_eq!(injectable_button(0x11f, 19), None);
    }

    #[test]
    fn touch_emulation_first_point_drives_and_lift_releases() {
        let mut emulating = None;
        // the first point of a sequence on a shown window drives the pointer
        assert_eq!(
            touch_emulation_starts(&mut emulating, 1, 0, 0x2001),
            Some(0x2001)
        );
        assert_eq!(emulating, Some((0, 0x2001)));
        // its motion drives; another point's does not
        assert!(touch_motion_drives(emulating, 0));
        assert!(!touch_motion_drives(emulating, 1));
        // a second point down suppresses emulation (nothing new drives)
        assert_eq!(touch_emulation_starts(&mut emulating, 2, 1, 0x2001), None);
        assert_eq!(emulating, Some((0, 0x2001)));
        // another point's lift changes nothing; the emulating point's lift
        // releases button 1 and ends the emulation
        assert!(!touch_lift_ends(&mut emulating, 1));
        assert_eq!(emulating, Some((0, 0x2001)));
        assert!(touch_lift_ends(&mut emulating, 0));
        assert_eq!(emulating, None);
        // a new sequence starts from nothing
        assert_eq!(
            touch_emulation_starts(&mut emulating, 1, 7, 0x2002),
            Some(0x2002)
        );
        // cancel (or the seat losing touch) ends it
        assert!(touch_emulation_ends(&mut emulating));
        assert_eq!(emulating, None);
        assert!(!touch_emulation_ends(&mut emulating));
        // the cursor surface (window 0) never emulates
        assert_eq!(touch_emulation_starts(&mut emulating, 1, 0, 0), None);
        assert_eq!(emulating, None);
    }

    #[test]
    fn tool_buttons_map_to_mouse_buttons() {
        assert_eq!(tool_button(0x14b), Some(0x112)); // BTN_STYLUS -> middle
        assert_eq!(tool_button(0x14c), Some(0x111)); // BTN_STYLUS2 -> right
        assert_eq!(tool_button(0x149), Some(0x113)); // BTN_STYLUS3 -> side (8)
        assert_eq!(tool_button(0x110), None); // the tip is the Down event
        assert_eq!(tool_button(0x14d), None);
    }

    #[test]
    fn a_tool_frame_presses_in_order_without_repeats() {
        let mut buttons = Vec::new();
        // the tip and a stylus button go out in frame order
        assert_eq!(
            tool_frame_presses(&mut buttons, &[(0x110, true), (0x14b, true)]),
            [(0x110, true), (0x14b, true)]
        );
        assert_eq!(buttons, [0x110, 0x14b]);
        // a repeated press, and a lift of a button not held, are dropped
        assert_eq!(
            tool_frame_presses(&mut buttons, &[(0x110, true), (0x111, false)]),
            []
        );
        assert_eq!(buttons, [0x110, 0x14b]);
        // the lift of a held button goes out
        assert_eq!(
            tool_frame_presses(&mut buttons, &[(0x110, false)]),
            [(0x110, false)]
        );
        assert_eq!(buttons, [0x14b]);
        // so does its press again
        assert_eq!(
            tool_frame_presses(&mut buttons, &[(0x14b, false), (0x14b, true)]),
            [(0x14b, false), (0x14b, true)]
        );
        assert_eq!(buttons, [0x14b]);
    }

    #[test]
    fn a_tool_out_releases_all_and_keeps_the_mouse_pointer() {
        // proximity-out releases everything it holds, in press order, and
        // drops the pointer's window it drove
        assert_eq!(
            tool_out_releases(&[0x110, 0x14b, 0x111], false),
            (vec![0x110, 0x14b, 0x111], true)
        );
        // but the mouse's own pointer had entered a shown window: the
        // pointer's window stays (the buttons still go up)
        assert_eq!(tool_out_releases(&[0x110], true), (vec![0x110], false));
        assert_eq!(tool_out_releases(&[], false), (Vec::<u32>::new(), true));
    }

    #[test]
    fn a_scroll_gesture_is_forgotten_when_the_pointer_changes_window() {
        let mut rest = (3.0, -2.0);
        let mut source = Some(wl_pointer::AxisSource::Finger);
        let mut discrete_seen = true;
        scroll_forgets(&mut rest, &mut source, &mut discrete_seen);
        assert_eq!(rest, (0.0, 0.0));
        assert_eq!(source, None);
        assert!(!discrete_seen);
        // a fresh gesture starts from nothing
        let mut rest = (0.0, 0.0);
        assert_eq!(scroll_steps(&mut rest.1, 4.0), 0);
        assert!((rest.1 - 4.0).abs() < 1e-9);
        scroll_forgets(&mut rest, &mut source, &mut discrete_seen);
        assert_eq!(rest, (0.0, 0.0));
    }

    #[test]
    fn the_reverse_master_owns_only_its_devices() {
        let d = Devices {
            pointer: 8,
            keyboard: 9,
            buttons: 10,
        };
        assert!(d.owns(8) && d.owns(9));
        assert!(!d.owns(2) && !d.owns(3) && !d.owns(10));
    }

    #[test]
    fn oversized_windows_are_refused_without_overflow() {
        assert_eq!(frame_bytes(1280, 720), Some(1280 * 720 * 4));
        assert_eq!(frame_bytes(16384, 16384), None); // 2 x 1 GiB: over the cap (review F3)
        assert_eq!(frame_bytes(32767, 32767), None);
        assert_eq!(frame_bytes(0, 10), None);
        assert!(frame_bytes(8192, 8192).is_some()); // 2 x 256 MiB
    }

    #[test]
    fn popup_anchors_lie_in_the_parent() {
        // a menu below a 300x200 window's bottom edge
        assert_eq!(popup_anchor(10, 220, 300, 200), ((10, 199), (0, 21)));
        // a submenu left of it
        assert_eq!(popup_anchor(-50, 30, 300, 200), ((0, 30), (-50, 0)));
        assert_eq!(popup_anchor(40, 50, 300, 200), ((40, 50), (0, 0)));
    }

    /// A held self-drag compares the compositor's event times with when its
    /// moves were sent: both on CLOCK_MONOTONIC, in milliseconds.
    #[test]
    fn the_drags_clock_is_the_compositors() {
        let a = monotonic_ms().expect("CLOCK_MONOTONIC");
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = monotonic_ms().unwrap();
        let d = b.wrapping_sub(a);
        assert!((5..1000).contains(&d), "{a} -> {b}");
    }

    #[test]
    fn handover_suspends_only_the_held_windows_position_mirroring() {
        let w = 0x1001;
        assert!(mirror_position(None, w, &[1]));
        assert!(!mirror_position(Some(w), w, &[1]));
        assert!(!mirror_position(Some(w), w, &[1, 3]));
        assert!(mirror_position(Some(w), 0x1002, &[1]));
        // Even if the hand-over marker remains, release resumes mirroring.
        assert!(mirror_position(Some(w), w, &[]));
    }

    #[test]
    fn keyboard_enter_focuses_globally_active_clients_and_notifies_only_if_advertised() {
        let (mut left, mut on) = (true, None);
        on_keyboard_enter(&mut left, &mut on, 0x1001);
        assert_eq!(on, Some(0x1001));
        assert!(!x_focus_clears(left, on));
        let take = 42;
        // Wine may set input false and advertise WM_TAKE_FOCUS: do both.
        assert_eq!(focus_actions(false, &[7, take], take), (true, true));
        assert_eq!(focus_actions(true, &[take], take), (true, true));
        assert_eq!(focus_actions(true, &[7], take), (true, false));
        assert_eq!(focus_actions(true, &[], take), (true, false));
        // A No Input window must not steal focus from its typing target.
        assert_eq!(focus_actions(false, &[], take), (false, false));
    }

    #[test]
    fn a_popup_is_checked_where_its_positioner_puts_it() {
        // show_popup's positioner: anchor rect at (ax + fx - gx, ay + fy -
        // gy) of the parent's window geometry, which the compositor places
        // at (gx, gy) of its surface, plus the offset; popup_on checks
        // mutter's rule at popup_rel, so both must be the same point
        let origin = (100i32, 80i32);
        for scale in [1, 2, 3] {
            for (fx, fy) in [(0, 0), (6, 46), (12, 92)] {
                for at in [
                    (-300, -50),
                    (5, 7),
                    (99, 79),
                    (100, 80),
                    (1000, 2000),
                    (-1, 3),
                ] {
                    let (dx, dy) = (
                        (at.0 - origin.0).div_euclid(scale),
                        (at.1 - origin.1).div_euclid(scale),
                    );
                    let ((ax, ay), (ox, oy)) = popup_anchor(dx, dy, 200, 100);
                    for (gx, gy) in [(0, 0), (fx, fy)] {
                        let placed = ((ax + fx - gx) + ox + gx, (ay + fy - gy) + oy + gy);
                        assert_eq!(
                            popup_rel((fx, fy), origin, at, scale),
                            placed,
                            "scale {scale}, content at {fx},{fy}, popup at {at:?}"
                        );
                    }
                }
            }
        }
        // a nonsensical scale is 1, as everywhere else
        assert_eq!(popup_rel((6, 46), (0, 0), (10, 10), 0), (16, 56));
    }

    #[test]
    fn popup_anchor_uses_current_shown_origin_including_border() {
        // Maximising moved the parent from its old floating position to 0,0.
        // TranslateCoordinates returns the client origin, inside its border.
        let origin = shown_origin((2, 2), 2);
        assert_eq!(origin, (0, 0));
        let popup = (120, 48);
        let offset = (popup.0 - origin.0, popup.1 - origin.1);
        assert_eq!(
            popup_anchor(offset.0, offset.1, 1920, 1080),
            ((120, 48), (0, 0))
        );
        assert_eq!(popup_position(origin, offset), popup);
        // A bordered floating parent and a nested popup use the same rule.
        assert_eq!(shown_origin((103, 203), 3), (100, 200));
        assert_eq!(shown_origin((-8, 32), 2), (-10, 30));
    }

    #[test]
    fn popup_follows_compositor_slide_in_parent_coordinates() {
        let origin = shown_origin((102, 202), 2);
        let requested = (700, 500);
        let adjusted = (650, 450);
        assert_eq!(popup_position(origin, requested), (800, 700));
        assert_eq!(popup_position(origin, adjusted), (750, 650));
        // A submenu follows its already adjusted parent's shown origin.
        assert_eq!(popup_position((750, 650), (-100, 24)), (650, 674));
    }

    #[test]
    fn cursor_blankness() {
        assert!(blank_cursor(&[0, 0x00ff_ffff]));
        assert!(!blank_cursor(&[0, 0xff00_0000]));
    }

    #[test]
    fn a_dead_reverse_connection_is_forgotten() {
        CONNECTION_BASE.store(0x600000, Ordering::Relaxed);
        assert!(is_reverse_client(0x600000));
        forget_client(0x800000);
        assert!(is_reverse_client(0x600000));
        forget_client(0x600000);
        assert!(!is_reverse_client(0x600000));
        assert!(!is_reverse_client(0));
    }

    #[test]
    fn x_focus_clears_only_after_a_leave_with_no_enter() {
        let (mut left, mut on) = (false, None);
        // a leave without any enter before it keeps nothing to clear
        assert!(!x_focus_clears(false, None));
        // enter: the keyboard is on one of our windows
        on_keyboard_enter(&mut left, &mut on, 0x1001);
        assert_eq!(on, Some(0x1001));
        assert!(!left);
        assert!(!x_focus_clears(left, on));
        // leave marks the pending clear
        on_keyboard_leave(&mut left, &mut on);
        assert!(on.is_none());
        assert!(x_focus_clears(left, on));
        // a leave followed by an enter in the same batch withdraws the clear
        on_keyboard_enter(&mut left, &mut on, 0x1002);
        assert!(!left);
        assert!(!x_focus_clears(left, on));
        // a leave with no later enter clears the X focus
        on_keyboard_leave(&mut left, &mut on);
        assert!(x_focus_clears(left, on));
    }

    #[test]
    fn relative_mode_needs_a_confining_grab_and_no_lock() {
        // a client's confining grab + hidden cursor + no lock: relative
        // delivery
        assert!(relative_mode_due(true, true, true));
        // already locked: no new lock
        assert!(!relative_mode_due(false, true, true));
        // cursor visible: absolute motion
        assert!(!relative_mode_due(true, false, true));
        // no confining grab: a grab without confine-to (GTK 4's XI2 grabs,
        // which RECORD never sees confine) or none at all: absolute motion
        assert!(!relative_mode_due(true, true, false));
    }

    #[test]
    fn a_lock_ends_when_the_cursor_shows_or_its_confining_grab_does() {
        // the cursor is visible again: absolute motion resumes, however the
        // lock was taken
        assert!(relative_mode_ends(true, false, true, true));
        assert!(relative_mode_ends(true, false, false, false));
        // still blank: a grab-triggered lock ends with the grab
        assert!(!relative_mode_ends(true, true, true, true));
        assert!(relative_mode_ends(true, true, true, false));
        // a warp-triggered lock ends only when the cursor shows, grab or
        // no grab
        assert!(!relative_mode_ends(true, true, false, false));
        assert!(!relative_mode_ends(true, true, false, true));
        // not locked: nothing to end
        assert!(!relative_mode_ends(false, true, true, false));
        assert!(!relative_mode_ends(false, false, false, false));
    }

    #[test]
    fn present_surface_point_is_the_inverse_of_present_game_point() {
        // the letterboxed emulated mode: X root in, surface-local out, within
        // one X pixel at S = 1 and S = 2, for several monitor sizes
        let origin = (100, 50);
        let game = (1280, 720);
        for scale in [1.0f64, 2.0] {
            for monitor in [(1920, 1080), (1600, 1000), (1920, 1000)] {
                let (dw, dh) = letterbox(game, monitor);
                let offset = ((monitor.0 - dw) / 2, (monitor.1 - dh) / 2);
                for surface in [
                    (
                        f64::from(offset.0) / scale + 0.5,
                        f64::from(offset.1) / scale + 0.5,
                    ),
                    (
                        f64::from(offset.0 + dw / 2) / scale,
                        f64::from(offset.1 + dh / 2) / scale,
                    ),
                    (
                        f64::from(offset.0 + dw) / scale - 0.5,
                        f64::from(offset.1 + dh) / scale - 0.5,
                    ),
                ] {
                    let p = present_game_point(surface, origin, game, (dw, dh), offset, scale);
                    let back = present_surface_point(
                        p.0 * scale,
                        p.1 * scale,
                        origin,
                        game,
                        (dw, dh),
                        offset,
                        scale,
                    );
                    assert!(
                        (back.0 - surface.0).abs() * scale < 1.0
                            && (back.1 - surface.1).abs() * scale < 1.0,
                        "S {scale}, monitor {monitor:?}: {surface:?} -> {back:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_emulation_state_machine_matches_xwayland() {
        // absolute motion only without an emulation
        assert!(!emulation_suppresses_absolute(Emulation::None));
        assert!(emulation_suppresses_absolute(Emulation::Pending));
        assert!(emulation_suppresses_absolute(Emulation::Active));
        // relative deltas apply from the moment the lock is asked for
        assert!(!emulation_applies_relative(Emulation::None));
        assert!(emulation_applies_relative(Emulation::Pending));
        assert!(emulation_applies_relative(Emulation::Active));
        // the pending bound, and the fallback back to absolute motion
        assert!(!pending_lock_timed_out(false, PENDING_LOCK_TIMEOUT));
        assert!(!pending_lock_timed_out(
            true,
            PENDING_LOCK_TIMEOUT - Duration::from_millis(1)
        ));
        assert!(pending_lock_timed_out(true, PENDING_LOCK_TIMEOUT));
    }

    #[test]
    fn the_lock_bounds_rule_ends_only_outside_and_unconfined() {
        // inside: keep
        assert!(!lock_bounds_end(false, false, false));
        assert!(!lock_bounds_end(false, false, true));
        // outside with no confining grab: end
        assert!(lock_bounds_end(true, false, false));
        // outside but a client confines the pointer: keep
        assert!(!lock_bounds_end(true, false, true));
        // a lock taken for a confining grab keeps its own end rule
        assert!(!lock_bounds_end(true, true, false));
    }

    #[test]
    fn p2_a_window_that_fits_stays_where_it_is() {
        assert_eq!(p2_axis(100, 400, 1280), None);
        assert_eq!(p2_axis(0, 1280, 1280), None);
        assert_eq!(p2_axis(880, 400, 1280), None);
        assert_eq!(p2_axis(31, 1, 1280), None);
        assert_eq!(p2_fit((10, 10), (400, 400), (1280, 720)), None);
    }

    #[test]
    fn p2_a_window_past_the_edge_comes_back_the_least() {
        // past the right and bottom edges
        assert_eq!(p2_axis(1287, 400, 1280), Some(880));
        assert_eq!(p2_axis(214, 1280, 1280), Some(0));
        assert_eq!(p2_axis(-30, 400, 1280), Some(0));
        // a side longer than the screen keeps its origin (up to the screen's)
        assert_eq!(p2_axis(100, 2000, 1280), Some(0));
        assert_eq!(p2_axis(-100, 2000, 1280), Some(-100));
        // one axis at a time: a window too tall still moves back in x
        assert_eq!(p2_fit((900, 30), (400, 2000), (1280, 720)), Some((880, 0)));
        // and both, when both are out
        assert_eq!(p2_fit((900, 400), (400, 700), (1280, 720)), Some((880, 20)));
        assert_eq!(p2_fit((0, 0), (400, 400), (1280, 720)), None);
    }

    #[test]
    fn p2_fit_windows_moves_what_the_screen_leaves_out() {
        // (window, position, size): one fits, one hangs over the right and
        // bottom edges, one is taller than the screen
        let frames = [
            (1, (0, 0), (100, 100)),
            (2, (1000, 400), (400, 400)),
            (3, (0, 0), (1280, 800)),
        ];
        assert_eq!(
            off_screen(&frames, (1280, 720)),
            vec![(2, 880, 320), (3, 0, 0)]
        );
        // a shrunk screen: the rest of the window that fits moves in
        // (the one taller than the screen keeps its origin)
        assert_eq!(off_screen(&frames[..2], (1024, 768)), vec![(2, 624, 368)]);
    }

    #[test]
    fn p1_panels_toolbars_dialogs_and_menus_belong_to_a_main_window() {
        let t = |v: &[u32], modal| p1_groups(v, &[8, 9, 10, 11], modal);
        assert!(t(&[8], false));
        assert!(t(&[9], false));
        assert!(t(&[10], false));
        assert!(t(&[11], false));
        // modal, whatever its type
        assert!(t(&[], true));
        assert!(t(&[1], true));
        // a main window, or one with no type at all, belongs to none
        assert!(!t(&[1], false));
        assert!(!t(&[], false));
        // any of its types, not just the first
        assert!(!t(&[1, 2, 3], false));
        assert!(t(&[1, 10], false));
    }

    #[test]
    fn p1_the_window_with_the_input_is_the_main_one() {
        // (window, painted, input, area)
        assert_eq!(p1_main(&[]), None);
        // the largest, when nothing has the input
        assert_eq!(
            p1_main(&[(3, true, false, 100), (4, true, false, 900)]),
            Some(4)
        );
        // the one with the input, however small
        assert_eq!(
            p1_main(&[(3, true, false, 900), (4, true, true, 100)]),
            Some(4)
        );
        // ties: the lowest id, whatever the order
        assert_eq!(
            p1_main(&[(9, true, false, 100), (7, true, false, 100)]),
            Some(7)
        );
    }

    #[test]
    fn the_x_screens_fit_and_p2_are_one_rule() {
        // `fit` (a window shown, which also centres a side longer than the
        // screen) and p2_axis (a window that moved or grew: back on the
        // screen by the least that does it) agree on every side that fits:
        // what fits stays, and what does not goes to the same edge
        for at in [-50i32, -1, 0, 31, 639, 640, 700, 1279, 1280, 2000] {
            for len in [1u16, 100, 720, 1280] {
                let fitted = i32::from(fit(at as i16, len, 1280));
                // a window wholly on the screen stays there
                assert_eq!(fitted == at, at >= 0 && at + i32::from(len) <= 1280);
                match p2_axis(at, i32::from(len), 1280) {
                    None => assert_eq!(fitted, at, "x={at} w={len} fits"),
                    Some(x) => assert_eq!(x, fitted, "x={at} w={len}"),
                }
            }
            // wider than the screen: out of the right edge, or the left one
            for len in [1281u16, 2000] {
                let left = 1280 - i32::from(len);
                let back = if at < 0 {
                    at.max(left)
                } else {
                    at.min(0).max(left)
                };
                assert_eq!(p2_axis(at, len.into(), 1280), Some(back));
            }
        }
    }

    #[test]
    fn a_focused_transient_gives_the_keyboard_back_to_its_parent() {
        let (parent, child) = (0x1a00003, 0x1a00006);
        // the leave and the unmap both happened: a Wine tooltip over a dialog
        assert_eq!(
            focus_after_close(child, Some((child, Instant::now())), None, Some(parent)),
            Some(parent)
        );
        // the keyboard is still on the window that is going away
        assert_eq!(
            focus_after_close(child, None, Some(child), Some(parent)),
            Some(parent)
        );
    }

    #[test]
    fn only_the_transient_that_had_the_keyboard_reverts_it() {
        let (parent, child, other) = (0x1a00003, 0x1a00006, 0x1a00007);
        let recent = Instant::now();
        // the keyboard went to another of our windows
        assert_eq!(
            focus_after_close(child, Some((child, recent)), Some(other), Some(parent)),
            None
        );
        // a different window went away
        assert_eq!(
            focus_after_close(child, Some((other, recent)), None, Some(parent)),
            None
        );
        // the user moved away long before the window went
        assert_eq!(
            focus_after_close(
                child,
                Some((child, recent - Duration::from_secs(1))),
                None,
                Some(parent)
            ),
            None
        );
        // nothing to go back to (not a transient, or the window itself)
        assert_eq!(
            focus_after_close(child, Some((child, recent)), None, None),
            None
        );
        assert_eq!(
            focus_after_close(child, Some((child, recent)), None, Some(child)),
            None
        );
        assert_eq!(focus_after_close(child, None, None, Some(parent)), None);
    }

    #[test]
    fn p1_only_a_painted_window_is_a_main_window() {
        // the largest painted one wins
        assert_eq!(
            p1_main(&[(0x20, false, false, 50), (0x10, true, false, 500)]),
            Some(0x10)
        );
        // none painted (an application starting): the largest of them
        assert_eq!(
            p1_main(&[(0x20, false, false, 500), (0x10, false, false, 50)]),
            Some(0x20)
        );
    }
    #[test]
    fn of_a_batch_only_each_windows_newest_size_decides_and_every_configure_keeps_its_states() {
        let c = |window, size: (i32, i32), maximized, asks| Configured {
            window,
            size,
            states: TopStates {
                maximized,
                ..TopStates::default()
            },
            before: false,
            asks,
            dragged: Dragged::Corner,
        };
        // S3's case and X13's: a maximise and the restore right after it in
        // one batch, between another window's configure: only the restore
        // resizes X (the maximise keeps its state's size, configure_size)
        let batch = [
            c(1, (1280, 688), true, true),
            c(2, (300, 200), false, true),
            c(1, (400, 300), false, true),
        ];
        assert_eq!(decides_size(&batch, 9), vec![false, true, true]);
        // a restore, then the focus change's copy of it (X13 round 3): the
        // copy asks for nothing, so the restore still decides
        let batch = [
            c(1, (400, 300), false, true),
            c(1, (400, 300), false, false),
        ];
        assert_eq!(decides_size(&batch, 9), vec![true, true]);
        // an echo before a request: the request decides; the echo, followed by
        // a size asked for, does not (not even a first restore's own size)
        let batch = [
            c(1, (640, 420), false, false),
            c(1, (1280, 688), true, true),
        ];
        assert_eq!(decides_size(&batch, 9), vec![false, true]);
        // at-map maximise and fullscreen answered together (S3): the
        // fullscreen decides, the maximise's size is still kept for its state
        let batch = [c(1, (1280, 688), true, true), c(1, (1280, 720), true, true)];
        assert_eq!(decides_size(&batch, 9), vec![false, true]);
        // -showscreen's root takes no part, and does not count for others
        let batch = [c(9, (0, 0), false, true), c(1, (400, 300), false, true)];
        assert_eq!(decides_size(&batch, 9), vec![false, true]);
        assert_eq!(decides_size(&[], 9), Vec::<bool>::new());
    }
    #[test]
    fn only_a_windows_newest_configure_of_a_dispatch_counts() {
        // a maximise and its restore within a frame, between another
        // window's configure: X goes straight to the restored size
        let r = [(1, 1280, 688), (2, 300, 200), (1, 400, 300)];
        assert!(superseded(&r, 0), "the maximise: a newer one follows");
        assert!(!superseded(&r, 1));
        assert!(!superseded(&r, 2), "the restore counts");
        assert!(!superseded(&r, 3), "out of range");
        assert!(!superseded(&[], 0));
    }
    #[test]
    fn header_hit_testing_uses_logical_content_at_1x_and_2x() {
        let m = decor::Metrics::theme(true, false);
        let frame = decor::FrameGeom::ADWAITA;
        // the 2x repro's xterm: 378x318 X content is 189x159 logical, so the
        // header is 189 logical wide (the content's width) and the surface
        // 213x229 logical (V5m: 12 px margins on all four sides), not 426x...
        for scale in [1u32, 2] {
            let s = scale as i32;
            let content = content_logical(189 * s, 159 * s, scale);
            assert_eq!(content, (189, 159), "S = {scale}");
            assert_eq!(
                frame.surface_size(content),
                (213, 12 + decor::HEADER_HEIGHT as u16 + 159 + 12),
                "S = {scale}"
            );
            // V5m: the window geometry (the visible frame) starts at the left
            // and top margins, logical at both S (the X-pixel margins / S)
            let x = (189 * s as u16, 159 * s as u16);
            assert_eq!(
                frame_geometry(frame, x, true, scale),
                (12, 12, 189, 159 + decor::HEADER_HEIGHT),
                "S = {scale}"
            );
            let header_w = f64::from(content.0);
            let (hx, hy) = frame.frame_origin();
            let hh = f64::from(frame.header);
            // every button's centre hits that button, and the title band
            // outside the button group is the title; the header's own point
            // is the surface point less the frame origin
            for layout in [
                decor::Layout::parse(":minimize,maximize,close"),
                decor::Layout::parse("minimize,maximize,close:"),
            ] {
                let rects = decor::button_rects(&m, header_w, frame.header, &layout);
                assert_eq!(rects.len(), 3);
                for &(b, x, y, w, h) in &rects {
                    let p = (x + w / 2.0, y + h / 2.0);
                    assert_eq!(
                        decor::hit_button(&m, header_w, frame.header, &layout, p),
                        Some(b)
                    );
                    let sp = (p.0 + f64::from(hx), p.1 + f64::from(hy));
                    assert!(
                        matches!(frame.hit(sp, content), decor::Hit::Title),
                        "S = {scale}"
                    );
                }
                // a point on the free side of the header: title, not a
                // button
                let p = if layout.left.is_empty() {
                    (10.0, hh / 2.0)
                } else {
                    (header_w - 10.0, hh / 2.0)
                };
                assert_eq!(
                    decor::hit_button(&m, header_w, frame.header, &layout, p),
                    None
                );
                let sp = (p.0 + f64::from(hx), p.1 + f64::from(hy));
                assert!(matches!(frame.hit(sp, content), decor::Hit::Title));
                // and the rows above the header are the north zone (V5m)
                let above = (f64::from(hx) + header_w / 2.0, f64::from(hy) - 3.5);
                assert_eq!(
                    frame.hit(above, content),
                    decor::Hit::Edge(decor::Edge::North)
                );
            }
        }
        // the old bug: the X content size (378) was used as the logical
        // surface width, putting the right-hand close button at 178 (not 372)
        let title = (178.5, 23.0);
        let right = decor::Layout::parse(":minimize,maximize,close");
        assert_eq!(
            decor::hit_button(&m, 201.0, frame.header, &right, title),
            Some(decor::Button::Close)
        );
        assert_eq!(
            decor::hit_button(&m, 390.0, frame.header, &right, title),
            None
        );
    }

    #[test]
    fn frame_geometry_and_configure_sizes_convert_once_at_1x_and_2x() {
        let frame = decor::FrameGeom::ADWAITA;
        // a client 300x200 content: its window geometry (configure size) is
        // 300x237 (content + the 37 px header), S = 1 -> 300x237 X, S = 2 ->
        // 600x474 X
        for (scale, content_x, window_x_px, logical) in [
            (1u32, (300u16, 200u16), (300u16, 237u16), (300, 237)),
            (2, (600, 400), (600, 474), (300, 237)),
        ] {
            // the visible frame the xdg window geometry / configure carries
            assert_eq!(frame_x(frame, scale).window_size(content_x), window_x_px);
            assert_eq!(
                logical_x(i32::from(window_x_px.0), i32::from(window_x_px.1), scale),
                logical
            );
            // the configure -> X content conversion subtracts the header in X
            // pixels (the logical header would give 300x400 at 2x, and a
            // surface-box conversion would subtract the bottom margin too)
            assert_eq!(
                configure_content(
                    frame,
                    i32::from(window_x_px.0),
                    i32::from(window_x_px.1),
                    scale
                ),
                (i32::from(content_x.0), i32::from(content_x.1))
            );
            // and configure_size subtracts the X border once, through
            // winsync::inner_size
            let (cw, ch) = configure_content(
                frame,
                i32::from(window_x_px.0),
                i32::from(window_x_px.1),
                scale,
            );
            assert_eq!(
                winsync::inner_size(cw, ch, 2),
                (
                    u32::from(content_x.0).saturating_sub(4),
                    u32::from(content_x.1).saturating_sub(4)
                ),
                "UX-27: the X window is exactly W x (H - header), border once"
            );
        }
        // unframed: no conversion
        assert_eq!(
            configure_content(decor::FrameGeom::NONE, 312, 252, 2),
            (312, 252)
        );
    }

    #[test]
    fn the_emulated_mode_maps_logical_points_to_game_pixels_at_1x_and_2x() {
        // 1024x768 game, 1920x1200 monitor, letterbox 1600x1200 in X pixels
        let game = (1024, 768);
        let monitor = (1920, 1200);
        let dest = letterbox(game, monitor);
        assert_eq!(dest, (1600, 1200));
        let offset = ((monitor.0 - dest.0) / 2, (monitor.1 - dest.1) / 2);
        assert_eq!(offset, (160, 0));
        let at = |s: f64| {
            let p = present_game_point((s, 156.25), (0, 0), game, dest, offset, 2.0);
            selfdrag::root_position(p, (3840, 1200), 2.0)
        };
        // desktop logical 236.25 (physical 472.5) -> game pixel 200
        assert_eq!(at(236.25), (200, 200));
        // the letterbox edge and the far corner
        assert_eq!(at(80.0), (0, 200));
        assert_eq!(at(880.0), (1024, 200)); // game pixel 1024 (the far edge)
        // 1x: the same point is logical 472.5 -> game pixel 200
        let p = present_game_point((472.5, 312.5), (0, 0), game, dest, offset, 1.0);
        assert_eq!(selfdrag::root_position(p, (3840, 1200), 1.0), (200, 200));
        // a fullscreen game on the second monitor adds its X origin once
        let p = present_game_point((236.25, 156.25), (1920, 0), game, dest, offset, 2.0);
        assert_eq!(selfdrag::root_position(p, (3840, 1200), 2.0), (2120, 200));
    }

    #[test]
    fn a_gtk_window_menu_point_is_surface_local_at_1x_and_2x() {
        // a CSD window at X 40,60 gets the menu where the pointer is (X root)
        assert_eq!(
            menu_surface_point((40, 60), (0, 0), (140, 120), 1),
            (100.0, 60.0)
        );
        // at S = 2 the same logical point is twice as far in X root
        assert_eq!(
            menu_surface_point((80, 120), (0, 0), (280, 320), 2),
            (100.0, 100.0)
        );
        // a bridge-drawn frame shifts the content into the surface
        let frame = decor::FrameGeom::ADWAITA;
        let (ox, oy) = frame.content_origin();
        assert!(ox > 0 && oy > 0);
        assert_eq!(
            menu_surface_point((40, 60), (ox, oy), (140, 120), 1),
            (100.0 + f64::from(ox), 60.0 + f64::from(oy))
        );
    }

    #[test]
    fn a_csd_shadow_margin_is_a_resize_border_at_1x_and_2x() {
        // GTK 4's measured extents and a 300x200 content
        let ext = [14, 14, 12, 17];
        // inside the content: no border
        assert_eq!(csd_edge_at((150.0, 100.0), (300, 200), ext, 1), None);
        assert_eq!(csd_edge_at((150.0, 100.0), (600, 400), ext, 2), None);
        // the shadow bands, at S = 1
        assert_eq!(
            csd_edge_at((5.0, 100.0), (300, 200), ext, 1),
            Some(decor::Edge::West)
        );
        assert_eq!(
            csd_edge_at((295.0, 100.0), (300, 200), ext, 1),
            Some(decor::Edge::East)
        );
        assert_eq!(
            csd_edge_at((150.0, 5.0), (300, 200), ext, 1),
            Some(decor::Edge::North)
        );
        assert_eq!(
            csd_edge_at((150.0, 195.0), (300, 200), ext, 1),
            Some(decor::Edge::South)
        );
        assert_eq!(
            csd_edge_at((5.0, 5.0), (300, 200), ext, 1),
            Some(decor::Edge::NorthWest)
        );
        assert_eq!(
            csd_edge_at((295.0, 195.0), (300, 200), ext, 1),
            Some(decor::Edge::SouthEast)
        );
        // S = 2: the pointer is logical, the extents/content are X pixels, so
        // the same logical margins are half as wide (297,197 -> 594,394 X)
        assert_eq!(
            csd_edge_at((297.0, 197.0), (600, 400), ext, 2),
            Some(decor::Edge::SouthEast)
        );
        // 292,190 -> 584,380 X: inside the 586/383 X content edges
        assert_eq!(csd_edge_at((292.0, 190.0), (600, 400), ext, 2), None);
        // no extents: not a CSD border
        assert_eq!(csd_edge_at((1.0, 1.0), (300, 200), [0, 0, 0, 0], 1), None);
    }

    /// Every string the reverse thread sends fits its request, whatever the
    /// X client set: the shown windows' connection stays alive.
    #[test]
    fn every_string_of_a_shown_window_fits_its_request() {
        use crate::util::wire::{self, MAX_MESSAGE, testkit::Wire};
        let mut w = Wire::new();
        let (toplevel, tags) = w.ids();
        // a 4096-byte Latin-1 WM_NAME, as read_title makes it: decoded to
        // 8192 bytes of UTF-8 in full, which mutter's rule keeps whole; the
        // sender cuts it to what one request carries
        let title = text::mutter_title(&text::decode_wm_name(b"STRING", &[0xe9; 4096]));
        send_title(&w.toplevel, &title);
        // and a title whose own cut keeps it whole too
        send_title(&w.toplevel, &"\u{e9}".repeat(4096));
        // a NUL panicked this thread
        send_title(&w.toplevel, "first\0second");
        // WM_CLASS is read up to 1024 bytes, and every invalid byte is 3 in
        // UTF-8; and anything longer
        send_app_id(&w.toplevel, &"\u{fffd}".repeat(1024));
        send_app_id(&w.toplevel, &"x".repeat(10_000));
        assert!(send_tag(
            &w.tags,
            &w.toplevel,
            &winsync::tag(u32::MAX, u32::MAX, u32::MAX)
        ));
        // -showscreen's own
        send_title(&w.toplevel, &screen_title(u32::MAX));
        send_app_id(&w.toplevel, SCREEN_APP_ID);
        let pad = |len: usize| 8 + 4 + (len + 1).div_ceil(4) * 4;
        let tag_len = winsync::tag(u32::MAX, u32::MAX, u32::MAX).len();
        assert_eq!(tag_len, 42, "the longest tag, show included");
        assert_eq!(pad(4082), MAX_MESSAGE);
        assert_eq!(
            w.sent(),
            vec![
                (toplevel, 2, pad(4082)), // 2041 'é': cut to 4083 bytes
                (toplevel, 2, pad(4082)), // cut to 4083 bytes by the sender
                (toplevel, 2, pad(5)),    // "first"
                (toplevel, 3, pad(3072)),
                (toplevel, 3, pad(wire::SET_APP_ID)),
                (tags, 1, 4 + pad(tag_len)),
                (toplevel, 2, pad(screen_title(u32::MAX).len())),
                (toplevel, 3, pad(SCREEN_APP_ID.len())),
            ]
        );
        // a tag that cannot go whole does not go at all
        assert!(!send_tag(
            &w.tags,
            &w.toplevel,
            &"g".repeat(wire::SET_TOPLEVEL_TAG + 1)
        ));
        assert!(!send_tag(&w.tags, &w.toplevel, "xwlbridge:1:0x1\0"));
        assert_eq!(w.sent(), vec![]);
    }

    /// The X server gives a new client the slot (resource base) of a client that has gone, so the reverse thread
    /// adopts at every top-level's CreateNotify (`adopt_at_create`), not once per base: a client in a departed
    /// client's slot, like any other, has the reverse keyboard as its XkbUseCoreKbd from its first top-level on,
    /// before its window maps (GDK reads its keymap and lock state then, and keeps that keyboard), not the core
    /// keyboard, whose keymap is the active layout alone.
    #[test]
    fn a_new_client_in_a_departed_clients_slot_is_adopted_at_its_first_top_level() {
        use x11rb::protocol::xkb::{self, ConnectionExt as _};
        use x11rb::protocol::xproto::{
            ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask, WindowClass,
        };
        let Some(xvfb) = crate::xvfb::tests::TestXvfb::start() else {
            eprintln!("skipped: no Xvfb");
            return;
        };
        let agent = xvfb.connect();
        agent
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let devs = create_master(&agent).unwrap();
        // the reverse thread's connection, which hears top-levels come
        let reverse = xvfb.connect();
        reverse
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let root = reverse.setup().roots[0].root;
        reverse
            .change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
            )
            .unwrap()
            .check()
            .unwrap();
        let top_level = |c: &RustConnection| {
            let w = c.generate_id().unwrap();
            c.create_window(
                0,
                w,
                root,
                0,
                0,
                10,
                10,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
            c.flush().unwrap();
            w
        };
        // the reverse thread at the next top-level's CreateNotify (then a round trip: the X server has it)
        let adopt_next = || loop {
            if let Event::CreateNotify(e) = reverse.wait_for_event().unwrap()
                && e.parent == root
                && !e.override_redirect
            {
                adopt_at_create(&reverse, e.window, devs.pointer).unwrap();
                reverse.get_input_focus().unwrap().reply().unwrap();
                return e.window;
            }
        };
        let core_keyboard = |c: &RustConnection| {
            assert!(
                c.xkb_use_extension(1, 0)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .supported
            );
            let id = c.xkb_get_state(xkb::ID::USE_CORE_KBD.into()).unwrap();
            u16::from(id.reply().unwrap().device_id)
        };
        // a client with a window comes, is adopted, and goes (its window with it)
        let first = xvfb.connect();
        let base = first.setup().resource_id_base;
        let w = top_level(&first);
        assert_eq!(adopt_next(), w);
        assert_eq!(core_keyboard(&first), devs.keyboard);
        drop(first);
        loop {
            if let Event::DestroyNotify(e) = reverse.wait_for_event().unwrap()
                && e.window == w
            {
                break;
            }
        }
        // the next client gets its slot, and its first top-level the reverse keyboard
        let second = xvfb.connect();
        assert_eq!(
            second.setup().resource_id_base,
            base,
            "a departed client's slot"
        );
        let w = top_level(&second);
        assert_eq!(adopt_next(), w);
        assert_eq!(core_keyboard(&second), devs.keyboard);
        // (a client with no window is on the core keyboard)
        let plain = xvfb.connect();
        assert_ne!(core_keyboard(&plain), devs.keyboard);
    }

    /// A shown window's parent surface on a client connection whose other
    /// end is read back by the test (no compositor): its xdg_surface,
    /// viewport, role and shm buffers of the sizes asked for.
    struct ParentWire {
        conn: WlConnection,
        server: std::os::unix::net::UnixStream,
        _queue: EventQueue<WireClient>,
        surface: wl_surface::WlSurface,
        xdg: xdg_surface::XdgSurface,
        viewport: wp_viewport::WpViewport,
        /// A `-showwindows` toplevel, or the `-showscreen` window (which
        /// keeps the viewport in its role, as `show_screen` makes it)
        role: Role,
        _pool: wl_shm_pool::WlShmPool,
        _fd: OwnedFd,
        buffers: Vec<(wl_buffer::WlBuffer, (i32, i32))>,
    }

    struct WireClient;
    wayland_client::delegate_noop!(WireClient: ignore wayland_client::protocol::wl_registry::WlRegistry);
    wayland_client::delegate_noop!(WireClient: ignore wl_compositor::WlCompositor);
    wayland_client::delegate_noop!(WireClient: ignore wl_surface::WlSurface);
    wayland_client::delegate_noop!(WireClient: ignore wl_region::WlRegion);
    wayland_client::delegate_noop!(WireClient: ignore xdg_wm_base::XdgWmBase);
    wayland_client::delegate_noop!(WireClient: ignore xdg_surface::XdgSurface);
    wayland_client::delegate_noop!(WireClient: ignore xdg_toplevel::XdgToplevel);
    wayland_client::delegate_noop!(WireClient: ignore wp_viewporter::WpViewporter);
    wayland_client::delegate_noop!(WireClient: ignore wp_viewport::WpViewport);
    wayland_client::delegate_noop!(WireClient: ignore wl_shm::WlShm);
    wayland_client::delegate_noop!(WireClient: ignore wl_shm_pool::WlShmPool);
    wayland_client::delegate_noop!(WireClient: ignore wl_buffer::WlBuffer);

    /// One request as the compositor reads it: (sender id, opcode, args as
    /// 32-bit words).
    type Req = (u32, u16, Vec<i32>);

    impl ParentWire {
        /// A toplevel with one buffer of each X-pixel size in `sizes`.
        fn new(sizes: &[(i32, i32)]) -> ParentWire {
            ParentWire::with_role(sizes, false)
        }

        /// The `-showscreen` window, with one buffer of each size in `sizes`.
        fn screen(sizes: &[(i32, i32)]) -> ParentWire {
            ParentWire::with_role(sizes, true)
        }

        fn with_role(sizes: &[(i32, i32)], screen: bool) -> ParentWire {
            let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            server.set_nonblocking(true).unwrap();
            let conn = WlConnection::from_socket(client).unwrap();
            let queue = conn.new_event_queue::<WireClient>();
            let qh = queue.handle();
            let registry = conn.display().get_registry(&qh, ());
            let compositor = registry.bind::<wl_compositor::WlCompositor, _, _>(1, 4, &qh, ());
            let wm_base = registry.bind::<xdg_wm_base::XdgWmBase, _, _>(2, 1, &qh, ());
            let viewporter = registry.bind::<wp_viewporter::WpViewporter, _, _>(3, 1, &qh, ());
            let shm = registry.bind::<wl_shm::WlShm, _, _>(4, 1, &qh, ());
            // (made as every surface is, `surfaces`: no floor here, as on a
            // compositor without mutter's globals)
            let surface = surfaces::Surfaces::default().create(&compositor, &qh, ());
            let xdg = wm_base.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg.get_toplevel(&qh, ());
            let viewport = viewporter.get_viewport(&surface, &qh, ());
            let role = if screen {
                Role::Screen {
                    toplevel,
                    viewport: Some(viewport.clone()),
                }
            } else {
                Role::Toplevel(toplevel)
            };
            let fd = memfd(4096).unwrap();
            let pool = shm.create_pool(fd.as_fd(), 4096, &qh, ());
            // (the compositor would check the sizes against the pool; the
            // test reads the requests only)
            let buffers = sizes
                .iter()
                .map(|&(w, h)| {
                    let b = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ());
                    (b, (w, h))
                })
                .collect();
            let mut s = ParentWire {
                conn,
                server,
                _queue: queue,
                surface,
                xdg,
                viewport,
                role,
                _pool: pool,
                _fd: fd,
                buffers,
            };
            s.sent(); // the set-up
            s
        }

        /// The parent as `try_paint` passes it: the window's own viewport
        /// (`Shown.viewport`, `None` for the `-showscreen` window) and role.
        fn parent(&self) -> Parent<'_> {
            Parent {
                surface: &self.surface,
                xdg: &self.xdg,
                viewport: (!matches!(self.role, Role::Screen { .. })).then_some(&self.viewport),
                role: &self.role,
            }
        }

        /// The requests that reached the compositor since the last call.
        fn sent(&mut self) -> Vec<Req> {
            use std::io::Read;
            self.conn.flush().expect("the connection is alive");
            let mut all = Vec::new();
            let mut buf = [0u8; 65536];
            loop {
                match self.server.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => all.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("read: {e}"),
                }
            }
            let word = |at: usize| u32::from_ne_bytes(all[at..at + 4].try_into().unwrap());
            let mut out = Vec::new();
            let mut at = 0;
            while at + 8 <= all.len() {
                let (id, w) = (word(at), word(at + 4));
                let size = (w >> 16) as usize;
                let args = (at + 8..at + size)
                    .step_by(4)
                    .map(|a| word(a) as i32)
                    .collect();
                out.push((id, (w & 0xffff) as u16, args));
                at += size;
            }
            assert_eq!(at, all.len(), "whole messages");
            out
        }

        /// What the bridge does to show a new buffer `i` on the parent: the
        /// attach with its size's geometry, the damage, the commit.
        fn commit_buffer(&self, i: usize, sent: &mut Option<Geometry>, size: (i32, i32)) {
            self.commit_buffer_with(i, sent, size, (0, 0, size.0, size.1));
        }

        fn commit_buffer_with(
            &self,
            i: usize,
            sent: &mut Option<Geometry>,
            size: (i32, i32),
            geometry: Geometry,
        ) {
            let (b, (w, h)) = &self.buffers[i];
            attach_parent(&self.parent(), sent, b, size, geometry);
            self.surface.damage_buffer(0, 0, *w, *h);
            self.surface.commit();
        }
    }

    /// mutter 50.1's window geometry rule for one xdg_surface, over the
    /// requests the compositor read (`meta_wayland_xdg_surface_post_apply_state`
    /// with `meta_wayland_shell_surface_determine_geometry`): at each commit
    /// the geometry set last is intersected with the surface's extents (its
    /// viewport destination, or its buffer; nothing without a buffer); a
    /// commit that sets a geometry whose intersection is empty is the
    /// "Client provided invalid window geometry ... Working around." warning.
    /// (Subsurfaces count for mutter too: none here.)  Returns, per commit,
    /// the effective geometry, whether a geometry was set with it and whether
    /// mutter warned.
    #[derive(Default)]
    struct Mutter {
        buffer: Option<(i32, i32)>,
        dest: Option<(i32, i32)>,
        unconstrained: Option<Geometry>,
        /// the next commit's attach (`Some(None)`: a detach), destination
        /// and window geometry
        pending_buffer: Option<Option<(i32, i32)>>,
        pending_dest: Option<(i32, i32)>,
        pending_geometry: Option<Geometry>,
    }

    impl Mutter {
        /// The surface's extents after the last commit read (logical; `None`
        /// without a buffer): mutter's default window geometry for a surface
        /// that never set one (`meta_wayland_shell_surface_calculate_geometry`).
        fn extents(&self) -> Option<(i32, i32)> {
            self.buffer.map(|b| self.dest.unwrap_or(b))
        }

        fn read(&mut self, s: &ParentWire, reqs: &[Req]) -> Vec<(Option<Geometry>, bool, bool)> {
            let (surface, xdg, viewport) = (
                s.surface.id().protocol_id(),
                s.xdg.id().protocol_id(),
                s.viewport.id().protocol_id(),
            );
            let size_of = |id: i32| {
                s.buffers
                    .iter()
                    .find(|(b, _)| b.id().protocol_id() as i32 == id)
                    .map(|(_, sz)| *sz)
            };
            let mut commits = Vec::new();
            for (id, op, a) in reqs {
                let (id, op) = (*id, *op);
                if id == xdg && op == xdg_surface::REQ_SET_WINDOW_GEOMETRY_OPCODE {
                    self.pending_geometry = Some((a[0], a[1], a[2], a[3]));
                } else if id == viewport && op == wp_viewport::REQ_SET_DESTINATION_OPCODE {
                    self.pending_dest = Some((a[0], a[1]));
                } else if id == surface && op == wl_surface::REQ_ATTACH_OPCODE {
                    self.pending_buffer = Some(if a[0] == 0 { None } else { size_of(a[0]) });
                } else if id == surface && op == wl_surface::REQ_COMMIT_OPCODE {
                    if let Some(b) = self.pending_buffer.take() {
                        self.buffer = b;
                    }
                    if let Some(d) = self.pending_dest.take() {
                        self.dest = Some(d);
                    }
                    let set = self.pending_geometry.take();
                    if set.is_some() {
                        self.unconstrained = set;
                    }
                    let extents = self.extents();
                    let effective = self.unconstrained.map(|(x, y, w, h)| {
                        let (ew, eh) = extents.unwrap_or((0, 0));
                        let (x0, y0) = (x.max(0), y.max(0));
                        let (x1, y1) = ((x + w).min(ew), (y + h).min(eh));
                        (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
                    });
                    let warned = set.is_some() && effective.is_some_and(|g| g.2 == 0 || g.3 == 0);
                    commits.push((effective, set.is_some(), warned));
                }
            }
            commits
        }
    }

    #[test]
    fn a_shown_window_s_geometry_goes_with_its_first_buffer() {
        // a framed 212x192 xlogo at S = 1: the surface box is 224x244, its
        // visible frame 212x238 at the left margin
        let mut s = ParentWire::new(&[(224, 244)]);
        let mut mutter = Mutter::default();
        let mut sent = None;
        // show's initial commit, before the first configure: no buffer, so
        // no geometry (0.3.0 sent the box here, and mutter warned)
        s.surface.commit();
        let reqs = s.sent();
        assert_eq!(reqs.len(), 1, "the commit alone: {reqs:?}");
        assert_eq!(mutter.read(&s, &reqs), vec![(None, false, false)]);
        // the first buffer brings the geometry, in its own commit
        s.commit_buffer_with(0, &mut sent, (224, 244), (6, 0, 212, 238));
        let reqs = s.sent();
        let ops: Vec<(u32, u16)> = reqs.iter().map(|r| (r.0, r.1)).collect();
        let (sid, xid, vid) = (
            s.surface.id().protocol_id(),
            s.xdg.id().protocol_id(),
            s.viewport.id().protocol_id(),
        );
        assert_eq!(
            ops,
            vec![
                (vid, wp_viewport::REQ_SET_DESTINATION_OPCODE),
                (xid, xdg_surface::REQ_SET_WINDOW_GEOMETRY_OPCODE),
                (sid, wl_surface::REQ_ATTACH_OPCODE),
                (sid, wl_surface::REQ_DAMAGE_BUFFER_OPCODE),
                (sid, wl_surface::REQ_COMMIT_OPCODE),
            ]
        );
        assert_eq!(reqs[1].2, vec![6, 0, 212, 238]);
        assert_eq!(
            mutter.read(&s, &reqs),
            vec![(Some((6, 0, 212, 238)), true, false)]
        );
        assert_eq!(sent, Some((6, 0, 212, 238)));
        // a commit without a new buffer (a frame callback's, a drag mark's)
        // and the next frame of the same size carry no geometry
        s.surface.commit();
        s.commit_buffer_with(0, &mut sent, (224, 244), (6, 0, 212, 238));
        let reqs = s.sent();
        assert!(
            !reqs
                .iter()
                .any(|r| r.0 == xid && r.1 == xdg_surface::REQ_SET_WINDOW_GEOMETRY_OPCODE),
            "{reqs:?}"
        );
        assert_eq!(
            mutter.read(&s, &reqs),
            vec![
                (Some((6, 0, 212, 238)), false, false),
                (Some((6, 0, 212, 238)), false, false)
            ]
        );
    }

    #[test]
    fn mutter_warns_for_a_geometry_on_a_commit_without_a_buffer() {
        // 0.3.0's show: the frame's box set before the initial commit
        let mut s = ParentWire::new(&[(224, 244)]);
        let mut mutter = Mutter::default();
        s.xdg.set_window_geometry(0, 0, 224, 244);
        s.surface.commit();
        let reqs = s.sent();
        assert_eq!(
            mutter.read(&s, &reqs),
            vec![(Some((0, 0, 0, 0)), true, true)]
        );
        // the buffer commit then needed no geometry of its own to fix it
        let mut sent = Some((0, 0, 224, 244));
        s.commit_buffer(0, &mut sent, (224, 244));
        let reqs = s.sent();
        assert_eq!(
            mutter.read(&s, &reqs),
            vec![(Some((0, 0, 224, 244)), false, false)]
        );
    }

    #[test]
    fn the_geometry_follows_every_buffer_through_maximise_restore_resize_and_2x() {
        let frame = decor::FrameGeom::ADWAITA;
        // (X content, S, framed): xlogo 212x192 framed; unframed (the frame
        // detached, as for fullscreen: the content at its old size, then the
        // work area);
        // restored (the visible frame of the work area, then of the old
        // size); the client grows; at S = 2 a framed 424x384, an odd 425x385
        // and the monitor of an emulated mode; a 1x1 window
        let steps: Vec<((i32, i32), u32, bool)> = vec![
            ((212, 192), 1, true),
            ((212, 192), 1, false),
            ((1280, 688), 1, false),
            ((1280, 688), 1, true),
            ((212, 192), 1, true),
            ((302, 252), 1, true),
            ((424, 384), 2, true),
            ((425, 385), 2, true),
            ((1920, 1200), 2, false),
            ((1, 1), 1, false),
        ];
        let sizes: Vec<(i32, i32)> = steps
            .iter()
            .map(|&((w, h), scale, framed)| {
                let (bw, bh) = if framed {
                    surface_xi(frame, (w as u16, h as u16), scale)
                } else {
                    (w, h)
                };
                surface_logical(true, bw, bh, scale)
            })
            .collect();
        let mut s = ParentWire::new(&sizes);
        let mut mutter = Mutter::default();
        let mut sent = None;
        s.surface.commit();
        let reqs = s.sent();
        mutter.read(&s, &reqs);
        for (i, &((w, h), scale, framed)) in steps.iter().enumerate() {
            let size = sizes[i];
            let want = if framed {
                frame_geometry(frame, (w as u16, h as u16), true, scale)
            } else {
                (0, 0, size.0, size.1)
            };
            s.commit_buffer_with(i, &mut sent, size, want);
            let reqs = s.sent();
            let commits = mutter.read(&s, &reqs);
            // the geometry is the visible frame (or the content, unframed)
            // at every commit, and mutter never cuts it nor warns
            assert_eq!(
                commits,
                vec![(Some(want), true, false)],
                "step {i}: {w}x{h} at S = {scale}, framed {framed}"
            );
            assert_eq!(sent, Some(want));
        }
    }

    /// The framed surface box in X pixels as `i32`s (`surface_x`).
    fn surface_xi(frame: decor::FrameGeom, content: (u16, u16), scale: u32) -> (i32, i32) {
        let (w, h) = surface_x(frame, content, scale);
        (i32::from(w), i32::from(h))
    }

    #[test]
    fn a_framed_geometry_is_the_visible_frame_not_the_surface_box() {
        // V5: the window geometry is the visible frame, the content plus the
        // header; the resize margins (V5m: 12 px on all four sides, the top
        // one above the header) are outside it, though the surface and its
        // input region still cover them.  Its origin is the left and top
        // margins at every S (logical under the viewport).
        let frame = decor::FrameGeom::ADWAITA;
        for scale in [1u32, 2, 3] {
            for content in [
                (212u16, 192u16),
                (151, 101),
                (1, 1),
                (425, 383),
                (1280, 688),
            ] {
                let geometry = frame_geometry(frame, content, true, scale);
                let (vw, vh) = frame_x(frame, scale).window_size(content);
                let (lw, lh) = surface_logical(true, i32::from(vw), i32::from(vh), scale);
                assert_eq!(
                    geometry,
                    (frame.left.max(0), frame.top.max(0), lw, lh),
                    "{content:?} at S = {scale}: visible frame, below the top margin"
                );
                assert_eq!(
                    (geometry.0, geometry.1),
                    (12, 12),
                    "{content:?} at S = {scale}"
                );
                let (sw, sh) = surface_xi(frame, content, scale);
                let (surface_w, surface_h) = surface_logical(true, sw, sh, scale);
                assert_eq!(
                    (surface_w, surface_h),
                    (
                        geometry.0 + lw + frame.right,
                        geometry.1 + lh + frame.bottom
                    ),
                    "{content:?} at S = {scale}: the margins are outside the geometry on all four sides"
                );
                // the header (not the side and bottom margins) is the
                // difference the geometry must add to the content
                let hh = frame.header * scale as i32;
                assert_eq!(
                    lh,
                    surface_logical(true, 1, i32::from(content.1) + hh, scale).1,
                    "{content:?} at S = {scale}: header only"
                );
            }
        }
    }

    #[test]
    fn a_framed_input_region_still_covers_the_resize_margins() {
        // V5m: the pick is the buffer box intersected with the input region,
        // not the window geometry. The geometry therefore stops at the
        // visible frame, while the input region keeps the whole surface
        // (header and the 12 px resize margins on all four sides, the rows
        // above the header too) so an edge press still reaches the bridge's
        // resize path.
        let frame = decor::FrameGeom::ADWAITA;
        let content = (300u16, 200u16);
        let (sw, sh) = frame.surface_size(content);
        let region =
            shown_input_region(None, None, false, false, frame, content, 1, false).unwrap();
        assert!(
            region.covers(i32::from(sw), i32::from(sh)),
            "the whole surface takes input"
        );
        // every resize margin, and the content origin unchanged
        for p in [
            (0, 0),
            (i32::from(sw) / 2, 0),
            (i32::from(sw) / 2, 11),
            (i32::from(sw) - 1, i32::from(sh) - 1),
            (0, i32::from(sh) / 2),
            (i32::from(sw) - 1, i32::from(sh) / 2),
            (i32::from(sw) / 2, i32::from(sh) - 1),
        ] {
            assert!(region.contains(p.0, p.1), "{p:?} is in a resize margin");
        }
        assert_eq!(
            frame.content_origin(),
            (12, 12 + decor::HEADER_HEIGHT),
            "the content origin: the margins and the header"
        );
        let geometry = frame_geometry(frame, content, false, 1);
        assert_eq!(
            (geometry.0, geometry.1, geometry.2, geometry.3),
            (12, 12, 300, 200 + decor::HEADER_HEIGHT),
            "geometry is the visible frame; the margins are outside it"
        );
        // with a client bounding shape, the band (margins and header) still
        // takes input around it, the top margin included
        let shaped = shape::Region::from_rects([shape::Rect::new(0, 0, 300, 200)]);
        let region =
            shown_input_region(Some(&shaped), None, false, false, frame, content, 1, false)
                .unwrap();
        for p in [
            (0, 0),
            (150, 5),
            (150, 30),
            (5, 100),
            (318, 100),
            // the bottom margin: 12 + 37 + 200 = 249 to 261
            (150, 255),
        ] {
            assert!(region.contains(p.0, p.1), "{p:?}: the frame's band");
        }
    }

    #[test]
    fn a_window_geometry_is_never_of_zero_size() {
        // xdg_surface.invalid_size is a protocol error: it would end every
        // shown window on the connection
        assert_eq!(geometry_update(None, (0, 0), (0, 0)), Some((0, 0, 1, 1)));
        assert_eq!(geometry_update(None, (-5, 7), (2, 3)), Some((-5, 7, 2, 3)));
        assert_eq!(geometry_update(Some((0, 0, 1, 1)), (0, 0), (0, -1)), None);
        assert_eq!(surface_logical(false, 0, 0, 1), (1, 1));
        assert_eq!(surface_logical(true, 1, 1, 2), (1, 1));
        let mut s = ParentWire::new(&[(1, 1)]);
        let mut sent = None;
        s.commit_buffer(0, &mut sent, (0, 0));
        let reqs = s.sent();
        let xid = s.xdg.id().protocol_id();
        let vid = s.viewport.id().protocol_id();
        let geometry: Vec<&Vec<i32>> = reqs.iter().filter(|r| r.0 == xid).map(|r| &r.2).collect();
        let dest: Vec<&Vec<i32>> = reqs.iter().filter(|r| r.0 == vid).map(|r| &r.2).collect();
        assert_eq!(geometry, vec![&vec![0, 0, 1, 1]]);
        assert_eq!(dest, vec![&vec![1, 1]]);
        // and an unchanged one is not sent again; the origin reads (0, 0)
        // before the first buffer and after
        assert_eq!(geometry_update(sent, (0, 0), (1, 1)), None);
        assert_eq!(geometry_origin(None), (0, 0));
        assert_eq!(geometry_origin(sent), (0, 0));
    }

    #[test]
    fn the_screen_window_declares_no_geometry() {
        // -showscreen of a 1280x720 X screen, maximised in a 1280x688 work
        // area: `rescale` fits it at 688/720, a 1223x688 surface
        let (fit, dest) = screen_fit((1280, 720), (1280, 688));
        assert_eq!(dest, (1223, 688));
        assert!((fit - 688.0 / 720.0).abs() < 1e-9, "{fit}");
        // no size (the window's own choice) or a larger one: 1:1
        assert_eq!(screen_fit((1280, 720), (0, 0)), (1.0, (1280, 720)));
        assert_eq!(screen_fit((1280, 720), (1920, 1168)), (1.0, (1280, 720)));
        assert_eq!(screen_fit((1280, 720), (1, 1)).1, (1, 1));
        assert!(!declares_geometry(&ParentWire::screen(&[]).role));
        assert!(declares_geometry(&ParentWire::new(&[]).role));

        let mut s = ParentWire::screen(&[(1280, 720)]);
        let mut mutter = Mutter::default();
        let mut sent = None;
        s.surface.commit(); // show_screen's initial commit
        let reqs = s.sent();
        mutter.read(&s, &reqs);
        // `rescale` sets the role's viewport; `try_paint`'s unframed branch
        // then commits the X screen's buffer, whose `size` is that buffer
        // (the window's own viewport is None), twice
        s.viewport.set_destination(dest.0, dest.1);
        let size = surface_logical(false, 1280, 720, 1);
        s.commit_buffer(0, &mut sent, size);
        s.commit_buffer(0, &mut sent, size);
        let reqs = s.sent();
        let (xid, vid) = (s.xdg.id().protocol_id(), s.viewport.id().protocol_id());
        assert!(
            !reqs.iter().any(|r| r.0 == xid),
            "no window geometry: {reqs:?}"
        );
        // the destination is rescale's alone (attach_parent sets none here)
        let dests: Vec<&Vec<i32>> = reqs.iter().filter(|r| r.0 == vid).map(|r| &r.2).collect();
        assert_eq!(dests, vec![&vec![1223, 688]]);
        assert_eq!(sent, None);
        assert_eq!(geometry_origin(sent), (0, 0));
        // mutter's default geometry is then the surface, 1223x688
        assert_eq!(mutter.read(&s, &reqs), vec![(None, false, false); 2]);
        assert_eq!(mutter.extents(), Some(dest));

        // fe9e383 sent this window the geometry of an ordinary unframed
        // window: the buffer, 1280x720, on the 1223x688 surface; mutter cut
        // it to the surface without a warning
        let Role::Screen { toplevel, .. } = &s.role else {
            unreachable!()
        };
        let ordinary = Role::Toplevel(toplevel.clone());
        let old = Parent {
            surface: &s.surface,
            xdg: &s.xdg,
            viewport: None,
            role: &ordinary,
        };
        let mut old_sent = None;
        attach_parent(
            &old,
            &mut old_sent,
            &s.buffers[0].0,
            size,
            (0, 0, size.0, size.1),
        );
        s.surface.damage_buffer(0, 0, 1280, 720);
        s.surface.commit();
        let reqs = s.sent();
        let geometry: Vec<&Vec<i32>> = reqs.iter().filter(|r| r.0 == xid).map(|r| &r.2).collect();
        assert_eq!(geometry, vec![&vec![0, 0, 1280, 720]]);
        assert_eq!(
            mutter.read(&s, &reqs),
            vec![(Some((0, 0, 1223, 688)), true, false)],
            "the geometry sent lies outside the surface and is cut"
        );
    }
}
