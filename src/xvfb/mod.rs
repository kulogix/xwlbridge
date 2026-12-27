//! The Xvfb engine (`-engine xvfb`): a stock Xorg server (Xvfb) speaks the X
//! protocol — every extension, for any X client — and an agent, an ordinary X
//! client of it, keeps it in step with the desktop:
//!
//! - damaged rectangles of the captured desktop are put, through MIT-SHM, onto
//!   the root window, so Xvfb's own DAMAGE/GetImage/XShm serve its clients the
//!   desktop. Every other client's window is redirected offscreen (Composite,
//!   manually, as a compositing manager does), so windows clients map (RealVNC's
//!   UI and its connection notices, when there is no tray) keep working but
//!   never cover it. Without Composite the desktop goes into a topmost window
//!   instead, which windows can briefly cover. X apps that should be *seen*
//!   belong on Xwayland; this display is for tools that watch and drive the
//!   desktop;
//! - input its clients inject (XTest) is seen as XInput2 raw events and
//!   forwarded through the same path as the built-in engine's XTest; a key on
//!   a spare keycode a client put a keysym on (xdotool, x11vnc and RealVNC do
//!   for keysyms they find on no key) is typed through the compositor's
//!   keyboard as the built-in engine types it ([`keymap::Synth`](crate::bridge::keymap::Synth)) —
//!   but only input meant for the desktop: each event is paired with its
//!   client's request through RECORD, and engine helpers' input, or input the
//!   X server sends to another client's window here, stays here (see [`attrib`]);
//! - the compositor keymap is uploaded with `xkbcomp`, so keycodes keep meaning
//!   evdev + 8 and keysyms match: its active layout only, so a keysym is found
//!   on the key that types it on the desktop now;
//! - capture runs only while one of its clients holds a DAMAGE object
//!   (checked with X-Resource) or reads the root's pixels (seen through
//!   RECORD), like the built-in engine's gate;
//! - keys and buttons left down by a client that went away are released, as
//!   the built-in engine releases them: at once, or (a one-shot client's, or
//!   anyone's under `-xtestpersist`) once nobody else has (record.rs);
//! - CLIPBOARD and PRIMARY are bridged like a clipboard manager would;
//! - the desktop's cursor sprite is the X server's cursor (XFixes clients see
//!   it), invisible while the desktop's pointer is hidden;
//! - on Xvnc, a screen size another client sets with RandR (RealVNC resizing
//!   to a viewer's window) is carried to the desktop's monitor with `-dynres`,
//!   and undone on the X side when it cannot be (or without `-dynres`), so the
//!   screen never claims a size the desktop does not have; Xvfb's size is
//!   fixed, so a client's resize is undone there; and an output a client
//!   turned off is turned back on once it is done.
//!
//! The compositor side (capture, input, keymap) is the same backend the
//! built-in engine uses.
//!
//! `-engine xwayland` runs the same agent against a stock *rootful* Xwayland
//! instead (the X server RHEL 10 ships, and the only one Raspberry Pi OS
//! installs; neither has Xvfb or Xvnc by default). Xwayland needs a Wayland
//! compositor: it gets a private one of ours (`wlhost`), on a socket pair
//! nobody else can reach, which shows nothing anywhere and through which the
//! screen follows the desktop's size.
//!
//! If the agent stops (an X error, a client killing its connection, a panic),
//! whatever it installed in the shared state is undone at once — input it
//! forwarded is released on the desktop, it stops counting as a watcher (so
//! the desktop session can end), nothing calls its wake-ups any more — and a
//! new agent takes over. If the X server itself is gone, or the agent keeps
//! failing, the process ends (stopping the wrapped command first) with
//! [`EXIT_ENGINE_LOST`](crate::EXIT_ENGINE_LOST), for its service manager to
//! restart: a RealVNC server, for one, outlives its X server and would
//! otherwise keep serving nothing.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask,
    Family, HostMode, ImageFormat, MapState, NotifyDetail, NotifyMode, StackMode, Window,
    WindowClass,
};
use x11rb::protocol::{Event, composite, damage, randr, res, shm, xfixes, xkb, xtest};
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;

// GNOME's activation rules for X requests, as pure decisions (reverse.rs)
mod a11ybus;
mod activation;
mod admit;
mod attrib;
mod clip;
// the desktop pointer's core crossings under the core pointer's parked sprite
mod crossing;
mod cursor;
// -showwindows decorations (docs/no-split.md, "Window decorations")
mod decor;
// -showwindows drag and drop: XDND <-> wl_data_device, pure (dnd/mod.rs); the
// reverse thread and the dnd thread drive it once they are wired up
#[cfg_attr(not(test), allow(dead_code))]
mod dnd;
// GNOME's live settings for the decorations, out of settings.rs
mod decor_settings;
// which X keyboard grabs may take the desktop's shortcuts (mutter's policy)
mod grabpolicy;
// GSettings keys outside the settings portal (the gsettings tool, dconf's Notify)
mod gsettings;
// what one X connection hears of other clients' windows, for all who listen there
mod heard;
// XScreenSaverSuspend as GNOME's idle inhibitor (wmfacts, reverse.rs)
mod idle;
// shown windows' app identity, as GNOME Shell matches WM_CLASS (reverse.rs)
mod identity;
// the session's IBus address file for X clients (-showwindows)
pub(crate) mod ime;
// a shown GApplication's _GTK_* identity through gtk_shell1 (reverse.rs)
pub(crate) mod gtkshell;
mod motion;
// a generated desktop entry's icon as a PNG, with no extra crates (identity.rs)
mod pngout;
// GNOME's settings portal, read beside the window thread (settings.rs)
#[cfg(feature = "gnome")]
mod portal;
mod record;
mod reverse;
// the distribution's Xwayland-session.d scripts for the engine display (-showwindows)
pub(crate) mod sessiond;
// Xvnc's RFB SetDesktopSize: one RandR output per desktop monitor (rfb.rs)
mod rfb;
// the X server's own moves of its pointers when its screen changes
mod screenmove;
// the HiDPI XSETTINGS manager and Xft resources (settings.rs)
mod settings;
// XShape's regions and the mask around a shaped shown window (reverse.rs)
mod shape;
// -showwindows' pointer during a held self-drag of a synced window (reverse.rs)
mod selfdrag;
// shown windows' titles from their X properties, as mutter makes them (text.rs)
mod text;
// the -showwindows X tray (gnome and xvfb only; see tray::enabled for the setting)
#[cfg_attr(not(all(feature = "gnome", feature = "xvfb")), allow(dead_code))]
mod tray;
// -engine xwayland -showwindows: the wlhost seat's Xwayland devices on the
// reverse master, and the agent's echo guard for them
mod seatwiring;
mod wlhost;
// -showwindows' window sync with the desktop (reverse.rs)
mod winsync;
// -showwindows' window-manager state of shown windows: _NET_WM_STATE (reverse.rs)
mod wmstate;
// what X clients ask of the window manager (grabs, warps, ...), read from
// RECORD for -showwindows (record.rs, reverse.rs)
mod wmfacts;
pub mod xrelay;
#[cfg_attr(not(test), allow(dead_code))]
pub mod xsel;
mod xserver;

pub use xserver::resolve as resolve_server;

use crate::bridge::Server;
use crate::bridge::input::{BUTTON_PRESS, BUTTON_RELEASE, KEY_PRESS, KEY_RELEASE, MOTION_NOTIFY};
use crate::bridge::xkbdesc::one_layout;
use crate::config::EngineType;
use crate::xdisplay;

/// A CRTC's mode and position: the desktop's layout, or a client's emulated
/// mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CrtcSnap {
    crtc: u32,
    output: u32,
    mode: u32,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

/// A client's mode change on one output that is being emulated: the output
/// keeps the mode, the X screen and every other output stay, and the
/// fullscreen window on that monitor is shown scaled.
#[derive(Clone, Debug)]
struct EmulatedMode {
    crtc: u32,
    window: Window,
    /// The desktop's CRTC state before the client's change.
    old: CrtcSnap,
    /// The client's mode.
    mode: (u16, u16),
}

/// The X client id the agent's forwarded input is accounted under. Xvfb
/// merges every client's XTest into one device, so per-client accounting is
/// Xvfb's (Xorg's) business here; see `release_orphaned_input`.
const AGENT_CLIENT: u32 = u32::MAX - 1;

/// The core pointer's XInput2 device id (Xorg's "Virtual core pointer").
const CORE_POINTER: u16 = 2;

/// The engine's private accessibility bus address (`-a11ybus`), once it runs:
/// each agent puts it on the root window as `AT_SPI_BUS`.
static A11Y_BUS: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// How often to re-check who is watching and whether the keymap changed.
const HOUSEKEEPING: Duration = Duration::from_millis(500);

/// Whether two refresh rates (mHz) are the same for RandR's purposes: within
/// 0.5 % or 0.5 Hz, so Xvnc's own 59.96 Hz mode stands for a 60 Hz desktop.
fn same_refresh(a: u32, b: u32) -> bool {
    let tol = (a.max(b) / 200).max(500);
    a.abs_diff(b) <= tol
}

/// Whether to re-mode Xvnc's output (now stating `current` mHz) for a desktop
/// refreshing at `want` mHz on a `w`x`h` screen: only when the mode X can
/// state for it (RandR's 32-bit dot clock saturates for big fast screens) is
/// a different rate and closer to `want` than the current one: a 16384x16384
/// screen can say 16 Hz at most, so an output already stating 60 stays.
fn remode_for_refresh(current: u32, want: u32, w: u16, h: u16) -> bool {
    let clock = crate::bridge::x11::randr::dot_clock(w, h, want);
    let can = (u64::from(clock) * 1000 / (u64::from(w) * u64::from(h)).max(1)) as u32;
    !same_refresh(can, current) && can.abs_diff(want) < current.abs_diff(want)
}

/// The refresh (mHz) of the first CRTC's current mode, as the X server states
/// it (Xvnc's own modes: 59.96 Hz at 1920x1080, 59.38 at 640x480).
fn current_refresh_mhz(conn: &RustConnection, root: Window) -> Option<u32> {
    let res = randr::get_screen_resources_current(conn, root)
        .ok()?
        .reply()
        .ok()?;
    let crtc = *res.crtcs.first()?;
    let info = randr::get_crtc_info(conn, crtc, res.config_timestamp)
        .ok()?
        .reply()
        .ok()?;
    let mode = res.modes.iter().find(|m| m.id == info.mode)?;
    Some(crate::bridge::x11::randr::refresh_mhz(mode))
}
/// How long a client's resize may take to reach the desktop (as for the
/// built-in engine's `RRSetCrtcConfig`).
const DYNRES_TIMEOUT: Duration = Duration::from_secs(10);
/// How long after another client's last RandR change the screen is brought in
/// line with the desktop (size, output on). A resize takes a client several
/// requests (RealVNC: output off, screen size, new mode, output on) whose
/// config timestamps a change of ours in between would invalidate.
const SETTLE: Duration = Duration::from_secs(1);
/// How long a client's new screen size must stand before the desktop is asked
/// for it: xrandr passes through an intermediate size (the larger of old and
/// new in each direction), and a monitor that happens to have that mode would
/// otherwise be switched to it first.
const DEBOUNCE: Duration = Duration::from_millis(200);

/// A client's screen size and what the desktop made of it.
type DynresResult = ((u16, u16), Result<(), String>);

/// A RandR 1.5 monitor as the desktop has it: its name (the output's), its
/// geometry, and whether it is the desktop's primary output.
#[derive(Clone, PartialEq, Debug)]
struct Monitor {
    name: Vec<u8>,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    /// X pixels = logical x this (S): the mm sizes are the logical ones so
    /// RandR reports 96*S dpi.
    scale: u32,
    primary: bool,
}

/// The index of the monitor that is RandR's primary: the desktop's primary
/// output, or the first monitor if the desktop names none.
fn primary_index(monitors: &[Monitor]) -> usize {
    monitors.iter().position(|m| m.primary).unwrap_or(0)
}

/// The desktop's primary output as RandR is to have it: `known` is the
/// last one RandR was given, `screen` the output that is the desktop's
/// now (0: it names none). A desktop that names none keeps `known` (RandR
/// always has a primary monitor, and a backend without one must not take
/// it away); the first answer then goes to RandR, whatever it is.
fn primary_to_set(known: u32, screen: u32) -> u32 {
    if screen != 0 { screen } else { known }
}

/// A monitor's RandR output and its rectangle on the X screen.
type MonitorCrtc = (u32, i16, i16, u16, u16);

/// The output [`Agent::follow_primary`] moves RandR's primary to: the desktop
/// monitor `i`'s RandR output is `preferred`, but Xvnc creates the output of
/// RFB screen `n` under a stable name and may renumber (or repurpose, on a
/// resize) the others, so the output under that name (`screen`) wins, then
/// the single output at the monitor's rectangle `rect`, then `preferred`.
/// `None` when no output is named and several sit at the rectangle (mirrored
/// outputs): which of them is the primary is then not known, so X's primary
/// is left as it is, the same rule as the model's ambiguous rectangle match.
fn primary_output_for(
    preferred: u32,
    screen: Option<u32>,
    rect: &[(u32, Option<u32>)],
) -> Option<u32> {
    if let Some(o) = screen {
        return Some(o);
    }
    match rect {
        [one] => Some(one.0),
        [] => Some(preferred),
        _ => None,
    }
}

/// The number `n` in the `VNC-<n>` output Xvnc creates for desktop monitor
/// `i`'s RFB screen: [`rfb::Layout::from_rects`] numbers the screens 1..=N
/// (id `i + 1`) but Xvnc names its outputs after the screen's own number, from
/// 0, so the output number is the monitor's index (one less than the id).
fn rfb_output_number(i: usize) -> u32 {
    i as u32
}

/// Whether the model's monitor `i` names an output `target` other than what X
/// reports (`x_primary` is RandR's primary output, 0 when it names none): the
/// read-back says X has not followed the desktop - however unchanged mutter's
/// stale flag pair reads before and after such a change.
fn primary_moved(model: Option<usize>, target: Option<u32>, x_primary: u32) -> bool {
    model.is_some() && x_primary != 0 && target.is_some_and(|t| t != x_primary)
}

/// How a primary follow goes: it is tried, retried once after Xvnc has had
/// time to finish writing its layout, and then given up on (said once) rather
/// than kept in a loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrimaryStep {
    /// Nothing to follow (no model, no output, or X already agrees).
    Idle,
    /// The first try for this desktop primary and X primary.
    Try,
    /// The one retry (Xvnc may have written its old layout over the first).
    Retry,
    /// Still disagreeing after the retry: say so once.
    GiveUp,
    /// Already said; nothing more until the answer or X's primary changes.
    Reported,
}

/// How long after the desktop's monitors changed X's primary is read back, in
/// case Xvnc still writes the layout it was given then.
const PRIMARY_SETTLE: Duration = Duration::from_secs(1);

/// The retry state of [`Agent::follow_primary`].
#[derive(Debug, Default)]
struct PrimaryFollow {
    /// When the desktop's monitors last changed (its primary is part of them,
    /// and Xvnc is given its layout then), until X's primary has settled on
    /// the desktop's. After that another primary in X is a client's own choice
    /// (`xrandr --primary`), and stays until the desktop's next change.
    since: Option<Instant>,
    /// The (desktop primary, X primary) pair the tries are for.
    target: Option<(usize, u32)>,
    tries: u8,
    reported: bool,
}

impl PrimaryFollow {
    /// The desktop's monitors changed, and Xvnc has its new layout.
    fn changed(&mut self, now: Instant) {
        *self = PrimaryFollow {
            since: Some(now),
            ..Default::default()
        };
    }

    fn step(
        &mut self,
        model: Option<usize>,
        x_primary: u32,
        needed: bool,
        now: Instant,
    ) -> PrimaryStep {
        let needed = needed && self.since.is_some();
        let Some(model) = model.filter(|_| needed && x_primary != 0) else {
            *self = PrimaryFollow {
                since: self.since.filter(|&t| now - t < PRIMARY_SETTLE),
                ..Default::default()
            };
            return PrimaryStep::Idle;
        };
        let target = (model, x_primary);
        if self.target != Some(target) {
            self.target = Some(target);
            self.tries = 0;
            self.reported = false;
        }
        match self.tries {
            0 => {
                self.tries = 1;
                PrimaryStep::Try
            }
            1 => {
                self.tries = 2;
                PrimaryStep::Retry
            }
            _ if !self.reported => {
                self.reported = true;
                PrimaryStep::GiveUp
            }
            _ => PrimaryStep::Reported,
        }
    }
}

/// A screen size a client set, not handed to the desktop yet.
#[derive(Clone, Copy)]
struct DynresNext {
    size: (u16, u16),
    /// When the client set it.
    since: Instant,
    /// When to look at it (again).
    due: Instant,
}

/// How long a pointer move whose core event never came may wait for RECORD
/// to say whether it was relative (it has normally said so already).
const MOTION_KIND_WAIT: Duration = Duration::from_millis(250);

/// How long to wait for the RECORD thread to catch up with an injected event
/// (it normally takes well under a millisecond); after that the event is
/// forwarded unattributed, as before attribution existed.
const ATTRIB_WAIT: Duration = Duration::from_millis(500);

/// The X authorization the engine's server requires: an MIT-MAGIC-COOKIE-1
/// that only this process and its user know (in a 0600 file in a 0700
/// directory).
#[derive(Clone)]
pub struct Auth {
    cookie: [u8; 16],
    /// The authority file, for X clients we start (xkbcomp, or the wrapped
    /// command if it needs one).
    pub file: PathBuf,
}

const MIT_MAGIC_COOKIE: &[u8] = b"MIT-MAGIC-COOKIE-1";

impl Auth {
    /// A fresh random cookie, written as an authority file in `dir`.
    fn create(dir: &Path) -> io::Result<Auth> {
        let mut cookie = [0u8; 16];
        let mut got = 0;
        while got < cookie.len() {
            let n = unsafe {
                libc::getrandom(cookie[got..].as_mut_ptr().cast(), cookie.len() - got, 0)
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            got += n as usize;
        }
        let file = dir.join("Xauthority");
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)?;
        f.write_all(&xauth_entry(&cookie))?;
        f.sync_all()?;
        Ok(Auth { cookie, file })
    }
}

/// One Xauthority entry (the libXau format: big-endian lengths) for any
/// display (FamilyWild, no display number): the server loads every cookie in
/// its -auth file, and our clients' libXau matches it whatever the display.
fn xauth_entry(cookie: &[u8]) -> Vec<u8> {
    let mut e = Vec::with_capacity(2 + 2 + 2 + 2 + MIT_MAGIC_COOKIE.len() + 2 + cookie.len());
    e.extend_from_slice(&0xffffu16.to_be_bytes()); // FamilyWild
    for field in [&b""[..], b"", MIT_MAGIC_COOKIE, cookie] {
        e.extend_from_slice(&(field.len() as u16).to_be_bytes());
        e.extend_from_slice(field);
    }
    e
}

/// Connects to the engine's display with the cookie.
fn connect(display: u32, auth: &Auth) -> Result<(RustConnection, usize), AnyError> {
    connect_with_cookie(display, auth.cookie)
}

/// Connects to the engine's display with `cookie` (a second, scratch
/// connection for a fresh X server time: P2's close timestamps).
pub(crate) fn connect_with_cookie(
    display: u32,
    cookie: [u8; 16],
) -> Result<(RustConnection, usize), AnyError> {
    // the abstract socket first, then the file (as libxcb does)
    let addr =
        x11rb_protocol::parse_display::ConnectAddress::Socket(format!("/tmp/.X11-unix/X{display}"));
    let (stream, _) = DefaultStream::connect(&addr)?;
    let conn = RustConnection::connect_to_stream_with_auth_info(
        stream,
        0,
        MIT_MAGIC_COOKIE.to_vec(),
        cookie.to_vec(),
    )?;
    Ok((conn, 0))
}
/// What the agent selects on the root window: windows mapped or restacked
/// (to stay on top) and the focus (input attribution judges a key by it, and sees the
/// keyboard grabbed through it). A client has one event mask per window, so
/// anything that selects on the root again must keep these.
fn root_events() -> EventMask {
    EventMask::SUBSTRUCTURE_NOTIFY | EventMask::FOCUS_CHANGE
}

/// Frees the DAMAGE object of a window that may be gone already. An X client's
/// DestroyWindow, or its exit, frees the window's Damage objects with the window
/// (the server's `DamageExtDestroy`), and we hear of that from the UnmapNotify
/// that comes before the DestroyNotify, so by the time we let go of the window
/// this request can only fail, with BadDamage. That is its one failure mode, and
/// an expected one: the error is discarded by x11rb instead of reaching the event
/// loop (which logged it as an X error for every closed window), as an X window
/// manager ignores errors while it tears down a window that vanished.
fn destroy_damage(conn: &impl Connection, damage: damage::Damage) {
    if let Ok(cookie) = damage::destroy(conn, damage) {
        cookie.ignore_error();
    }
}

/// Re-arms a NonEmpty DAMAGE object after its DamageNotify and returns the
/// damage it had accumulated, as the server's `parts` region: the window can
/// have been destroyed after the server sent the notification, taking the
/// Damage with it; that BadDamage is expected, as for [`destroy_damage`], and
/// discarded (the region is then empty).
fn take_damage(
    conn: &impl Connection,
    damage: damage::Damage,
) -> Vec<x11rb::protocol::xproto::Rectangle> {
    let parts = match conn.generate_id() {
        Ok(id) => id,
        Err(_) => return Vec::new(),
    };
    if let Ok(cookie) = xfixes::create_region(conn, parts, &[]) {
        // a region request must not surface an X error if the window (and its
        // damage object) went away between the notification and this call
        cookie.ignore_error();
    } else {
        return Vec::new();
    }
    if let Ok(cookie) = damage::subtract(conn, damage, x11rb::NONE, parts) {
        cookie.ignore_error();
    }
    let rects = xfixes::fetch_region(conn, parts)
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or_else(Vec::new, |r| r.rectangles);
    if let Ok(cookie) = xfixes::destroy_region(conn, parts) {
        cookie.ignore_error();
    }
    rects
}

/// After a failed keymap upload, retry after this, doubling up to the max.
const KEYMAP_RETRY: Duration = Duration::from_secs(2);
const KEYMAP_RETRY_MAX: Duration = Duration::from_secs(60);
/// How recently a client must have read the root's pixels to count as
/// watching (the built-in engine's read gate, likewise).
const READ_GATE_MS: u64 = 1000;

// the clock root reads are stamped with
pub(crate) use crate::bridge::capture::now_ms;

/// A stopped agent is replaced after this long (the X server has dropped the
/// old one's connection, and its Composite redirection with it, by then).
const AGENT_RESTART_DELAY: Duration = Duration::from_secs(1);
/// More agent failures than this within [`AGENT_RESTART_WINDOW`] end the
/// process: something is wrong that a new agent won't fix.
const AGENT_RESTARTS: usize = 3;
const AGENT_RESTART_WINDOW: Duration = Duration::from_secs(60);
/// How long a vanished X server waits for a stop signal to explain it, before
/// it counts as lost (see `engine_lost`).
const ENGINE_LOSS_SETTLE: Duration = Duration::from_millis(200);
/// How long the X server gets to exit on SIGTERM before SIGKILL.
const ENGINE_STOP_GRACE: Duration = Duration::from_secs(5);

/// The running X server, here rather than with the caller so that whichever
/// path ends the process can stop it.
static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);
/// Set once [`stop`] runs: the X server going away is then expected, and the
/// agent stopping with it is no failure (nor a reason to change our exit
/// status).
static STOPPING: AtomicBool = AtomicBool::new(false);
/// While an xkbcomp of ours runs, whose connection is ours and starts nothing
/// (see record.rs, `-coldconnect start`).
static XKBCOMP_RUNNING: AtomicBool = AtomicBool::new(false);
/// How many xkbcomps of ours run (the agent's for the core keyboard, the
/// reverse thread's for its keyboards): `XKBCOMP_RUNNING` while any does.
static XKBCOMPS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

/// Tests that run xkbcomp or watch `XKBCOMP_RUNNING` take turns.
#[cfg(test)]
static XKBCOMP_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The resource base of the running agent's own X connection (0: no agent
/// runs). Its windows (the input shield, the core keyboard's focus window, the
/// clipboard's window) are the bridge's, not an X client's: the -showwindows
/// thread, which outlives agents, knows them by this owner and never gives the
/// agent's connection the reverse master, whose keyboard would then be the
/// one the agent's core focus requests, XTest and pointer queries act on
/// (`reverse::bridge_window`). Published before the agent creates its first
/// window, and taken back as soon as it stops: the X server then gives its
/// slot, and so its resource base, to the next client that connects.
static AGENT_BASE: AtomicU32 = AtomicU32::new(0);
/// The engine X server's process id, while one runs (Force Quit must never
/// kill it: P2's `not-responding`).
static ENGINE_PID: AtomicU32 = AtomicU32::new(0);

/// The engine X server's process id, 0 when none is known.
pub(crate) fn engine_pid() -> u32 {
    ENGINE_PID.load(Ordering::Relaxed)
}

/// Tests that publish an agent base take turns (it is process-wide).
#[cfg(test)]
static AGENT_BASE_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Whether `xid_base` is the running agent's own X connection.
pub fn is_agent_client(xid_base: u32) -> bool {
    xid_base != 0 && AGENT_BASE.load(Ordering::SeqCst) == xid_base
}

/// The running agent's window the core keyboard is focused on (`kfocus`,
/// -showwindows; 0: none). The -showwindows thread, which outlives agents,
/// follows that window's focus events and probes the core keyboard's grab on
/// it (`reverse::coreroute`). Published as the agent makes it, taken back
/// with [`AGENT_BASE`].
static AGENT_FOCUS: AtomicU32 = AtomicU32::new(0);

/// The running agent's focus window for the core keyboard, if one runs.
pub fn agent_focus_window() -> Option<Window> {
    let w = AGENT_FOCUS.load(Ordering::SeqCst);
    (w != 0).then_some(w)
}

/// The agent's resource base and its core keyboard's focus window,
/// published (see [`AGENT_BASE`], [`AGENT_FOCUS`]) until
/// [`retire`](Self::retire) or until this is dropped (an error part way
/// through `Agent::new`, a panic).
struct AgentBase(u32, Window);

impl AgentBase {
    fn publish(xid_base: u32) -> AgentBase {
        AGENT_BASE.store(xid_base, Ordering::SeqCst);
        AgentBase(xid_base, 0)
    }

    /// The agent's focus window for the core keyboard, made.
    fn publish_focus(&mut self, kfocus: Window) {
        AGENT_FOCUS.store(kfocus, Ordering::SeqCst);
        self.1 = kfocus;
    }

    /// The agent stopped: its connection is gone, or goes with it. Only its
    /// own base and window are taken back, once.
    fn retire(&mut self) {
        if self.0 != 0 {
            let _ = AGENT_BASE.compare_exchange(self.0, 0, Ordering::SeqCst, Ordering::SeqCst);
            self.0 = 0;
        }
        if self.1 != 0 {
            let _ = AGENT_FOCUS.compare_exchange(self.1, 0, Ordering::SeqCst, Ordering::SeqCst);
            self.1 = 0;
        }
    }
}

impl Drop for AgentBase {
    fn drop(&mut self) {
        self.retire();
    }
}

/// The core pointer's sprite window and `PointerWindows` entry, published
/// (`crossing::CORE_SPRITE`) from our grab of the core pointer until we stop:
/// we park that entry on the root (`crossing::Park`), and the -showwindows
/// thread sends what the X server withholds before a park lands.
struct SpriteHeld(u64);

impl SpriteHeld {
    /// Right after `grab_core` took device 2: its grab's crossing put the
    /// X server's `PointerWindows[2]` on the root, the sprite stays where it is.
    fn grabbed(conn: &RustConnection, root: Window) -> SpriteHeld {
        let sprite = crossing::sprite_path(conn, root, CORE_POINTER)
            .ok()
            .and_then(|p| p.last().copied())
            .unwrap_or(root);
        if let Some((x, y)) = crossing::core_position(conn, root) {
            crossing::CORE_SPRITE.at(x, y);
        }
        SpriteHeld(crossing::CORE_SPRITE.grabbed(root, sprite))
    }
}

impl Drop for SpriteHeld {
    fn drop(&mut self) {
        crossing::CORE_SPRITE.stopped(self.0);
    }
}

/// One xkbcomp of ours running, for as long as this lives.
struct OwnXkbcomp;

impl OwnXkbcomp {
    fn start() -> OwnXkbcomp {
        let mut n = XKBCOMPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *n += 1;
        XKBCOMP_RUNNING.store(true, Ordering::Release);
        OwnXkbcomp
    }
}

impl Drop for OwnXkbcomp {
    fn drop(&mut self) {
        let mut n = XKBCOMPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *n = n.saturating_sub(1);
        if *n == 0 {
            XKBCOMP_RUNNING.store(false, Ordering::Release);
        }
    }
}

struct Engine {
    child: Child,
    /// `-a11ybus`: the display's private accessibility bus (stopped before
    /// the directory its socket is in goes).
    _a11y: Option<a11ybus::Bus>,
    /// Our private (0700) directory: the authority file, Xvnc's RFB socket.
    /// Removed with everything in it once the X server is gone (an Xvnc that
    /// was killed, which is how the engine usually ends early, can't remove
    /// its socket itself).
    _dir: PrivateDir,
    /// Xwayland's compositor (stopped after Xwayland, being dropped after it).
    host: Option<wlhost::Host>,
}

/// What [`start`] started: the display, its authorization, and what the
/// wrapped command needs in its environment to connect (nothing while our
/// user's clients are let in by uid, else the authority file).
pub struct Started {
    pub display: u32,
    pub auth: Auth,
    pub xauthority: Option<PathBuf>,
    /// `-a11ybus`: the private accessibility bus's address, for the wrapped
    /// command's `AT_SPI_BUS_ADDRESS`.
    pub a11y_bus: Option<String>,
}

/// Stops an X server of ours, if it still runs, and reaps it.
fn stop_server(child: &mut Child) {
    // SIGTERM lets it remove its sockets; then reap it, killing it if it
    // won't go (a hung X server must not hang our exit)
    if matches!(child.try_wait(), Ok(None)) {
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + ENGINE_STOP_GRACE;
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                crate::warning!("xvfb: the X server didn't exit on SIGTERM; killing it");
                let _ = child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = child.wait();
}

impl Drop for Engine {
    fn drop(&mut self) {
        stop_server(&mut self.child);
        if let Some(h) = &self.host {
            let (commits, frames, configures) = h.resizer().stats();
            let cursor_frames = h.resizer().cursor_frames();
            crate::vlog!(
                "xwayland: its compositor saw {commits} commits, answered {frames} frame callbacks (and {cursor_frames} on the cursor), sent {configures} configures"
            );
        }
        // the directory goes after this, with `_dir`, and the compositor with `host`
    }
}

/// A directory only this user can enter, removed with everything in it.
struct PrivateDir(PathBuf);

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Xvnc's RFB socket, in the private directory.
const XVNC_SOCKET: &str = "rfb.sock";

/// Stops the X server [`start`] started, if it still runs, and waits for it.
pub fn stop() {
    STOPPING.store(true, Ordering::SeqCst);
    // V36: the generated entries written for windows that were never shown
    // go with the bridge (a killed bridge's at its next start)
    reverse::withdraw_early_entries();
    // (and so do the pictures of the tray's notifications)
    tray::end();
    let engine = ENGINE.lock().unwrap_or_else(PoisonError::into_inner).take();
    drop(engine);
}

/// How the agent changes the screen size when the X server can't do it
/// itself through RandR (Xwayland: its compositor configures it).
fn engine_resizer() -> Option<wlhost::Resizer> {
    ENGINE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|e| e.host.as_ref().map(wlhost::Host::resizer))
}

/// Makes -showwindows' seat on -engine xwayland's compositor, before
/// Xwayland starts on its `w`x`h` toplevel, and returns its wl_seat's
/// registry name. Pointer only: no touch until the host seat has one, and
/// keys stay on XTest. Its input is held until the reverse thread has its
/// devices on the reverse master (seatwiring.rs).
///
/// The pointer is entered on the X screen (the compositor's only surface)
/// at once, at the screen's centre, where the X server starts every pointer
/// (dix InitializeSprite), so the enter moves nothing. A seat whose pointer
/// never entered makes Xwayland's XYToWindow give the sprite of the master
/// its devices are on the root window (sprite_check_lost_focus: the pointer
/// "left for a Wayland window"), so no click would reach an X window on that
/// master: the core pointer before the wiring, the reverse master after it
/// (measured on Xwayland 24.1.10). Like GNOME's, the seat leaves when the
/// desktop's pointer goes off the shown windows and enters again when it comes
/// back (`reverse/away.rs`).
fn showwindows_seat(compositor: &wlhost::Host, (w, h): (u16, u16)) -> Option<u32> {
    let seat = compositor.seat();
    let n = seat.create_seat(1)?;
    seat.enter(f64::from(w / 2), f64::from(h / 2));
    seat.set_wired(false);
    Some(n)
}

/// The seat of -engine xwayland's compositor (made under -showwindows; see
/// [`wlhost::Seat::name`]).
fn engine_seat() -> Option<wlhost::Seat> {
    ENGINE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|e| e.host.as_ref().map(wlhost::Host::seat))
}

/// Whether the X server [`start`] started is still running.
fn engine_running() -> bool {
    ENGINE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        .is_some_and(|e| matches!(e.child.try_wait(), Ok(None)))
}

/// A new directory only this user can enter (mkdtemp, so 0700 and a name no
/// one could have taken first), in the user's runtime directory, or else (if
/// there is none, or it can't be written) the temp dir. Its name carries our
/// pid (`xwlbridge-<pid>-XXXXXX`), so that a later start can tell one a bridge
/// that was killed outright left behind (see [`remove_stale_private_dirs`]).
fn private_dir() -> io::Result<PrivateDir> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty() && Path::new(d).is_dir())
        .map(PathBuf::from);
    let mut err = None;
    for base in runtime.into_iter().chain([std::env::temp_dir()]) {
        remove_stale_rfb_sockets(&base);
        remove_stale_private_dirs(&base);
        match mkdtemp(&base.join(format!("xwlbridge-{}-XXXXXX", std::process::id()))) {
            Ok(d) => return Ok(PrivateDir(d)),
            Err(e) => {
                err = Some(io::Error::new(
                    e.kind(),
                    format!("can't make a private directory in {}: {e}", base.display()),
                ))
            }
        }
    }
    Err(err.expect("the temp dir was tried"))
}

fn mkdtemp(template: &Path) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = template.as_os_str().as_bytes().to_vec();
    buf.push(0);
    if unsafe { libc::mkdtemp(buf.as_mut_ptr().cast()) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    buf.pop();
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&buf)))
}

/// The X screen saver as GNOME's own (rootless) Xwayland has it: never on by
/// itself (timeout 0) and no cycle, and these are also the defaults that
/// `xset s default` restores (xwayland-screen.c sets ScreenSaverTime,
/// ScreenSaverInterval and both defaults to 0). The stock servers' default is
/// 600 s for both, and X idle on an engine counts only X input, so the saver
/// went On ten minutes after the last X input while the person worked in
/// native apps (ScreenSaverNotify, `XScreenSaverQueryInfo` state On), which
/// never happens natively. A client's own `xset s N` still sets it, as on any
/// X server. Both are minutes (os/utils.c), in every dix-based server.
const SAVER_ARGS: [&str; 4] = ["-s", "0", "-p", "0"];

/// The screen size [`start`] gives Xwayland for a desktop of `w`x`h`: at
/// least 320x200.
fn xwayland_size(w: u16, h: u16) -> (u16, u16) {
    (w.max(320), h.max(200))
}

/// The command line (after the program) [`start`] runs `engine`'s X server
/// with: on display `:display` (written to `displayfd` once it serves), no
/// TCP, never reset, the cookie in `auth`, the screen saver off
/// ([`SAVER_ARGS`]), at `w`x`h`; Xvnc's RFB listener on `rfb_socket`.
fn server_args(
    engine: EngineType,
    display: u32,
    displayfd: RawFd,
    auth: &Path,
    rfb_socket: &Path,
    (w, h): (u16, u16),
) -> Vec<OsString> {
    let strs = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
    let mut args = strs(&[
        &format!(":{display}"),
        "-displayfd",
        &displayfd.to_string(),
        "-nolisten",
        "tcp",
        "-noreset",
        "-auth",
    ]);
    args.push(auth.into());
    args.extend(strs(&SAVER_ARGS));
    match engine {
        EngineType::Xwayland => {
            // Rootful (no -rootless), software rendering into shared memory
            // (-shm: no GPU, and our compositor offers no dmabuf anyway)
            let (w, h) = xwayland_size(w, h);
            args.extend(strs(&["-geometry", &format!("{w}x{h}"), "-shm"]));
        }
        EngineType::Xvnc => {
            // Xvnc insists on an RFB listener: give it a socket only this user
            // can reach (in our private directory), which accepts no input,
            // clipboard or resize requests either
            args.extend(strs(&[
                "-geometry",
                &format!("{w}x{h}"),
                "-depth",
                "24",
                "-rfbport",
                "-1",
                "-rfbunixpath",
            ]));
            args.push(rfb_socket.into());
            args.extend(strs(&[
                "-rfbunixmode",
                "0600",
                "-SecurityTypes",
                "None",
                "-AcceptKeyEvents=0",
                "-AcceptPointerEvents=0",
                "-AcceptCutText=0",
                "-SendCutText=0",
                // We are Xvnc's only RFB client and use SetDesktopSize to
                // give X one RandR output per desktop monitor (rfb.rs); its
                // socket is private to us.
                "-AcceptSetDesktopSize=1",
                // (that client asks for no picture: no copy of the screen to
                // compare one with)
                "-CompareFB=0",
            ]));
        }
        EngineType::Xvfb | EngineType::Builtin => {
            args.extend(strs(&["-screen", "0", &format!("{w}x{h}x24")]));
        }
    }
    args
}

/// Starts the X server `program` (Xvfb, TigerVNC's Xvnc or Xwayland; see
/// `resolve_server`) at the current screen size, on `-display` or the lowest
/// free display, and returns once it serves; [`stop`] stops it. The display is
/// one that no other X server had right before the start (see
/// [`crate::xdisplay`]); a server without an abstract socket that takes it in
/// the instant until ours binds can still lose its socket file.
///
/// No other local user may reach it. With no authorization configured, an
/// Xorg server lets every local connection in (its sockets are world-writable,
/// and the abstract one has no permissions at all), and this display is the
/// user's desktop: its pixels, input forwarded into the session, the clipboard.
/// So the server requires a cookie only we hold, and then lets in, by the
/// peer's uid as the kernel reports it, this user's clients and root's —
/// exactly whom the built-in engine admits — so the wrapped command and the
/// user's own X tools need no cookie, from the moment it listens on ([`admit`]).
pub fn start(server: &Arc<Server>, program: &Path) -> io::Result<Started> {
    let geom = server.geometry();
    let dir = private_dir()?;
    let auth = Auth::create(&dir.0)?;
    let sock = dir.0.join(XVNC_SOCKET);
    // a stop that cuts our startup short removes these (the X server dies
    // with us then, by its parent-death signal, and can't)
    crate::engine_files(&[auth.file.as_path(), sock.as_path()], &dir.0);
    let (w, h) = (geom.width.max(64), geom.height.max(64));
    let engine = server.config.engine;
    let mut host = None;
    // Xwayland's end of its compositor connection, open until it has it
    let mut wl_sock: Option<OwnedFd> = None;
    // ...and how it is told: the variable to set, its value, the one to unset
    let mut wl_env = None;
    if engine == EngineType::Xwayland {
        let (w, h) = xwayland_size(w, h);
        match std::env::var("XWLBRIDGE_XWAYLAND_COMPOSITOR") {
            // For measurements only: an existing private compositor (e.g. a
            // weston --backend=headless) instead of ours; fixed size then
            Ok(other) if !other.is_empty() => {
                crate::warning!(
                    "xwayland: on the compositor {other:?} (XWLBRIDGE_XWAYLAND_COMPOSITOR); the screen keeps its size"
                );
                wl_env = Some(("WAYLAND_DISPLAY", other, "WAYLAND_SOCKET"));
            }
            _ => {
                let (compositor, sock) = wlhost::Host::start(w, h)?;
                // -showwindows: the seat exists when Xwayland starts, as on
                // GNOME, so its devices are there from the start
                if server.config.showwindows {
                    match showwindows_seat(&compositor, (w, h)) {
                        Some(n) => {
                            crate::vlog!("xwayland: the seat is wl_seat {n} (xwayland-pointer:{n})")
                        }
                        None => crate::warning!("xwayland: the compositor made no seat"),
                    }
                }
                let fd = sock.as_raw_fd().to_string();
                wl_env = Some(("WAYLAND_SOCKET", fd, "WAYLAND_DISPLAY"));
                host = Some(compositor);
                wl_sock = Some(sock);
            }
        }
    }
    let sock_fd = wl_sock.as_ref().map(|s| s.as_raw_fd());
    let turn = xdisplay::turn();
    let mut numbers = xdisplay::Numbers::new(server.config.display, xdisplay::check_free);
    let (child, display, door) = loop {
        // -displayfd: the server writes its number once ready
        let mut fds = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let wr_fd = wr.as_raw_fd();
        let mut cmd = Command::new(program);
        crate::childenv::pin_x11(&mut cmd);
        if let Some((set, value, unset)) = &wl_env {
            // On our compositor only: WAYLAND_SOCKET wins over WAYLAND_DISPLAY
            // in libwayland, and both of the user's are dropped so nothing can
            // reach the desktop's compositor; no libei socket either (rootful
            // Xwayland handles XTest itself). An Xwayland that didn't get its
            // display hasn't touched the socket (dix/main.c makes the
            // listeners first), so the next one can have it.
            cmd.env_remove("LIBEI_SOCKET")
                .env(set, value)
                .env_remove(unset);
        }
        unsafe {
            cmd.pre_exec(move || {
                // the write end (and Xwayland's compositor socket) must survive
                // exec; and the server must not outlive us
                libc::fcntl(wr_fd, libc::F_SETFD, 0);
                if let Some(fd) = sock_fd {
                    libc::fcntl(fd, libc::F_SETFD, 0);
                }
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        // nothing that takes time may come between this and the X server: who
        // starts on that number meanwhile, without an abstract socket, loses it
        let n = numbers.number()?;
        cmd.args(server_args(engine, n, wr_fd, &auth.file, &sock, (w, h)));
        let mut child = cmd.spawn().map_err(|e| {
            io::Error::new(e.kind(), format!("can't start {}: {e}", program.display()))
        })?;
        drop(wr);
        // our user's clients may come as soon as it listens (`admit`)
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
        let mut door = admit::Door::new(child.id(), &socket, &auth.cookie);
        match door.wait(rd) {
            Ok(display) => break (child, display, door),
            Err(e) => {
                stop_server(&mut child);
                numbers.failed(n, e)?;
                crate::log!("xvfb: the X server didn't get display :{n}; trying the next free one");
            }
        }
    };
    drop(turn);
    drop(wl_sock);
    ENGINE_PID.store(child.id(), Ordering::Relaxed);
    // from here on, a failure stops it again (and removes the directory)
    let mut engine = Engine {
        child,
        _a11y: None,
        _dir: dir,
        host,
    };
    // (asked now if it could not be before: the X server is not the process we
    // started, but one that a script of the user's runs, `-xserver`)
    let let_in = if door.let_in() {
        Ok(())
    } else {
        allow_own_user(display, &auth)
    };
    let xauthority = match let_in {
        Ok(()) => None,
        Err(e) => {
            crate::warning!(
                "xvfb: can't let our own user's X clients in without the cookie ({e}); \
                 they need XAUTHORITY={} (the wrapped command gets it)",
                auth.file.display()
            );
            Some(auth.file.clone())
        }
    };
    let mut a11y_bus = None;
    if server.config.a11ybus {
        match a11ybus::start(&engine._dir.0, display) {
            Ok(bus) => {
                crate::log!(
                    "xvfb: private accessibility bus for display :{display} at {}",
                    bus.address
                );
                let _ = A11Y_BUS.set(bus.address.clone());
                a11y_bus = Some(bus.address.clone());
                engine._a11y = Some(bus);
            }
            Err(e) => crate::warning!(
                "xvfb: no private accessibility bus ({e}); apps on display :{display} will \
                 register on the desktop's, where a screen reader follows windows nobody sees"
            ),
        }
    }
    crate::log!(
        "xvfb: {} serving display :{display} ({w}x{h}); X clients need the cookie{}",
        program.display(),
        if xauthority.is_none() {
            " or to run as this user (or root)"
        } else {
            ""
        }
    );
    *ENGINE.lock().unwrap_or_else(PoisonError::into_inner) = Some(engine);
    Ok(Started {
        display,
        auth,
        xauthority,
        a11y_bus,
    })
}

/// Lets clients running as our own user, and root, in without the cookie
/// ([`admit::entries`]), on a server that serves.
fn allow_own_user(display: u32, auth: &Auth) -> Result<(), AnyError> {
    let (conn, _) = connect(display, auth)?;
    for entry in admit::entries() {
        conn.change_hosts(
            HostMode::INSERT,
            Family::SERVER_INTERPRETED,
            entry.as_bytes(),
        )?
        .check()?;
    }
    // the hosts stay: with -noreset the server never resets its access list
    Ok(())
}

/// Removes the private directories (authority file, Xvnc's RFB socket) that
/// earlier bridges left in `dir`: a bridge killed outright (SIGKILL, the OOM
/// killer) can't remove its own, nor can a stop that cuts our startup short,
/// when Xvnc may still create its socket after we are gone. One is left alone
/// while a process with the pid in its name runs, or anything answers on its
/// socket.
fn remove_stale_private_dirs(dir: &Path) {
    remove_stale_private_dirs_with_liveness(dir, pid_gone);
}

/// [`remove_stale_private_dirs`], asking `gone` whether a pid is dead. The
/// tests supply their own answer so that a reused pid (or a fake one that
/// happens to name a live process) can't change what they test.
fn remove_stale_private_dirs_with_liveness(dir: &Path, gone: impl Fn(libc::pid_t) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("xwlbridge-"))
            .and_then(|n| n.rsplit_once('-'))
            .filter(|(_, rand)| rand.len() == 6)
            .and_then(|(pid, _)| pid.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let path = entry.path();
        // only a real directory of ours (never through a link)
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) || !gone(pid) {
            continue;
        }
        let sock = path.join(XVNC_SOCKET);
        if std::fs::symlink_metadata(&sock).is_ok()
            && std::os::unix::net::UnixStream::connect(&sock).is_ok()
        {
            continue;
        }
        crate::vlog!("xvfb: removing a stale engine directory {}", path.display());
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Whether no process with id `pid` exists (and it isn't ours).
fn pid_gone(pid: libc::pid_t) -> bool {
    if pid <= 0 || pid as u32 == std::process::id() {
        return false;
    }
    // SAFETY: signal 0 only checks for the process
    let r = unsafe { libc::kill(pid, 0) };
    r != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Removes the RFB sockets that bridges of earlier versions, which put Xvnc's
/// socket straight in the runtime directory named after their pid, left in
/// `dir` when killed outright (see [`remove_stale_private_dirs`] for today's).
/// One is left alone while a process with its pid runs, or anything answers on
/// it.
fn remove_stale_rfb_sockets(dir: &std::path::Path) {
    remove_stale_rfb_sockets_with_liveness(dir, pid_gone);
}

/// [`remove_stale_rfb_sockets`], asking `gone` whether a pid is dead; see
/// [`remove_stale_private_dirs_with_liveness`].
fn remove_stale_rfb_sockets_with_liveness(
    dir: &std::path::Path,
    gone: impl Fn(libc::pid_t) -> bool,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("xwlbridge-xvnc-"))
            .and_then(|n| n.strip_suffix(".sock"))
            .and_then(|n| n.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let path = entry.path();
        if stale_rfb_socket_with_liveness(&path, pid, &gone) {
            crate::vlog!("xvfb: removing a stale Xvnc socket {}", path.display());
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Whether the RFB socket at `path`, made for the bridge with process id
/// `pid`, is left over: that process is gone and nothing listens on it.
fn stale_rfb_socket_with_liveness(
    path: &std::path::Path,
    pid: libc::pid_t,
    gone: &impl Fn(libc::pid_t) -> bool,
) -> bool {
    use std::os::unix::fs::FileTypeExt;
    gone(pid)
        && std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
        && matches!(
            std::os::unix::net::UnixStream::connect(path),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused
        )
}

fn read_display(fd: OwnedFd) -> io::Result<u32> {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut pfd, 1, 15_000) } <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the X server didn't start",
        ));
    }
    let mut s = String::new();
    std::fs::File::from(fd).read_to_string(&mut s)?;
    s.trim().parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the X server didn't start (display {s:?})"),
        )
    })
}

/// One MIT-SHM segment, attached by us and the X server; it goes away once
/// both detach: the X server when it is told to or our connection closes, we
/// when this is dropped.
struct Shm {
    seg: u32,
    ptr: *mut u8,
    len: usize,
}

impl Shm {
    /// A new segment of `len` bytes, attached on both sides.
    fn attach(conn: &RustConnection, len: usize) -> Result<Shm, AnyError> {
        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600) };
        if shmid < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let ptr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) } as *mut u8;
        if ptr as isize == -1 {
            let e = io::Error::last_os_error();
            unsafe { libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut()) };
            return Err(e.into());
        }
        // ours from here: an error below detaches it again
        let mut shm = Shm { seg: 0, ptr, len };
        let attached = (|| -> Result<(), AnyError> {
            shm.seg = conn.generate_id()?;
            shm::attach(conn, shm.seg, shmid as u32, true)?;
            conn.sync()?;
            Ok(())
        })();
        // once both are attached it goes when both detach
        unsafe { libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut()) };
        attached.map(|()| shm)
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        unsafe { libc::shmdt(self.ptr.cast()) };
    }
}

/// A raw pointer motion not yet settled by its core event.
struct PendingMotion {
    /// Its place in the pairing with RECORD's reports, if RECORD is running.
    id: Option<u64>,
    /// Valuators 0 and 1 (each only if the event carries it): the position
    /// for an absolute move, the distance for a relative one.
    x: Option<i32>,
    y: Option<i32>,
    /// The same, as the client sent them (what RECORD reports).
    raw_x: Option<i32>,
    raw_y: Option<i32>,
    /// Its server time (its core event has the same) and whether it goes to
    /// the desktop (see `attrib`).
    time: u32,
    forward: bool,
}

/// What decides whether injected input is the desktop's (see [`attrib`]).
#[derive(Default)]
struct Target {
    own_base: u32,
    own_mask: u32,
    /// The XTest devices' ids (raw events from other devices aren't injected).
    xtest_devices: Vec<u16>,
    /// -engine xwayland -showwindows: the registry name of the wlhost seat's
    /// wl_seat (the `N` of `xwayland-pointer:N`), and that seat's slave
    /// devices: their raw events are the desktop's own input, never sent
    /// back to it (see `seatwiring`).
    seat_name: Option<u32>,
    seat_devices: Vec<u16>,
    /// The seat's raw button releases dropped (for the log and the tests).
    seat_releases_dropped: u64,
    /// Another client has the pointer / the keyboard grabbed.
    pointer_grabbed: bool,
    keyboard_grabbed: bool,
    /// The X focus is on a window below the root (another client's: ours
    /// never take it), as the root's focus events say: they come in server
    /// order with the raw events, so a key is judged by the focus it was
    /// made under, not by where a client that changes the focus right after
    /// its key has put it by the time we ask.
    focus_inferior: bool,
    /// -showwindows / -reverseinput: the X focus is on the agent's own
    /// keyboard window (`kfocus`), as that window's focus events say. The
    /// root's events only tell that some window below it has the focus;
    /// this one is ours, so a key then reaches no other client's window.
    focus_ours: bool,
    /// Clients whose input stayed here, and why (logged once each).
    dropped: std::collections::HashSet<(u32, String, String)>,
    /// The last of the reverse thread's switches to the core keyboard whose
    /// routed keys were logged (`routed_key`).
    routed_logged: u64,
    unattributed: u64,
    stats: AttribStats,
}

/// What attribution costs the agent's loop, logged now and then (-verbose).
#[derive(Default)]
struct AttribStats {
    events: u64,
    /// Events whose request hadn't arrived yet (a marker was sent).
    marked: u64,
    /// Time to find the request: <=0.1, <=1, <=5, <=20, >20 ms.
    wait_hist: [u64; 5],
    wait_max: Duration,
    /// Time spent asking the X server where an `Other` client's event goes.
    judged: u64,
    judge_max: Duration,
    logged: u64,
    last_log: Option<Instant>,
}

impl AttribStats {
    fn waited(&mut self, d: Duration, marked: bool) {
        self.events += 1;
        self.marked += u64::from(marked);
        let ms = d.as_secs_f64() * 1000.0;
        let i = [0.1, 1.0, 5.0, 20.0]
            .iter()
            .position(|&b| ms <= b)
            .unwrap_or(4);
        self.wait_hist[i] += 1;
        self.wait_max = self.wait_max.max(d);
    }

    fn judged(&mut self, d: Duration) {
        self.judged += 1;
        self.judge_max = self.judge_max.max(d);
    }

    /// A summary, at most every 10 s and only if anything happened.
    fn report(&mut self) {
        if self.events == self.logged
            || self
                .last_log
                .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
        {
            return;
        }
        crate::vlog!(
            "xvfb: attribution: {} injected events, {} waited for RECORD; wait <=0.1/1/5/20/>20 ms: {:?}, max {:.2} ms; \
             {} judged by target, max {:.2} ms",
            self.events,
            self.marked,
            self.wait_hist,
            self.wait_max.as_secs_f64() * 1000.0,
            self.judged,
            self.judge_max.as_secs_f64() * 1000.0
        );
        self.logged = self.events;
        self.last_log = Some(Instant::now());
    }
}

impl Target {
    fn ours(&self, id: u32) -> bool {
        id & !self.own_mask == self.own_base
    }

    /// The root's focus event with `detail` (`focus_in`: FocusIn, else
    /// FocusOut), mode Normal or WhileGrabbed: where the X focus now is.
    /// A FocusIn on the root says where it arrived: below the root (Virtual,
    /// NonlinearVirtual: an inferior has it), or the root, PointerRoot or None
    /// (Inferior, Nonlinear, PointerRoot, None, Pointer). A FocusOut with
    /// Inferior is the focus going from the root itself to a window below it
    /// (the root gets no FocusIn then); other FocusOuts are followed by a
    /// FocusIn that settles it. A move between two windows below the root
    /// sends the root nothing, and changes nothing here either.
    fn focus_event(&mut self, focus_in: bool, detail: NotifyDetail) {
        if focus_in {
            self.focus_inferior = matches!(
                detail,
                NotifyDetail::VIRTUAL | NotifyDetail::NONLINEAR_VIRTUAL
            );
        } else if detail == NotifyDetail::INFERIOR {
            self.focus_inferior = true;
        }
    }

    /// A raw key event (`press` or release) of `kc` from an XTest keyboard:
    /// whether the -showwindows thread typed it on the core keyboard, for an
    /// X client's grab of that keyboard (`reverse::coreroute`). Such a key is
    /// the desktop's own: forwarding it would echo, and the echo comes back
    /// through the bridge's own surface. The ledger's entry is used up;
    /// logged once per grab.
    fn routed_key(&mut self, routed: &reverse::coreroute::Routed, press: bool, kc: u8) -> bool {
        let Some(grab) = routed.take(kc, press) else {
            return false;
        };
        if grab != self.routed_logged {
            self.routed_logged = grab;
            crate::log!(
                "xvfb: the desktop's keys for an X client's grab of the core keyboard stay on this \
                 display (switch {grab}): they are the desktop's own"
            );
        }
        true
    }

    /// A focus event on the agent's own keyboard window (-showwindows,
    /// -reverseinput). Grab and Ungrab are keyboard grabs (see
    /// `keyboard_grabbed`), and Pointer details are about the window under
    /// the pointer, not the focus: neither moves the focus.
    fn own_focus_event(&mut self, focus_in: bool, mode: NotifyMode, detail: NotifyDetail) {
        if matches!(mode, NotifyMode::NORMAL | NotifyMode::WHILE_GRABBED)
            && detail != NotifyDetail::POINTER
        {
            self.focus_ours = focus_in;
        }
    }
}

/// What [`Agent::forward`] does with an injected event before its client's
/// class is looked at: `Some(false)` for a desktop key the -showwindows thread
/// typed on the core keyboard for an X client's grab of it (`routed`; it stays
/// here whatever RECORD says, or does not say, about it); `Some(true)` for an
/// event RECORD paired with no request (forwarded, as an engine-side tool's);
/// `None`: the client's class decides.
fn first_verdict(routed: bool, fake: Option<&attrib::Fake>) -> Option<bool> {
    if routed {
        Some(false)
    } else if fake.is_none() {
        Some(true)
    } else {
        None
    }
}

/// The master keyboards whose X bells ring the desktop's bell (XKB device
/// ids).
///
/// The X server rings a client's bell (a core Bell, or an XkbBell on
/// XkbUseCoreKbd) on the keyboard paired with that client's ClientPointer,
/// and XKB reports it as a BellNotify only to the clients that selected bells
/// on that very keyboard. A client with no window rings on the virtual core
/// keyboard. -showwindows gives every client with a top-level the reverse
/// master (`reverse::adopt_at_create`), so those clients ring on its keyboard.
/// On GNOME's Xwayland every client is on the core keyboard, where mutter
/// listens: listening on both keyboards here hears the same bells. A bell
/// rings on one master keyboard (and its slaves, which nobody selects here),
/// so one BellNotify from a keyboard listed here is one bell. Each keyboard
/// is listed once.
#[derive(Debug, Default, PartialEq)]
struct BellKeyboards(Vec<u8>);

impl BellKeyboards {
    /// The core keyboard and the reverse master's, each once.
    fn new(core: Option<u8>, reverse: Option<u8>) -> BellKeyboards {
        let mut keyboards: Vec<u8> = core.into_iter().collect();
        if let Some(r) = reverse.filter(|r| !keyboards.contains(r)) {
            keyboards.push(r);
        }
        BellKeyboards(keyboards)
    }

    /// Whether a BellNotify rings the desktop's bell: every one from a listed
    /// keyboard, including bells rung for the event only (XkbBellEvent). A
    /// client rings those so that a bell listener plays the sound instead of
    /// the server; mutter is that listener on GNOME's Xwayland and rings
    /// them all.
    fn rings(&self, e: &xkb::BellNotifyEvent) -> bool {
        self.0.contains(&e.device_id)
    }
}

/// Asks the engine's X server for its bells (XKB BellNotify) on the core
/// keyboard and, with -showwindows or -reverseinput, on the reverse master's
/// `reverse` (see [`BellKeyboards`]). Returns the keyboards that were
/// selected. Without XKB (every stock engine has it) bells stay silent.
///
/// Changed keysyms are selected with them: from a client's first XKB request
/// on, the X server tells it of a changed mapping (the core `MappingNotify`
/// that [`Agent::read_mapping`] waits for, too) only if it asked, so without
/// this a keysym that a client puts on a spare keycode was never typed.
fn select_bells(conn: &RustConnection, reverse: Option<u16>) -> BellKeyboards {
    use x11rb::protocol::xkb::ConnectionExt as _;
    let supported = conn
        .xkb_use_extension(1, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.supported);
    if !supported {
        crate::vlog!("xvfb: no XKB on the engine display: X bells stay silent");
        return BellKeyboards::default();
    }
    // The core keyboard of this connection is the virtual core keyboard: the
    // reverse thread adopts a client at its first non-override-redirect
    // top-level, and this connection has made none yet.
    let core = match conn
        .xkb_get_state(xkb::ID::USE_CORE_KBD.into())
        .map_err(AnyError::from)
        .and_then(|c| c.reply().map_err(AnyError::from))
    {
        Ok(state) => Some(state.device_id),
        Err(e) => {
            crate::warning!(
                "xvfb: can't read the core keyboard ({e}): bells of X clients without a window stay silent"
            );
            None
        }
    };
    let reverse = reverse.and_then(|k| u8::try_from(k).ok());
    if core.is_some() && core == reverse {
        crate::warning!(
            "xvfb: the agent's core keyboard is the reverse master's: bells of X clients without a window stay silent"
        );
    }
    let mut selected = Vec::new();
    for &keyboard in &BellKeyboards::new(core, reverse).0 {
        match conn
            .xkb_select_events(
                keyboard.into(),
                xkb::EventType::from(0u16),
                xkb::EventType::BELL_NOTIFY | xkb::EventType::MAP_NOTIFY,
                xkb::MapPart::KEY_SYMS,
                xkb::MapPart::KEY_SYMS,
                &xkb::SelectEventsAux::new(),
            )
            .map_err(AnyError::from)
            .and_then(|c| c.check().map_err(AnyError::from))
        {
            Ok(()) => selected.push(keyboard),
            Err(e) => crate::warning!("xvfb: can't select X bells on keyboard {keyboard}: {e}"),
        }
    }
    crate::vlog!(
        "xvfb: X bells ring the desktop's bell from keyboards {selected:?} (core {core:?}, reverse master {reverse:?})"
    );
    BellKeyboards(selected)
}

/// The XTest slave devices: their raw events are injected input.
fn xtest_devices(conn: &RustConnection) -> Result<Vec<u16>, AnyError> {
    let infos = conn
        .xinput_xi_query_device(xinput::Device::ALL)?
        .reply()?
        .infos;
    Ok(infos
        .iter()
        .filter(|d| d.name.windows(5).any(|w| w == b"XTEST"))
        .map(|d| d.deviceid)
        .collect())
}

/// What an injected raw event is matched on.
fn raw_sig(
    type_: u8,
    detail: u32,
    time: u32,
    mask: &[u32],
    values: &[xinput::Fp3232],
    raw: &[xinput::Fp3232],
) -> attrib::Sig {
    let both = |(x, y): (Option<i32>, Option<i32>)| x.zip(y);
    attrib::Sig {
        type_,
        detail: detail as u8,
        time,
        xy: both(first_two_valuators(mask, values)),
        xy_raw: both(first_two_valuators(mask, raw)),
    }
}

/// Whether the release `sig` that the reverse master had can be a desktop
/// driver's, of a key or button that is down on the core devices
/// (`Agent::driver_let_go`). `in_its_window`: the desktop's button is down in
/// a window of such a program's own.
fn may_be_a_drivers(
    input: &crate::bridge::input::Input,
    in_its_window: bool,
    sig: &attrib::Sig,
) -> bool {
    in_its_window
        && match sig.type_ {
            KEY_RELEASE => input.holds(AGENT_CLIENT, sig.detail),
            _ => input.holds_button(AGENT_CLIENT, sig.detail),
        }
}

/// Valuators 0 and 1 of an XI2 raw event, each if present.
fn first_two_valuators(mask: &[u32], values: &[xinput::Fp3232]) -> (Option<i32>, Option<i32>) {
    let (mut x, mut y) = (None, None);
    let mut values = values.iter();
    for bit in 0..mask.len() * 32 {
        if mask[bit / 32] & (1 << (bit % 32)) == 0 {
            continue;
        }
        let Some(v) = values.next() else { break };
        match bit {
            0 => x = Some(v.integral),
            1 => y = Some(v.integral),
            _ => break,
        }
    }
    (x, y)
}

/// Millimetres for `px` pixels at 96 dpi.
fn mm(px: u16) -> u32 {
    u32::from(px) * 254 / 960
}

/// Runs the agent on its own thread for the life of the process, replacing it
/// when it stops while the X server lives on; once the X server is gone (or
/// agents keep failing) the process ends, see [`crate::shutdown`].
pub fn spawn_agent(server: Arc<Server>, display: u32, auth: Auth) {
    // the clipboard relay outlives agents (it is a client of the X server and
    // of the desktop's Xwayland, nothing of the agent's): connected before the
    // first agent watches who connects, so it never counts as a client that
    // starts a session
    if let Some(desk) = server.xwayland_clip.clone() {
        match connect(display, &auth) {
            Ok(c) => xrelay::spawn(server.clone(), c, desk),
            Err(e) => crate::warning!("xvfb: no clipboard relay: {e}"),
        }
    }
    if server.config.showwindows {
        wmfacts::follow();
    }
    let spawned = std::thread::Builder::new()
        .name("xvfb-agent".into())
        .spawn(move || supervise(server, display, auth));
    if let Err(e) = spawned {
        crate::warning!("xvfb: can't start the agent thread: {e}");
        stop();
        crate::shutdown(crate::EXIT_ENGINE_LOST);
    }
}

/// The agent's recent failures, for deciding whether another one is worth
/// starting.
#[derive(Default)]
struct Failures(VecDeque<Instant>);

impl Failures {
    /// Counts a failure at `now`; whether a new agent may still be started
    /// (no more than [`AGENT_RESTARTS`] failures within [`AGENT_RESTART_WINDOW`]).
    fn record(&mut self, now: Instant) -> bool {
        self.0
            .retain(|t| now.duration_since(*t) < AGENT_RESTART_WINDOW);
        self.0.push_back(now);
        self.0.len() <= AGENT_RESTARTS
    }
}

fn supervise(server: Arc<Server>, display: u32, auth: Auth) {
    let mut failures = Failures::default();
    let mut restart = false;
    loop {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // undoes whatever this agent installs, however it ends: an error
            // here, a panic, or a failure part way through Agent::new
            let _teardown = Teardown(server.clone());
            let mut agent = Agent::new(server.clone(), display, auth.clone())?;
            // the X tray, shown on the desktop (kept for as long as this agent runs)
            let _tray = (server.config.showwindows && server.config.tray()).then(|| {
                // the reverse master device: the tray's clicks are XTest on it, so they reach the icons
                let tray = tray::start(
                    display,
                    auth.clone(),
                    agent.reverse.as_ref().map(|d| d.pointer),
                );
                if tray.is_some() {
                    crate::log!("-showwindows: the X system tray is shown on the desktop");
                }
                tray
            });
            if let Some(devs) = agent.reverse.as_ref().filter(|_| server.config.showwindows) {
                // one reverse thread for the process: it outlives agent restarts
                // (the master device stays, and the thread re-reads windows)
                let groups = server.clone();
                reverse::spawn_once(
                    display,
                    devs.clone(),
                    auth.clone(),
                    server.config.showscreen,
                    !server.config.nodecorations,
                    server.config.windowbuttons.clone(),
                    server.config.hidpi() && !server.config.showscreen,
                    server.config.desktopfiles,
                    // the engine's event clock: Xwayland forces CLOCK_MONOTONIC
                    server.config.engine == EngineType::Xwayland,
                    server.config.xtest_rules(),
                    Box::new(move |g| groups.desktop_group.report(g)),
                );
            }
            if restart {
                // the old agent's clients may have left keys down in the X
                // server that nobody will release now; the desktop side was
                // released when it stopped
                agent.release_orphaned_input()?;
            }
            let ran = agent.run();
            // its connection is gone (killed, or the X server dropped it), or
            // goes with it: the X server gives its slot to the next client to
            // connect, which is no part of the bridge
            agent.published.retire();
            ran
        }));
        if stopping() {
            // we are exiting and took the X server down ourselves, or were
            // asked to stop (a service manager may signal the X server along
            // with us): no failure, and nothing to restart
            crate::vlog!("xvfb: agent stopped with the X server");
            return;
        }
        match result {
            Ok(Ok(())) => crate::warning!("xvfb: agent stopped"),
            Ok(Err(e)) => crate::warning!("xvfb: agent stopped: {e}"),
            Err(_) => crate::warning!("xvfb: agent panicked"),
        }
        if engine_lost() {
            crate::warning!("xvfb: the X server is gone; exiting");
            break;
        }
        if stopping() {
            return;
        }
        if !failures.record(Instant::now()) {
            crate::warning!(
                "xvfb: the agent stopped {} times in {}s; exiting",
                failures.0.len(),
                AGENT_RESTART_WINDOW.as_secs()
            );
            break;
        }
        std::thread::sleep(AGENT_RESTART_DELAY);
        if stopping() {
            return;
        }
        if engine_lost() {
            crate::warning!("xvfb: the X server is gone; exiting");
            break;
        }
        if stopping() {
            return;
        }
        crate::log!("xvfb: restarting the agent");
        restart = true;
    }
    if stopping() {
        return;
    }
    stop();
    crate::shutdown(crate::EXIT_ENGINE_LOST);
}

/// Whether we are on our way out: we stopped the X server ourselves, or a
/// stop was asked for. The X server and the agent going down are then
/// expected.
fn stopping() -> bool {
    STOPPING.load(Ordering::SeqCst) || crate::stop_requested()
}

/// Whether the X server [`start`] started has gone away by itself (not stopped
/// by us, nor explained by a stop that was asked for): for main, once the
/// wrapped command has ended. An X client exits as soon as its display goes
/// (x11vnc with 3, most with 0), often before the agent's supervisor has
/// waited out [`ENGINE_LOSS_SETTLE`] and called it a loss, and main must not
/// then take the command's own status for the cause.
pub fn lost_by_itself() -> bool {
    let started = ENGINE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some();
    started && !stopping() && engine_lost()
}

/// Whether the X server has gone away by itself. A service manager stopping
/// us may signal it along with us (systemd's default `KillMode`, which sends
/// SIGTERM to every process of the service, us first), so when it has gone,
/// our own signal gets a moment to be seen before this counts as a loss.
fn engine_lost() -> bool {
    if engine_running() {
        return false;
    }
    std::thread::sleep(ENGINE_LOSS_SETTLE);
    !stopping()
}

/// Undoes what an agent installed in the process-wide state, when it is
/// dropped (the agent stopped, by error or panic): nothing it forwarded stays
/// pressed on the desktop, it no longer counts as a watcher (so the desktop
/// session can end), and nothing calls its wake-ups any more.
struct Teardown(Arc<Server>);

impl Drop for Teardown {
    fn drop(&mut self) {
        let server = &self.0;
        server.input.release_client(AGENT_CLIENT);
        server.damage.clear_external();
        server.clipboard.clear_watcher();
        server.cursor.clear_notify();
        server.keymap_notify.clear();
    }
}

/// The RECORD thread's connection, shut down to end that thread when the
/// agent goes.
struct RecordStop {
    sock: OwnedFd,
    stop: Arc<AtomicBool>,
}

impl Drop for RecordStop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        unsafe { libc::shutdown(self.sock.as_raw_fd(), libc::SHUT_RDWR) };
    }
}

type AnyError = Box<dyn std::error::Error + Send + Sync>;

struct Agent {
    server: Arc<Server>,
    display: u32,
    auth: Auth,
    conn: RustConnection,
    root: Window,
    /// Where the desktop is drawn: the root, or (without Composite) a window
    /// kept topmost.
    mirror: Window,
    gc: u32,
    width: u16,
    height: u16,
    /// The refresh (mHz) the one RandR output states: the desktop's primary
    /// monitor's (Xvnc; it starts with its own ~60 Hz mode).
    refresh_mhz: u32,
    shm: Shm,
    /// What wakes our poll: the backend's thread on new damage, the RECORD
    /// thread, the clipboard and cursor. Shared with the closures they hold,
    /// so it stays open as long as any of them can still write to it (they may
    /// outlive us).
    wake: Arc<OwnedFd>,
    damage_atom: u32,
    own_base: u32,
    /// `own_base`, published for the -showwindows thread (see [`AGENT_BASE`]).
    published: AgentBase,
    clients: Vec<u32>,
    watching: bool,
    /// A client other than us holds a DAMAGE object.
    damage_watching: bool,
    /// When a client last read the root's pixels (from the RECORD thread).
    root_reads: Arc<AtomicU64>,
    /// The keymap generation last uploaded.
    keymap_gen: u64,
    /// After a failed upload: of which generation, when to try again, and
    /// the delay used.
    keymap_retry: Option<(u64, Instant, Duration)>,
    /// `-reverseinput` without `-showwindows`: the desktop's keymap and
    /// layout on the reverse keyboards, apart from the core keyboard's upload
    /// (`reverse::keymap::ReverseInput`).
    reverse_input: reverse::keymap::ReverseInput,
    /// The window on top of everything: the mirror, or (with Composite) an
    /// input-only shield, so that pointer input reaches no other client's
    /// (offscreen, so invisible) window.
    top: Window,
    /// Where the X server's pointer is as of the events handled so far — not
    /// where it is now: a client's next move may already have been processed
    /// when we get to its click.
    pos: Option<(i16, i16)>,
    /// Whether `pos` moved since the desktop was told.
    pos_dirty: bool,
    /// A raw motion whose core event (the server's word on where the pointer
    /// went) hasn't come yet; see motion.rs.
    pending: Option<PendingMotion>,
    /// The X screen's monitors: a move of the X server's own, as one goes
    /// away, is no client's.
    screens: screenmove::ScreenMoves,
    /// XTest moves RECORD saw, and the agent's pairing of them with raw motion.
    motions: Arc<motion::MotionLog>,
    pairing: motion::Pairing,
    /// Which client each injected event came from (filled by the RECORD
    /// thread), and what is known about where input goes now.
    ledger: Arc<attrib::Ledger>,
    target: Target,
    /// XWLBRIDGE_XVFB_DEBUG: log every event and where the pointer is sent.
    debug: bool,
    /// What departed clients left held to release at once, from the RECORD
    /// thread.
    releases: Receiver<Vec<record::Release>>,
    /// Who holds what (kept by the RECORD thread): what lingers is released
    /// from here once it is due.
    holds: Arc<Mutex<record::Holds>>,
    /// Whether that thread is running; without it, see `release_orphaned_input`.
    recording: Arc<AtomicBool>,
    /// The clipboard bridge, unless it couldn't be set up.
    clip: Option<clip::Clip>,
    /// The desktop's cursor sprite as the X server's cursor, unless it
    /// couldn't be set up.
    cursor: Option<cursor::CursorSync>,
    /// Whether the X server can change its screen size (Xvnc, Xwayland; Xvfb can't).
    resizable: bool,
    /// Xwayland's compositor, which resizes the screen (RandR can't there).
    resizer: Option<wlhost::Resizer>,
    /// The last size asked of it that it did not take (not asked again).
    refused: Option<(u16, u16)>,
    /// Xvfb's size, which clients may shrink but nothing can grow back past.
    fixed: (u16, u16),
    /// The desktop's primary output as last seen (`primary_to_set`), when
    /// it named one.
    primary: u32,
    /// Whether RandR 1.5 (monitors, screen change events) is there.
    randr15: bool,
    /// The desktop's outputs as last given to RandR: name, geometry and
    /// whether each is the desktop's primary.
    monitors: Vec<Monitor>,
    /// RandR monitors we created, to delete when the layout changes.
    monitor_atoms: Vec<u32>,
    /// Whether Xvnc takes its output layout from our RFB `SetDesktopSize`
    /// (one output per desktop monitor), rather than the fallback one-output
    /// model (`-engine xvfb`, or an Xvnc that refused the layout).
    rfb_layout: bool,
    /// Our own RFB layout change is being read back: a root size change that
    /// follows it is not a client's resize.
    layout_ours: bool,
    /// Xvnc's private RFB socket (the one `start` gave it), for the layout
    /// requests in [`rfb`].
    rfb_socket: PathBuf,
    /// The connection the last layout was asked on: Xvnc's frame clock, which
    /// the clients' Present waits for, runs for it ([`rfb::Viewer`]).
    rfb_viewer: Option<rfb::Viewer>,
    /// The desktop monitor each RandR output carries (set with the RandR 1.5
    /// monitors; used to tell an emulated output from a real one).
    monitor_outputs: Vec<u32>,
    /// Each monitor's output and rectangle (a desktop monitor each RandR
    /// output carries), and each monitor's connector: what
    /// [`Self::follow_primary`] needs to move the primary without rebuilding
    /// the RandR 1.5 monitors.
    monitor_rects: Vec<Option<MonitorCrtc>>,
    monitor_names: Vec<Vec<u8>>,
    /// The desktop's primary moved before Xvnc's outputs existed (its layout
    /// was being written): [`Self::follow_primary`] runs once they are there.
    primary_pending: bool,
    /// The bounded tries of [`Self::follow_primary`].
    primary_follow: PrimaryFollow,
    /// The last primary follow was left alone because several outputs share
    /// the desktop primary monitor's rectangle (said once, not per sync).
    primary_mirrored: bool,
    /// The CRTC state that is the desktop's (before any client mode change),
    /// per CRTC: the mode to restore on leave.
    crtc_state: HashMap<u32, CrtcSnap>,
    /// Mode changes being emulated, per output/CRTC.
    emulated: Vec<EmulatedMode>,
    /// `_NET_WM_STATE` and `_NET_WM_STATE_FULLSCREEN` on the engine display.
    net_wm_state_atom: u32,
    fullscreen_atom: u32,
    /// `_XWLBRIDGE_EMULATED_MODE` on a fullscreen window: the monitor it is
    /// shown on and the client's mode, for -showwindows' presentation.
    emulated_mode_atom: u32,
    warned_fixed: bool,
    /// Ends the RECORD thread when we go.
    _record: Option<RecordStop>,
    /// The X server's keyboard mapping as last read: keysyms per keycode and
    /// the keysyms from keycode 8 on.
    x_map: (u8, Vec<u32>),
    /// Keys on spare keycodes, typed through the compositor's keyboard.
    synth: crate::bridge::keymap::Synth,
    /// Resizes by other clients handed to the backend (`-dynres`), answered
    /// from a helper thread, one at a time.
    dynres_results: (mpsc::Sender<DynresResult>, Receiver<DynresResult>),
    /// The size asked for and not answered yet: meanwhile the desktop still
    /// has its old size, which the screen must not follow.
    dynres_out: Option<(u16, u16)>,
    /// The newest size a client set, and when, not asked for yet: once it has
    /// stood for [`DEBOUNCE`] and nothing is out, it is; sizes it replaced (a
    /// burst of resizes, as when a viewer window is dragged) are dropped.
    dynres_next: Option<DynresNext>,
    /// When to bring the screen in line with the desktop after other
    /// clients' RandR changes (see [`SETTLE`]).
    settle_at: Option<Instant>,
    /// With -showwindows or -reverseinput: the master device the desktop's
    /// own input on this display's windows comes through, which must not
    /// echo back to the desktop.
    reverse: Option<reverse::Devices>,
    /// Raw events from that master, not forwarded.
    reverse_ignored: u64,
    /// With -showwindows or -reverseinput: the window the core keyboard is
    /// focused on, so it types into no X window (the input shield's job for
    /// the keyboard).
    kfocus: Option<Window>,
    /// With them: the core pointer's sprite window, published while we hold
    /// the core pointer (`crossing::CORE_SPRITE`).
    sprite_held: Option<SpriteHeld>,
    /// With them: parks the core pointer's `PointerWindows` entry on the
    /// root again whenever its sprite changes window (`crossing::Park`).
    park: Option<crossing::Park>,
    /// The keyboards whose bells ring the desktop's bell.
    bells: BellKeyboards,
}

// the shm mapping is only touched from the agent's own thread
unsafe impl Send for Agent {}

impl Agent {
    fn new(server: Arc<Server>, display: u32, auth: Auth) -> Result<Agent, AnyError> {
        let server_engine = server.config.engine;
        let rfb_socket = auth
            .file
            .parent()
            .unwrap_or(Path::new("."))
            .join(XVNC_SOCKET);
        let (conn, screen) = connect(display, &auth)?;
        let s = &conn.setup().roots[screen];
        let (root, width, height) = (s.root, s.width_in_pixels, s.height_in_pixels);
        let own_base = conn.setup().resource_id_base;
        let own_mask = conn.setup().resource_id_mask;
        // before the first window of ours (the reverse thread may be running:
        // this agent replaces one that stopped)
        let mut published = AgentBase::publish(own_base);
        crate::vlog!("xvfb: the agent is X client {own_base:#x}");

        // MIT-SHM: one segment the size of the screen
        shm::query_version(&conn)?.reply()?;
        let shm = Shm::attach(&conn, width as usize * height as usize * 4)?;

        // Every other client's window goes offscreen; the desktop is drawn on
        // the root, which nothing else then paints.
        let composited = composite::query_version(&conn, 0, 4)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
            && composite::redirect_subwindows(&conn, root, composite::Redirect::MANUAL)
                .ok()
                .and_then(|c| c.check().ok())
                .is_some();
        let (mirror, top) = if composited {
            conn.change_window_attributes(
                root,
                &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                    .background_pixmap(x11rb::NONE)
                    // focus: to see the keyboard grabbed (see `attrib`)
                    .event_mask(root_events()),
            )?;
            let shield = conn.generate_id()?;
            conn.create_window(
                0,
                shield,
                root,
                0,
                0,
                width,
                height,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new()
                    .override_redirect(1)
                    // crossing: to see the pointer grabbed (see `attrib`)
                    .event_mask(
                        EventMask::POINTER_MOTION
                            | EventMask::ENTER_WINDOW
                            | EventMask::LEAVE_WINDOW,
                    ),
            )?;
            // -showwindows / -reverseinput: shown windows (or a desktop-side
            // proxy's reverse pointer) must reach this display's windows, so
            // the shield (which takes every device's input) stays down and
            // the core pointer is grabbed instead (see below)
            if !(server.config.showwindows || server.config.reverseinput) {
                conn.map_window(shield)?;
            }
            (root, shield)
        } else {
            crate::warning!(
                "xvfb: can't redirect windows offscreen (no Composite, or another \
                 compositing manager); other clients' windows may cover the desktop"
            );
            let m = Self::create_mirror(&conn, s, width, height)?;
            (m, m)
        };
        if server_engine == EngineType::Xwayland && composited {
            Self::stop_xwayland_commits(&conn, root);
        }
        let resizer = engine_resizer();
        let gc = conn.generate_id()?;
        conn.create_gc(gc, mirror, &CreateGCAux::new())?;

        // input the clients inject, as raw events from every device
        conn.xinput_xi_query_version(2, 2)?.reply()?;
        conn.xinput_xi_select_events(
            root,
            &[
                xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![
                        xinput::XIEventMask::RAW_KEY_PRESS
                            | xinput::XIEventMask::RAW_KEY_RELEASE
                            | xinput::XIEventMask::RAW_BUTTON_PRESS
                            | xinput::XIEventMask::RAW_BUTTON_RELEASE
                            | xinput::XIEventMask::RAW_MOTION,
                    ],
                },
                // devices coming and going (a new master brings its own
                // XTest devices): see `xtest_devices`
                xinput::EventMask {
                    deviceid: xinput::Device::ALL.into(),
                    mask: vec![xinput::XIEventMask::HIERARCHY],
                },
            ],
        )?;
        let mut reverse = None;
        let mut kfocus = None;
        let mut sprite_held = None;
        let mut park = None;
        // -showwindows shows this display's windows on the desktop, which
        // needs the reverse master; -reverseinput sets up only the master
        // (for a desktop-side proxy, tools/x11-a11y-proxy)
        let want_reverse = server.config.showwindows || server.config.reverseinput;
        let flag = if server.config.showwindows {
            "-showwindows"
        } else {
            "-reverseinput"
        };
        if want_reverse && !composited {
            if server.config.showwindows {
                crate::warning!(
                    "-showwindows needs Composite on the X server; not showing windows"
                );
            } else {
                crate::warning!(
                    "xvfb: -reverseinput needs Composite on the X server; the input shield stays"
                );
            }
        } else if want_reverse {
            match Self::setup_reverse(&conn, root) {
                Ok((devs, focus)) => {
                    crate::log!(
                        "xvfb: {flag}: reverse input on master {:?} (pointer {}, keyboard {}); the core pointer is \
                         grabbed and the core keyboard focused away from every X window",
                        reverse::MASTER_NAME,
                        devs.pointer,
                        devs.keyboard
                    );
                    reverse = Some(devs);
                    kfocus = Some(focus);
                    published.publish_focus(focus);
                    sprite_held = Some(SpriteHeld::grabbed(&conn, root));
                    park = Some(crossing::Park::new(
                        &conn,
                        root,
                        focus,
                        Self::core_grab_mask(),
                    ));
                }
                Err(e) => {
                    if server.config.showwindows {
                        crate::warning!("-showwindows: can't set up ({e}); not showing windows");
                    } else {
                        crate::warning!(
                            "xvfb: -reverseinput: can't set up ({e}); the input shield stays"
                        );
                    }
                    conn.map_window(top)?;
                }
            }
        }
        // the X bell: XKB reports every bell (a core Bell or an XkbBell) as
        // BellNotify on the keyboard it rang on; Xvfb and Xvnc have no
        // speaker, so it rings the desktop's system bell instead. Clients
        // with a shown window ring on the reverse master's keyboard, so it is
        // selected too (see `BellKeyboards`).
        let bells = select_bells(&conn, reverse.as_ref().map(|d| d.keyboard));
        // -a11ybus: where this display's apps find their accessibility bus
        if let Some(addr) = A11Y_BUS.get() {
            let atom = conn.intern_atom(false, b"AT_SPI_BUS")?.reply()?.atom;
            conn.change_property8(
                x11rb::protocol::xproto::PropMode::REPLACE,
                root,
                atom,
                x11rb::protocol::xproto::AtomEnum::STRING,
                addr.as_bytes(),
            )?;
        }
        res::query_version(&conn, 1, 2)?.reply()?;
        // Xorg registers damage objects under this resource-type name
        let damage_atom = conn.intern_atom(false, b"DamageExt")?.reply()?.atom;
        let net_wm_state_atom = conn.intern_atom(false, b"_NET_WM_STATE")?.reply()?.atom;
        let fullscreen_atom = conn
            .intern_atom(false, b"_NET_WM_STATE_FULLSCREEN")?
            .reply()?
            .atom;
        let emulated_mode_atom = conn
            .intern_atom(false, b"_XWLBRIDGE_EMULATED_MODE")?
            .reply()?
            .atom;
        conn.flush()?;

        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(raw) });
        // The backend thread wakes us when it adds damage, and others below.
        // Each holds the eventfd itself: they can call this after we are gone
        // (a call already under way when we stop), and a bare fd number would
        // by then be closed, or reused by some unrelated pipe or socket that
        // the 8 bytes would land in.
        let poke = {
            let wake = wake.clone();
            move || {
                let one: u64 = 1;
                unsafe { libc::write(wake.as_raw_fd(), (&one as *const u64).cast(), 8) };
            }
        };
        server
            .damage
            .set_external(false, Some(Box::new(poke.clone())));
        // and when the desktop's keymap or its active layout changes (an
        // input-source switch must reach the X keyboard before the next key)
        server.keymap_notify.set(Box::new(poke.clone()));
        // and when the desktop's cursor sprite changes
        let cursor = match cursor::CursorSync::new(&conn, root, top) {
            Ok(c) => {
                server.cursor.set_notify(Box::new(poke.clone()));
                Some(c)
            }
            Err(e) => {
                crate::warning!("xvfb: the desktop's cursor won't be the X cursor: {e}");
                None
            }
        };

        // the clipboard: relayed with the desktop's Xwayland (a thread of its
        // own for the life of the process, see spawn_agent), or bridged
        // through the backend's session like the built-in engine's
        let clip = if server.xwayland_clip.is_some() {
            None
        } else {
            match clip::Clip::new(&conn, root, &server, Arc::new(poke.clone())) {
                Ok(c) => Some(c),
                Err(e) => {
                    crate::warning!("xvfb: no clipboard bridge: {e}");
                    None
                }
            }
        };

        let (tx, releases) = mpsc::channel();
        let holds = Arc::new(Mutex::new(record::Holds::new(
            &server.config.input_policy(),
            own_base,
        )));
        let rec_holds = holds.clone();
        let recording = Arc::new(AtomicBool::new(true));
        let rec = recording.clone();
        let root_reads = Arc::new(AtomicU64::new(0));
        let reads = record::RootReads {
            root,
            agent_base: own_base,
            last_ms: root_reads.clone(),
            framebuffer: server.framebuffer.clone(),
            prefetch: server.config.coldconnect() == crate::config::ColdConnect::Start,
            ours_running: &XKBCOMP_RUNNING,
        };
        // RECORD on a connection of its own, which we shut down to end that
        // thread when we go
        let motions = Arc::new(motion::MotionLog::default());
        let rec_motions = motions.clone();
        let xtest_devices = xtest_devices(&conn)?;
        let seat_name = (server_engine == EngineType::Xwayland && server.config.showwindows)
            .then(engine_seat)
            .flatten()
            .and_then(|s| s.name());
        let seat_devices = match seat_name {
            Some(n) => seatwiring::query_slaves(&conn, n)?,
            None => Vec::new(),
        };
        // where the X focus is now; the root's focus events (selected above)
        // keep it up to date from here on
        // (below the root, ours included: only -showwindows / -reverseinput
        // focus a window of ours, and `focus_ours` says when it is that one,
        // as the root's events would from here on)
        let focus_now = conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|f| f.focus);
        let focus_inferior = focus_now.is_some_and(|f| f > 1 && f != root);
        let focus_ours = kfocus.is_some() && focus_now == kfocus;
        let ledger = Arc::new(attrib::Ledger::default());
        let attrib = record::Attrib {
            ledger: ledger.clone(),
            rules: server.config.xtest_rules(),
            agent_base: own_base,
            lookup: connect(display, &auth).ok().map(|(c, _)| c),
            reverse: reverse
                .as_ref()
                .filter(|_| server.config.showwindows)
                .map(|d| d.pointer),
        };
        let rec_ledger = ledger.clone();
        let record = connect(display, &auth).and_then(|(rconn, _)| {
            let sock = rconn.stream().as_raw_fd();
            let dup = unsafe { libc::fcntl(sock, libc::F_DUPFD_CLOEXEC, 0) };
            if dup < 0 {
                return Err(io::Error::last_os_error().into());
            }
            let stop = RecordStop {
                sock: unsafe { OwnedFd::from_raw_fd(dup) },
                stop: Arc::new(AtomicBool::new(false)),
            };
            let flag = stop.stop.clone();
            std::thread::Builder::new()
                .name("xvfb-record".into())
                .spawn(move || {
                    if let Err(e) = record::run(
                        rconn,
                        &rec_holds,
                        tx,
                        reads,
                        &rec_motions,
                        poke,
                        &flag,
                        attrib,
                    ) && !flag.load(Ordering::Acquire)
                        && !STOPPING.load(Ordering::SeqCst)
                    {
                        crate::warning!(
                            "xvfb: can't follow which client holds which key ({e}); \
                             falling back to releasing input when clients are seen to leave, \
                             and forwarding every client's input to the desktop"
                        );
                    }
                    // its grab sightings go with it (no RECORD, no grab trigger)
                    record::clear_grabs();
                    rec_ledger.close();
                    rec.store(false, Ordering::Release);
                })?;
            Ok(stop)
        });
        let record = match record {
            Ok(r) => Some(r),
            Err(e) => {
                crate::warning!(
                    "xvfb: can't follow which client holds which key ({e}); \
                     falling back to releasing input when clients are seen to leave, \
                     and forwarding every client's input to the desktop"
                );
                ledger.close();
                recording.store(false, Ordering::Release);
                None
            }
        };
        // the refresh the server's one output states now, 0 if unknown
        let refresh_mhz = current_refresh_mhz(&conn, root).unwrap_or(0);
        Ok(Agent {
            server,
            display,
            auth,
            conn,
            root,
            mirror,
            gc,
            width,
            height,
            refresh_mhz,
            shm,
            wake,
            damage_atom,
            own_base,
            published,
            clients: Vec::new(),
            watching: false,
            damage_watching: false,
            root_reads,
            keymap_gen: u64::MAX,
            keymap_retry: None,
            reverse_input: reverse::keymap::ReverseInput::default(),
            top,
            pos: None,
            pos_dirty: false,
            pending: None,
            screens: screenmove::ScreenMoves::default(),
            motions,
            pairing: motion::Pairing::default(),
            ledger,
            target: Target {
                own_base,
                own_mask,
                xtest_devices,
                seat_name,
                seat_devices,
                focus_inferior,
                focus_ours,
                ..Target::default()
            },
            debug: std::env::var_os("XWLBRIDGE_XVFB_DEBUG").is_some_and(|v| !v.is_empty()),
            releases,
            holds,
            recording,
            clip,
            cursor,
            resizable: server_engine == EngineType::Xvnc || resizer.is_some(),
            resizer,
            refused: None,
            fixed: (width, height),
            primary: 0,
            randr15: false,
            monitors: Vec::new(),
            monitor_atoms: Vec::new(),
            rfb_layout: false,
            layout_ours: false,
            rfb_socket,
            rfb_viewer: None,
            monitor_outputs: Vec::new(),
            monitor_rects: Vec::new(),
            monitor_names: Vec::new(),
            primary_pending: false,
            primary_follow: PrimaryFollow::default(),
            primary_mirrored: false,
            crtc_state: HashMap::new(),
            emulated: Vec::new(),
            net_wm_state_atom,
            fullscreen_atom,
            emulated_mode_atom,
            warned_fixed: false,
            _record: record,
            x_map: (0, Vec::new()),
            synth: Default::default(),
            dynres_results: mpsc::channel(),
            dynres_out: None,
            dynres_next: None,
            settle_at: None,
            reverse,
            reverse_ignored: 0,
            kfocus,
            sprite_held,
            park,
            bells,
        })
    }

    /// Re-reads the X server's keyboard mapping (at start, after an upload,
    /// and when a client changed it), and tells [`Input`](crate::bridge::input::Input)
    /// what each keycode shows.
    fn read_mapping(&mut self) {
        use crate::bridge::keymap::MIN_KEYCODE;
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode.max(MIN_KEYCODE), setup.max_keycode);
        let Some(reply) = self
            .conn
            .get_keyboard_mapping(min, max.saturating_sub(min).saturating_add(1))
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let per = reply.keysyms_per_keycode;
        let mut syms = vec![0u32; usize::from(min - MIN_KEYCODE) * usize::from(per)];
        syms.extend(reply.keysyms);
        self.x_map = (per, syms);
        let level1: Vec<u32> = (0..=u8::MAX).map(|kc| self.x_sym(kc)).collect();
        self.server.input.set_x_key_syms(Some(level1.into()));
    }

    /// The keysym keycode `kc` types without modifiers on the X server.
    fn x_sym(&self, kc: u8) -> u32 {
        let (per, syms) = &self.x_map;
        if kc < crate::bridge::keymap::MIN_KEYCODE || *per == 0 {
            return 0;
        }
        let at = usize::from(kc - crate::bridge::keymap::MIN_KEYCODE) * usize::from(*per);
        syms.get(at).copied().unwrap_or(0)
    }

    /// A key a client pressed or released: on a spare keycode of the
    /// compositor's keyboard that the client put a keysym on, that keysym
    /// typed through the compositor's keyboard; anything else as it is.
    fn key(&mut self, press: bool, kc: u8) {
        let input = &self.server.input;
        let shortcut = press && input.shortcut_held_or_queued();
        let keymap = self.server.keymap.lock().unwrap();
        let x_sym = self.x_sym(kc);
        let events = self.synth.key(
            press,
            kc,
            || {
                keymap
                    .as_ref()
                    .filter(|t| t.spare(kc))
                    .and((x_sym != 0).then_some(x_sym))
            },
            |m| input.holds(AGENT_CLIENT, m),
            keymap.as_ref(),
            shortcut,
            &"xvfb:",
        );
        drop(keymap);
        match events {
            Some(events) => {
                for ev in events {
                    match ev {
                        crate::bridge::keymap::KeyEvent::Keycode { press, kc } => {
                            input.fake_input(
                                AGENT_CLIENT,
                                if press { KEY_PRESS } else { KEY_RELEASE },
                                kc,
                                0,
                                0,
                            );
                        }
                        crate::bridge::keymap::KeyEvent::Keysym { press, sym } => {
                            input.fake_keysym(AGENT_CLIENT, press, sym);
                        }
                    }
                }
            }
            None => input.fake_input(
                AGENT_CLIENT,
                if press { KEY_PRESS } else { KEY_RELEASE },
                kc,
                0,
                0,
            ),
        }
    }

    /// Rootful Xwayland copies the root window's damage into a Wayland buffer
    /// on every frame, for a compositor that shows it; ours never looks. A
    /// window manager can stop that (`_XWAYLAND_ALLOW_COMMITS` = 0, as mutter
    /// does while it syncs a window), and Xwayland takes whoever selects
    /// SubstructureRedirect on the root for the window manager: so become one
    /// for as long as it takes to set the property, then stop. Present still
    /// paces its clients (at 60 Hz, by timer, when no frame is pending).
    /// `XWLBRIDGE_XWAYLAND_COMMITS=1` keeps the commits (for measurements).
    fn stop_xwayland_commits(conn: &RustConnection, root: Window) {
        if std::env::var_os("XWLBRIDGE_XWAYLAND_COMMITS").is_some_and(|v| v == "1") {
            return;
        }
        use x11rb::protocol::xproto::{AtomEnum, ChangeWindowAttributesAux, PropMode};
        let result = (|| -> Result<(), AnyError> {
            let atom = conn
                .intern_atom(false, b"_XWAYLAND_ALLOW_COMMITS")?
                .reply()?
                .atom;
            // an event mask replaces this client's whole selection on the
            // root: keep the agent's own (`root_events`: its focus events are
            // what input attribution judges keys by) around the redirect, and put it back
            conn.change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new()
                    .event_mask(root_events() | EventMask::SUBSTRUCTURE_REDIRECT),
            )?
            .check()?;
            let set = conn
                .change_property32(PropMode::REPLACE, root, atom, AtomEnum::CARDINAL, &[0])?
                .check();
            conn.change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(root_events()),
            )?
            .check()?;
            set?;
            Ok(())
        })();
        match result {
            Ok(()) => crate::vlog!("xwayland: commits off (the root window is never shown)"),
            Err(e) => crate::warning!(
                "xwayland: can't stop Xwayland's commits ({e}); it copies every frame for nothing"
            ),
        }
    }

    /// -showwindows / -reverseinput: the reverse master device, an active
    /// grab of the core pointer (per device, unlike the shield, so the reverse
    /// pointer still reaches shown windows, or a proxy's, while the desktop's
    /// own pointer, driven by the display's clients, reaches none), and the
    /// core keyboard focused on an input-only window of ours, so it types
    /// into no X window either.
    fn setup_reverse(
        conn: &RustConnection,
        root: Window,
    ) -> Result<(reverse::Devices, Window), AnyError> {
        let devs = reverse::create_master(conn)?;
        let kfocus = conn.generate_id()?;
        conn.create_window(
            0,
            kfocus,
            root,
            -10,
            -10,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            // its focus events tell input attribution that the focus is ours
            &CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::FOCUS_CHANGE),
        )?;
        conn.map_window(kfocus)?;
        Self::grab_core(conn, root, kfocus)?;
        Ok((devs, kfocus))
    }

    fn grab_core(conn: &RustConnection, root: Window, kfocus: Window) -> Result<(), AnyError> {
        let status = Self::grab_core_on(conn, root, x11rb::NONE, Self::core_grab_mask())?
            .reply()?
            .status;
        if status != x11rb::protocol::xproto::GrabStatus::SUCCESS {
            return Err(format!("can't grab the core pointer: {status:?}").into());
        }
        conn.set_input_focus(
            x11rb::protocol::xproto::InputFocus::PARENT,
            kfocus,
            x11rb::CURRENT_TIME,
        )?;
        Ok(())
    }

    /// The event mask of our grab of the core pointer.
    fn core_grab_mask() -> u32 {
        // An XInput2 grab, with the raw pointer events in its mask: Xorg gives
        // a grabbing client the grabbed device's raw events only through the
        // grab (a core grab can't carry them, and they'd be lost). XI_Motion
        // stands in for the shield's MotionNotify. XI_Enter and XI_Leave tell
        // the window the sprite is on at every change, restructures included
        // (`crossing`: the X server withholds the reverse master's core
        // crossings there until we park it on the root again).
        u32::from(
            xinput::XIEventMask::MOTION
                | xinput::XIEventMask::ENTER
                | xinput::XIEventMask::LEAVE
                | xinput::XIEventMask::RAW_BUTTON_PRESS
                | xinput::XIEventMask::RAW_BUTTON_RELEASE
                | xinput::XIEventMask::RAW_MOTION,
        )
    }

    /// Our grab of the core pointer on `window`, showing `cursor` (NONE: the
    /// windows' own); its reply to come.
    fn grab_core_on(
        conn: &RustConnection,
        window: Window,
        cursor: x11rb::protocol::xproto::Cursor,
        mask: u32,
    ) -> Result<
        x11rb::cookie::Cookie<'_, RustConnection, xinput::XIGrabDeviceReply>,
        x11rb::errors::ConnectionError,
    > {
        conn.xinput_xi_grab_device(
            window,
            x11rb::CURRENT_TIME,
            cursor,
            CORE_POINTER,
            x11rb::protocol::xproto::GrabMode::ASYNC,
            x11rb::protocol::xproto::GrabMode::ASYNC,
            xinput::GrabOwner::NO_OWNER,
            &[mask],
        )
    }

    /// Keeps the core pointer grabbed and the core keyboard on our window
    /// (a client may have changed its focus).
    fn keep_reverse(&mut self) -> Result<(), AnyError> {
        let Some(kfocus) = self.kfocus else {
            return Ok(());
        };
        let focus = self.conn.get_input_focus()?.reply()?.focus;
        if focus != kfocus {
            crate::vlog!("-showwindows: core keyboard focus was {focus:#x}; taking it back");
            if let Err(e) = Self::grab_core(&self.conn, self.root, kfocus) {
                crate::vlog!("-showwindows: {e}");
            }
        }
        Ok(())
    }

    /// The fallback: a full-screen override-redirect window, kept on top.
    fn create_mirror(
        conn: &RustConnection,
        s: &x11rb::protocol::xproto::Screen,
        width: u16,
        height: u16,
    ) -> Result<Window, AnyError> {
        let root = s.root;
        let mirror = conn.generate_id()?;
        conn.create_window(
            s.root_depth,
            mirror,
            root,
            0,
            0,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            s.root_visual,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(s.black_pixel)
                // the pointer's position, beside raw motion; crossing, to see
                // the pointer grabbed (see `attrib`)
                .event_mask(
                    EventMask::POINTER_MOTION | EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW,
                ),
        )?;
        conn.map_window(mirror)?;
        // hear about other windows being mapped or restacked, to stay on top,
        // and about the keyboard being grabbed
        conn.change_window_attributes(
            root,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(root_events()),
        )?;
        Ok(mirror)
    }

    fn run(&mut self) -> Result<(), AnyError> {
        let xfd: RawFd = self.conn.stream().as_raw_fd();
        let mut last_house = Instant::now() - HOUSEKEEPING;
        if let Err(e) = randr::query_version(&self.conn, 1, 5)?.reply() {
            crate::warning!("xvfb: no RandR 1.5 ({e}); the screen won't follow the desktop");
            self.warned_fixed = true;
        } else {
            self.randr15 = true;
            // to notice another client resizing the screen or turning its
            // output off (every RandR change is reported as a screen change)
            randr::select_input(
                &self.conn,
                self.root,
                randr::NotifyMask::SCREEN_CHANGE
                    | randr::NotifyMask::CRTC_CHANGE
                    | randr::NotifyMask::OUTPUT_CHANGE,
            )?;
            self.screens = screenmove::ScreenMoves::read(&self.conn, self.root)?;
            let at = self.conn.query_pointer(self.root)?.reply()?;
            self.pos = Some((at.root_x, at.root_y));
        }
        self.sync_screen()?;
        self.sync_cursor()?;
        self.read_mapping();
        // the desktop as it is now (possibly blank until the first capture)
        self.push(&[(0, 0, self.width, self.height)])?;
        loop {
            if last_house.elapsed() >= HOUSEKEEPING {
                self.housekeeping()?;
                last_house = Instant::now();
            }
            // (before the events: what it reads while it waits is among them)
            if let Some(p) = self.park.as_mut() {
                p.run(&self.conn);
            }
            while let Some(ev) = self.conn.poll_for_event()? {
                self.handle(ev);
            }
            if self.dynres_out.is_none()
                && let Some(next) = self.dynres_next
                && Instant::now() >= next.due
            {
                self.dynres_next = None;
                if let Err(e) = self.dynres_ask(next) {
                    crate::warning!("xvfb: can't hand the resize to the desktop: {e}");
                }
            }
            if self.dynres_out.is_none()
                && self.dynres_next.is_none()
                && self.settle_at.is_some_and(|t| Instant::now() >= t)
            {
                self.settle_at = None;
                if let Err(e) = self.settle() {
                    crate::warning!("xvfb: can't put the screen back: {e}");
                }
            }
            self.flush_motion();
            if self.recording.load(Ordering::Acquire) {
                self.pairing.settle(&self.motions);
            }
            self.conn.flush()?;
            let mut pfds = [
                libc::pollfd {
                    fd: xfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let mut timeout = HOUSEKEEPING;
            if let Some(due) = self.park.as_ref().and_then(crossing::Park::next_due) {
                timeout = timeout.min(due.saturating_duration_since(Instant::now()));
            }
            if let Some(due) = record::lock(&self.holds).next_due() {
                timeout = timeout.min(due.saturating_duration_since(Instant::now()));
            }
            if self.dynres_out.is_none() {
                let due = match self.dynres_next {
                    Some(next) => Some(next.due),
                    None => self.settle_at,
                };
                if let Some(t) = due {
                    timeout = timeout.min(t.saturating_duration_since(Instant::now()));
                }
            }
            // (rounded up: a lingering hold is due on the millisecond)
            let ms = timeout.as_micros().div_ceil(1000) as i32;
            let n = unsafe { libc::poll(pfds.as_mut_ptr(), 2, ms) };
            if n < 0 {
                continue;
            }
            self.release_departed()?;
            if pfds[1].revents != 0 {
                let mut v: u64 = 0;
                unsafe { libc::read(self.wake.as_raw_fd(), (&mut v as *mut u64).cast(), 8) };
                self.sync_keymap();
                self.update_watching()?;
                self.dynres_answers()?;
                if let Some(c) = self.clip.as_mut() {
                    c.poll(&self.conn, &self.server)?;
                }
                self.sync_cursor()?;
                let rects: Vec<(i16, i16, u16, u16)> = self
                    .server
                    .damage
                    .take_external()
                    .into_iter()
                    .map(|r| (r.x, r.y, r.width, r.height))
                    .collect();
                if !rects.is_empty() {
                    self.push(&rects)?;
                }
            }
        }
    }

    /// Input Xvfb's clients injected, forwarded to the compositor. Motion is
    /// coalesced and sent as the pointer's absolute position.
    fn handle(&mut self, ev: Event) {
        if self.debug {
            crate::warning!("xvfb: event {ev:?}");
        }
        if let Some(c) = self.clip.as_mut() {
            match c.handle(&self.conn, &self.server, &ev) {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => crate::warning!("xvfb: clipboard: {e}"),
            }
        }
        if let Some(devs) = &self.reverse {
            let from = match &ev {
                Event::XinputRawKeyPress(e) | Event::XinputRawKeyRelease(e) => Some(e.deviceid),
                Event::XinputRawButtonPress(e)
                | Event::XinputRawButtonRelease(e)
                | Event::XinputRawMotion(e) => Some(e.deviceid),
                _ => None,
            };
            if let Some(d) = from
                && devs.owns(d)
                && std::env::var_os("XWLBRIDGE_REVERSE_ECHO").is_none_or(|v| v.is_empty())
            {
                // the desktop's own input on a window here: never back to it
                self.reverse_ignored += 1;
                if !matches!(ev, Event::XinputRawMotion(_))
                    && (self.reverse_ignored < 4 || self.reverse_ignored.is_multiple_of(500))
                {
                    crate::vlog!(
                        "xvfb: not forwarding the reverse master's raw events ({} so far)",
                        self.reverse_ignored
                    );
                }
                match ev {
                    Event::XinputRawKeyRelease(e) => {
                        self.driver_let_go(raw_sig(KEY_RELEASE, e.detail, e.time, &[], &[], &[]))
                    }
                    Event::XinputRawButtonRelease(e) => {
                        self.driver_let_go(raw_sig(BUTTON_RELEASE, e.detail, e.time, &[], &[], &[]))
                    }
                    _ => {}
                }
                return;
            }
        }
        self.screens.event(&ev, self.pos);
        match ev {
            Event::XinputRawKeyPress(e) => {
                let sig = raw_sig(KEY_PRESS, e.detail, e.time, &[], &[], &[]);
                if self.forward(e.sourceid, sig) {
                    self.key(true, e.detail as u8)
                }
            }
            // releases always go through: the input layer drops a release of
            // a key the desktop never saw pressed; but not the release of a
            // desktop key typed into a client's grab of the core keyboard
            Event::XinputRawKeyRelease(e) => {
                if self.seat_drops(e.sourceid) {
                    return;
                }
                if self.target.xtest_devices.contains(&e.sourceid)
                    && self
                        .target
                        .routed_key(&reverse::coreroute::ROUTED, false, e.detail as u8)
                {
                    return;
                }
                self.key(false, e.detail as u8)
            }
            // a client remapped keys (a keysym onto a spare keycode, usually,
            // right before pressing it), or we uploaded a keymap
            Event::MappingNotify(e) if e.request == x11rb::protocol::xproto::Mapping::KEYBOARD => {
                self.read_mapping()
            }
            Event::XinputRawButtonPress(e) => {
                let sig = raw_sig(BUTTON_PRESS, e.detail, e.time, &[], &[], &[]);
                if !self.forward(e.sourceid, sig) {
                    return;
                }
                // A client that finds the pointer already where it wants to
                // click sends no motion (RealVNC does this), and the desktop
                // pointer may have moved since: always say where this is.
                self.pos_dirty = true;
                self.flush_motion();
                self.server
                    .input
                    .fake_input(AGENT_CLIENT, BUTTON_PRESS, e.detail as u8, 0, 0)
            }
            Event::XinputRawButtonRelease(e) => {
                // the seat's: the desktop's own release (a smooth scroll's
                // emulated wheel buttons are released too), which would
                // release a button any agent-forwarded hold has down
                // (they are all AGENT_CLIENT's) and count as an X client's
                // input
                if self.seat_drops(e.sourceid) {
                    self.target.seat_releases_dropped += 1;
                    let n = self.target.seat_releases_dropped;
                    if n < 4 || n.is_multiple_of(500) {
                        crate::vlog!(
                            "xvfb: not forwarding the Wayland seat's raw button releases ({n} so far): \
                             its devices are not on the reverse master"
                        );
                    }
                    return;
                }
                self.flush_motion();
                self.server
                    .input
                    .fake_input(AGENT_CLIENT, BUTTON_RELEASE, e.detail as u8, 0, 0)
            }
            // XTest's absolute moves carry the position (screen coordinates)
            // as the first two valuators, its relative moves the distance;
            // the core motion that follows on the shield says which it was,
            // and else RECORD does (see motion.rs)
            Event::XinputRawMotion(e) => {
                // the one before had no core event either
                self.resolve_pending();
                let (x, y) = first_two_valuators(&e.valuator_mask, &e.axisvalues);
                let (raw_x, raw_y) = first_two_valuators(&e.valuator_mask, &e.axisvalues_raw);
                let sig = raw_sig(
                    MOTION_NOTIFY,
                    0,
                    e.time,
                    &e.valuator_mask,
                    &e.axisvalues,
                    &e.axisvalues_raw,
                );
                let forward = self.forward(e.sourceid, sig);
                let id = self
                    .recording
                    .load(Ordering::Acquire)
                    .then(|| self.pairing.saw(raw_x.unwrap_or(0), raw_y.unwrap_or(0)));
                self.pending = Some(PendingMotion {
                    id,
                    x,
                    y,
                    raw_x,
                    raw_y,
                    time: e.time,
                    forward,
                });
                self.pos_dirty |= forward;
            }
            // -showwindows / -reverseinput: the core pointer's crossings,
            // through our grab: the window its sprite is on now, and our
            // park's (`crossing::Park`)
            Event::XinputEnter(_) | Event::XinputLeave(_) if self.sprite_held.is_some() => {
                if let Some(p) = self.park.as_mut() {
                    p.event(&crossing::CORE_SPRITE, &ev);
                }
            }
            // -showwindows / -reverseinput: the core pointer's motion, through
            // our grab (the shield's MotionNotify, which is down)
            Event::XinputMotion(e) if self.reverse.is_some() && e.deviceid == CORE_POINTER => {
                let at = ((e.root_x >> 16) as i16, (e.root_y >> 16) as i16);
                let forward = self.pointer_moved(e.time, at);
                // the seat's moves without a raw event too (Xwayland's warp
                // to where the desktop's pointer entered goes through
                // miPointerMove with POINTER_NORAW): the desktop's own
                let forward = forward && !self.seat_drops(e.sourceid);
                self.pos_dirty |= forward;
                // (where the bridge's raise of a shown window may move its sprite)
                if let (Some(_), Some((x, y))) = (&self.sprite_held, self.pos) {
                    crossing::CORE_SPRITE.at(x, y);
                }
            }
            Event::MotionNotify(e) => {
                let forward = self.pointer_moved(e.time, (e.root_x, e.root_y));
                self.pos_dirty |= forward;
            }
            // another client grabbed the pointer: crossing events take it away
            // from the window on top (ours) and give it back on release
            Event::LeaveNotify(e) if e.event == self.top && e.mode == NotifyMode::GRAB => {
                self.target.pointer_grabbed = true;
            }
            Event::EnterNotify(e) if e.event == self.top && e.mode == NotifyMode::UNGRAB => {
                self.target.pointer_grabbed = false;
            }
            // likewise the keyboard: focus leaves the root (or the pointer's
            // window under PointerRoot) while it is grabbed
            Event::FocusOut(e) if e.event == self.root && e.mode == NotifyMode::GRAB => {
                self.target.keyboard_grabbed = true;
            }
            Event::FocusIn(e) if e.event == self.root && e.mode == NotifyMode::UNGRAB => {
                self.target.keyboard_grabbed = false;
            }
            // and where the focus is (see Target::focus_event)
            Event::FocusIn(e) if e.event == self.root => self.target.focus_event(true, e.detail),
            Event::FocusOut(e) if e.event == self.root => self.target.focus_event(false, e.detail),
            // -showwindows / -reverseinput: whether it is on our keyboard window
            Event::FocusIn(e) if Some(e.event) == self.kfocus => {
                self.target.own_focus_event(true, e.mode, e.detail)
            }
            Event::FocusOut(e) if Some(e.event) == self.kfocus => {
                self.target.own_focus_event(false, e.mode, e.detail)
            }
            Event::XkbBellNotify(e) => {
                if self.bells.rings(&e) {
                    crate::vlog!(
                        "xvfb: X bell on keyboard {} (window {:#x}{})",
                        e.device_id,
                        e.window,
                        if e.event_only { ", event only" } else { "" }
                    );
                    crate::bridge::bell::ring();
                }
            }
            Event::XinputHierarchy(_) => {
                match xtest_devices(&self.conn) {
                    Ok(d) => {
                        if d != self.target.xtest_devices {
                            crate::vlog!("xvfb: XTest devices now {d:?}");
                        }
                        self.target.xtest_devices = d;
                    }
                    Err(e) => crate::warning!("xvfb: can't list input devices: {e}"),
                }
                self.refresh_seat_devices();
            }
            Event::RandrScreenChangeNotify(_) => {
                if let Err(e) = self.screen_changed() {
                    crate::warning!("xvfb: following a client's resize: {e}");
                }
            }
            // a client changed one output's mode (RRSetCrtcConfig, xrandr,
            // SDL_WINDOW_FULLSCREEN): emulate it on that monitor
            Event::RandrNotify(e) if e.sub_code == randr::Notify::CRTC_CHANGE => {
                let cc = e.u.as_cc();
                self.consider_crtc_change(&cc);
            }
            // leave cases: the fullscreen window is gone or minimised
            Event::DestroyNotify(e) if self.emulated.iter().any(|em| em.window == e.window) => {
                self.leave_mode_for_window(e.window, false)
            }
            Event::UnmapNotify(e) if self.emulated.iter().any(|em| em.window == e.window) => {
                self.leave_mode_for_window(e.window, false)
            }
            // leave case: the keyboard left the fullscreen window (Alt+Tab,
            // another desktop window taking the focus)
            Event::FocusOut(e)
                if e.detail != NotifyDetail::POINTER
                    && self.emulated.iter().any(|em| em.window == e.event) =>
            {
                self.leave_mode_for_window(e.event, false)
            }
            // leave case: the window stopped being fullscreen (the reverse
            // thread saw the compositor state) or dropped its mode property
            Event::PropertyNotify(e)
                if (e.atom == self.net_wm_state_atom || e.atom == self.emulated_mode_atom)
                    && self.emulated.iter().any(|em| em.window == e.window) =>
            {
                if !self.has_fullscreen_state(e.window) || !self.has_emulated_mode(e.window) {
                    self.leave_mode_for_window(e.window, false);
                }
            }
            // someone else's window came up or moved: go back on top
            // asked of us only in the moment we were Xwayland's window
            // manager (see stop_xwayland_commits): do as asked
            Event::MapRequest(e) => {
                let _ = self.conn.map_window(e.window);
            }
            Event::ConfigureRequest(e) => {
                let _ = self
                    .conn
                    .configure_window(e.window, &ConfigureWindowAux::from_configure_request(&e));
            }
            Event::MapNotify(e) if e.window != self.top => self.raise(),
            Event::ConfigureNotify(e) if e.window != self.top => self.raise(),
            _ => {}
        }
    }

    /// Whether an XI2 event (raw, or the core pointer's motion) from
    /// `sourceid` is the wlhost seat's: the
    /// desktop's own input, which must never go back to it, on whatever
    /// master (before the reverse thread wires a device, it is on the core
    /// pointer). XWLBRIDGE_REVERSE_ECHO lets it through, as it does the
    /// reverse master's.
    fn seat_drops(&self, sourceid: u16) -> bool {
        seatwiring::agent_drops(sourceid, &self.target.seat_devices)
            && std::env::var_os("XWLBRIDGE_REVERSE_ECHO").is_none_or(|v| v.is_empty())
    }

    /// Lists the seat's slave devices again (a device came, went or moved).
    fn refresh_seat_devices(&mut self) {
        let Some(n) = self.target.seat_name else {
            return;
        };
        match seatwiring::query_slaves(&self.conn, n) {
            Ok(d) => {
                if d != self.target.seat_devices {
                    crate::vlog!("xvfb: the seat's devices now {d:?}");
                }
                self.target.seat_devices = d;
            }
            Err(e) => crate::warning!("xvfb: can't list the seat's devices: {e}"),
        }
    }

    /// Whether the injected event `sig` (from device `source`) goes to the
    /// desktop: see [`attrib`].
    fn forward(&mut self, source: u16, sig: attrib::Sig) -> bool {
        if self.seat_drops(source) {
            return false;
        }
        if !self.target.xtest_devices.contains(&source) {
            return true; // not injected through XTest: nothing to pair it with
        }
        let routed = sig.type_ == KEY_PRESS
            && self
                .target
                .routed_key(&reverse::coreroute::ROUTED, true, sig.detail);
        let t0 = Instant::now();
        // (also for a routed key: RECORD's record of it is used up here)
        let (fake, marked) = self.attribute(&sig);
        self.target.stats.waited(t0.elapsed(), marked);
        match first_verdict(routed, fake.as_ref()) {
            Some(false) => return false,
            Some(true) => {
                self.target.unattributed += 1;
                if self.target.unattributed == 1 || self.target.unattributed.is_multiple_of(1000) {
                    crate::vlog!(
                        "xvfb: {} injected event(s) not paired with a client's request; forwarded",
                        self.target.unattributed
                    );
                }
                return true;
            }
            None => {}
        }
        // (first_verdict forwarded an unpaired one)
        let Some(fake) = fake else {
            return true;
        };
        use attrib::Class;
        // the agent's own input drives windows on this display only (the tray's clicks above all):
        // never the desktop's
        if fake.stays_here() {
            return false;
        }
        let why = match fake.who.class {
            // (one that still got here, from an older attribution: the engine's own)
            Class::Agent | Class::Driver => return true,
            Class::Helper => {
                "it drives windows on this display (an engine helper, -xtesthelpers)".to_string()
            }
            Class::Other => {
                let t0 = Instant::now();
                let bound = self.engine_bound(sig.type_);
                self.target.stats.judged(t0.elapsed());
                match bound {
                    Some(why) => why,
                    None => return true,
                }
            }
        };
        // once per client (the program and pid tell reused ids apart) and reason
        if self.target.dropped.len() >= 1024 {
            self.target.dropped.clear();
        }
        if self
            .target
            .dropped
            .insert((fake.who.base, fake.who.name.clone(), why.clone()))
        {
            crate::log!(
                "xvfb: input from X client {:#x} ({}) stays on this display: {why}",
                fake.who.base,
                fake.who.name
            );
        }
        false
    }

    /// The reverse master had the release `sig` of a key or button. If a
    /// desktop driver sent it, for one that is down on the core devices, those
    /// let go too, and with them the desktop.
    ///
    /// A driver has the core pointer, but XTest goes to the devices of a
    /// client's own active core grab first (`PickPointer`). When its viewer
    /// clicks into a window of the driver's own, the core pointer has the
    /// press, the desktop sends it back to that window through the reverse
    /// master, and there it is such a grab (an implicit one) until the button
    /// is up again. So the viewer's release comes here.
    ///
    /// Only while the desktop's button is down in such a window
    /// ([`reverse::DRIVER_PRESSED`]): at any other time the release is the
    /// desktop's own, of what the driver pressed some milliseconds ago, and
    /// the driver may have pressed the same key again by now. (RECORD does not
    /// report the bridge's own requests, so the ledger would give that one's
    /// release for it: the Shift of the next capital went up too soon.)
    fn driver_let_go(&self, sig: attrib::Sig) {
        let in_its_window = reverse::DRIVER_PRESSED.load(Ordering::SeqCst);
        if may_be_a_drivers(&self.server.input, in_its_window, &sig)
            && let (Some(fake), _) = self.attribute(&sig)
            && fake.who.class == attrib::Class::Driver
            && xtest::fake_input(&self.conn, sig.type_, sig.detail, 0, self.root, 0, 0, 0).is_ok()
        {
            // (it comes back as the core device's, and goes to the desktop)
            let _ = self.conn.flush();
        }
    }

    /// The request that made `sig`: if the RECORD thread hasn't reported it
    /// yet, send a marker behind it and wait for that to come back.
    /// Also says whether it needed the marker.
    fn attribute(&self, sig: &attrib::Sig) -> (Option<attrib::Fake>, bool) {
        if let Some(f) = self.ledger.take(sig) {
            return (Some(f), false);
        }
        if !self.ledger.is_open() {
            return (None, false);
        }
        let n = self.ledger.markers() + 1;
        // The X server sends RECORD's buffered data only along with other
        // output (it flushes everything when some client has output
        // pending), and NoOperation has no reply: the round trip after it is
        // what makes the marker go out now rather than with whatever output
        // comes next (measured: up to ~40 ms later without it).
        if self.conn.no_operation().is_err() || self.conn.sync().is_err() {
            return (None, false);
        }
        self.ledger.wait_markers(n, ATTRIB_WAIT);
        (self.ledger.take(sig), true)
    }

    /// Whether the X server sends an event of `type_` to another client's
    /// window on this display rather than the desktop's (the root or ours),
    /// and why.
    fn engine_bound(&self, type_: u8) -> Option<String> {
        let t = &self.target;
        match type_ {
            KEY_PRESS => {
                if t.keyboard_grabbed {
                    return Some("another client has the keyboard grabbed".into());
                }
                // None, PointerRoot or the root: the desktop; with
                // -showwindows / -reverseinput, our own keyboard window too
                (t.focus_inferior && !t.focus_ours)
                    .then(|| "the X focus is on another client's window".into())
            }
            // -showwindows / -reverseinput: the core pointer is ours
            // (grabbed), so its clicks and moves reach no other client's
            // window
            BUTTON_PRESS | MOTION_NOTIFY if self.reverse.is_some() => None,
            BUTTON_PRESS => {
                if t.pointer_grabbed {
                    return Some("another client has the pointer grabbed".into());
                }
                // our window is kept on top; another one can be above it only
                // until we restack
                let child = self.conn.query_pointer(self.root).ok()?.reply().ok()?.child;
                (child != x11rb::NONE && child != self.top && !t.ours(child))
                    .then(|| format!("the pointer is over window {child:#x}, another client's"))
            }
            MOTION_NOTIFY => t
                .pointer_grabbed
                .then(|| "another client has the pointer grabbed".into()),
            _ => None,
        }
    }

    /// Gives the X server the desktop's cursor sprite if it changed.
    fn sync_cursor(&mut self) -> Result<(), AnyError> {
        match self.cursor.as_mut() {
            Some(c) => c.sync(&self.conn, &self.server),
            None => Ok(()),
        }
    }

    fn raise(&self) {
        if self.reverse.is_some() {
            return; // no shield up: the core pointer is grabbed instead
        }
        let _ = self.conn.configure_window(
            self.top,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
    }

    /// The core pointer's motion of server time `time`: where the server put
    /// the pointer. Whether it goes to the desktop: the raw motion of the
    /// same time, which it settles, says so; without one a client warped the
    /// pointer, which goes there as it always did, or the X server moved it
    /// itself as its screen changed, which nobody asked of the desktop's.
    fn pointer_moved(&mut self, time: u32, at: (i16, i16)) -> bool {
        let last = self.pos.replace(at);
        if let Some(p) = self.pending.take()
            && p.time == time
        {
            self.screens.moved();
            return p.forward;
        }
        if last.is_some_and(|last| self.screens.explain(last, at)) {
            crate::vlog!(
                "xvfb: the X server moved its pointer to {},{} as its screen changed: the desktop's stays",
                at.0,
                at.1
            );
            return false;
        }
        self.screens.moved();
        true
    }

    /// A raw motion went without its core event (another client holds a
    /// pointer grab, or the core event is still to come): works out where it
    /// put the pointer from what kind of move it was.
    fn resolve_pending(&mut self) {
        let Some(m) = self.pending.take() else { return };
        let recording = &self.recording;
        let relative = m.id.and_then(|id| {
            self.pairing
                .kind(&self.motions, id, Instant::now() + MOTION_KIND_WAIT, || {
                    recording.load(Ordering::Acquire)
                })
        });
        let clamp = |v: i32, len: u16| v.clamp(0, i32::from(len.max(1)) - 1) as i16;
        self.pos = match (relative, self.pos) {
            (Some(true), Some((px, py))) => Some((
                clamp(i32::from(px) + m.raw_x.unwrap_or(0), self.width),
                clamp(i32::from(py) + m.raw_y.unwrap_or(0), self.height),
            )),
            // nothing to add it to: where the pointer is now is all there is
            (Some(true), None) => None,
            // absolute, or unknown: the valuators are the position (unknown is
            // nearly always absolute: VNC servers move the pointer that way)
            (_, base) => {
                if relative.is_none() && m.id.is_some() {
                    crate::vlog!("xvfb: a pointer move of unknown kind; taken as absolute");
                }
                let (bx, by) = base.unwrap_or((0, 0));
                Some((
                    m.x.map_or(bx, |v| clamp(v, self.width)),
                    m.y.map_or(by, |v| clamp(v, self.height)),
                ))
            }
        };
        self.pos_dirty |= m.forward;
    }

    /// Tells the desktop where the pointer went, before a button and after
    /// each batch of events (so motion is coalesced).
    fn flush_motion(&mut self) {
        self.resolve_pending();
        if !std::mem::take(&mut self.pos_dirty) {
            return;
        }
        if self.pos.is_none() {
            // nothing seen yet: where it is now is all there is
            self.pos = self
                .conn
                .query_pointer(self.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|p| (p.root_x, p.root_y));
        }
        if let Some((x, y)) = self.pos {
            if self.debug {
                crate::warning!("xvfb: pointer to ({x}, {y})");
            }
            self.server
                .input
                .fake_input(AGENT_CLIENT, MOTION_NOTIFY, 0, x, y);
        }
    }

    /// Copies damaged rects of the captured desktop onto Xvfb's root window.
    fn push(&mut self, rects: &[(i16, i16, u16, u16)]) -> Result<(), AnyError> {
        let mut offset = 0usize;
        for &(x, y, w, h) in rects {
            // clip to Xvfb's screen
            let x0 = (x as i32).clamp(0, self.width as i32);
            let y0 = (y as i32).clamp(0, self.height as i32);
            let x1 = (x as i32 + w as i32).clamp(0, self.width as i32);
            let y1 = (y as i32 + h as i32).clamp(0, self.height as i32);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
            let len = w as usize * h as usize * 4;
            if offset + len > self.shm.len {
                // the server must be done reading before we overwrite
                self.conn.sync()?;
                offset = 0;
            }
            let dst = unsafe { std::slice::from_raw_parts_mut(self.shm.ptr.add(offset), len) };
            self.server.framebuffer.copy_rect_into(x0, y0, w, h, dst);
            shm::put_image(
                &self.conn,
                self.mirror,
                self.gc,
                w as u16,
                h as u16,
                0,
                0,
                w as u16,
                h as u16,
                x0 as i16,
                y0 as i16,
                24,
                ImageFormat::Z_PIXMAP.into(),
                false,
                self.shm.seg,
                offset as u32,
            )?;
            offset += len;
        }
        // every put has been read before the next batch reuses the segment
        self.conn.sync()?;
        Ok(())
    }

    /// Follows the desktop's size and outputs: the screen is resized (Xvnc)
    /// and RandR monitors carry the desktop's output names and geometry, so X
    /// tools see "DP-1" where the desktop has it.
    fn sync_screen(&mut self) -> Result<(), AnyError> {
        let (w, h, hz, monitors, primary) = {
            let s = self.server.screen.lock().unwrap();
            // the desktop's primary output (with GNOME, the one of its top
            // bar), wherever it is in the list: RandR's primary monitor
            let primary = s.primary_output();
            let m: Vec<Monitor> = s
                .outputs
                .iter()
                .map(|o| Monitor {
                    name: o.name.clone(),
                    x: o.x,
                    y: o.y,
                    width: o.width,
                    height: o.height,
                    scale: s.x_scale,
                    // only an attached output can be the primary monitor's
                    primary: o.connected && o.mode != 0 && o.output_id == primary,
                })
                .collect();
            (s.width, s.height, s.primary_refresh_mhz(), m, primary)
        };
        let primary = primary_to_set(self.primary, primary);
        if primary != 0 {
            self.primary = primary;
        }
        // Option B (p2_games): Xvnc starts with one output for the whole
        // screen. On the first layout and whenever the desktop's monitors
        // change, give it one RFB screen (and so one RandR output/CRTC) per
        // monitor. A client's per-output mode change does not change the
        // desktop's monitors, so this is not applied again then and the
        // change survives (the emulation keeps it; see `modes`).
        let layout_changed = monitors != self.monitors;
        if layout_changed {
            // a monitor may be gone, and the RFB layout reconfigures every
            // output: an emulated mode cannot survive the new desktop layout
            self.leave_all_modes();
        }
        if layout_changed && self.randr15 && self.resizable && self.resizer.is_none() {
            self.apply_rfb_layout(&monitors, w, h);
        }
        // while a client's resize is on its way to the desktop (or another
        // client is still in the middle of one), the desktop's size is the
        // old one: following it would undo the client's resize
        let busy =
            self.dynres_out.is_some() || self.dynres_next.is_some() || self.settle_at.is_some();
        // Xvnc's one output states the primary monitor's refresh (X clients
        // pacing themselves read it), so a refresh change alone re-modes it.
        // With one output per monitor each CRTC states its own mode; changing
        // the whole screen for a refresh would undo that model.
        let refresh_changed = self.resizable
            && self.resizer.is_none()
            && !self.rfb_layout
            && hz != 0
            && remode_for_refresh(self.refresh_mhz, hz, w, h);
        if ((w, h) != (self.width, self.height) || refresh_changed)
            && w > 0
            && h > 0
            && !busy
            && self.refused != Some((w, h))
        {
            if self.resizable {
                self.resize(w, h, hz)?;
                if hz != 0 {
                    self.refresh_mhz = hz;
                }
            } else if !self.warned_fixed {
                crate::warning!(
                    "xvfb: the desktop is now {w}x{h} but Xvfb stays {}x{}; use -engine xvnc to follow it",
                    self.width,
                    self.height
                );
                self.warned_fixed = true;
            }
        }
        // the primary is part of what makes a change (a Settings change of
        // the primary alone changes nothing else), and so it is of `Monitor`
        if monitors != self.monitors && self.randr15 {
            if let Err(e) = self.set_monitors(&monitors) {
                crate::vlog!("xvfb: can't name RandR monitors: {e}");
            }
            self.monitors = monitors;
            self.refresh_crtc_state();
            self.primary_follow.changed(Instant::now());
        }
        // The desktop's primary follows the model's answer even when only the
        // primary changed: Xvnc keeps its own RandR state and writes the old
        // primary back on its next update (V22). For a moment after a change,
        // read X's primary back and move it when it differs, without
        // rebuilding the RandR 1.5 monitors; one retry covers Xvnc still
        // writing the layout, then it is said once rather than retried in a
        // loop. Later a client's own choice of another primary stays.
        if self.rfb_layout {
            match self.monitors.iter().position(|m| m.primary) {
                Some(i) => {
                    let x_primary = self.x_primary()?;
                    match self.primary_target(i, x_primary)? {
                        Some(target) => {
                            let needed = self.primary_pending
                                || primary_moved(Some(i), Some(target), x_primary);
                            let now = Instant::now();
                            match self.primary_follow.step(Some(i), x_primary, needed, now) {
                                PrimaryStep::Try | PrimaryStep::Retry => {
                                    self.primary_pending = false;
                                    if let Err(e) = self.follow_primary(i, target) {
                                        crate::vlog!(
                                            "xvfb: can't move RandR's primary output: {e}"
                                        );
                                    }
                                }
                                PrimaryStep::GiveUp => {
                                    self.primary_pending = false;
                                    crate::warning!(
                                        "xvfb: X still has RandR's primary output {x_primary}, \
                                         not the desktop's {target}; not trying again for this \
                                         change"
                                    );
                                }
                                PrimaryStep::Idle | PrimaryStep::Reported => {
                                    if !needed {
                                        self.primary_pending = false;
                                    }
                                }
                            }
                        }
                        // Xvnc's outputs are not there yet (its layout is
                        // being written): follow once they are.
                        None => self.primary_pending = self.primary_follow.since.is_some(),
                    }
                }
                None => {
                    self.primary_pending = false;
                    self.primary_follow = PrimaryFollow::default();
                }
            }
        } else {
            self.primary_pending = false;
            self.primary_follow = PrimaryFollow::default();
        }
        // With one output per monitor, a refresh change is per output: the
        // primary output states the primary monitor's refresh (X clients pace
        // themselves from it). The screen and the other outputs stay.
        if self.rfb_layout
            && hz != 0
            && let Some(i) = self
                .monitors
                .iter()
                .position(|m| m.primary)
                .or((!self.monitors.is_empty()).then_some(0))
            && let Some(m) = self.monitors.get(i)
            && remode_for_refresh(self.refresh_mhz, hz, m.width, m.height)
            && let Err(e) = self.set_output_refresh(i, hz)
        {
            crate::vlog!("xvfb: can't set the primary output's refresh: {e}");
        }
        Ok(())
    }

    /// Sets the CRTC carrying monitor `i` to a mode of the same size at
    /// `refresh_mhz`, creating the mode on that output if needed. The screen
    /// and every other output stay.
    fn set_output_refresh(&mut self, i: usize, refresh_mhz: u32) -> Result<(), AnyError> {
        let Some(&output) = self.monitor_outputs.get(i) else {
            return Ok(());
        };
        let w = self.monitors[i].width;
        let h = self.monitors[i].height;
        let res = randr::get_screen_resources_current(&self.conn, self.root)?.reply()?;
        let info = randr::get_output_info(&self.conn, output, res.config_timestamp)?.reply()?;
        let crtc = self
            .current_crtcs()
            .into_iter()
            .find(|c| c.output == output)
            .map(|c| c.crtc)
            .ok_or("the output has no CRTC")?;
        let want_clock = crate::bridge::x11::randr::dot_clock(w, h, refresh_mhz);
        let want_mhz = (u64::from(want_clock) * 1000 / (u64::from(w) * u64::from(h)).max(1)) as u32;
        let fits =
            |m: &randr::ModeInfo| same_refresh(crate::bridge::x11::randr::refresh_mhz(m), want_mhz);
        let mode = match res
            .modes
            .iter()
            .find(|m| m.width == w && m.height == h && info.modes.contains(&m.id) && fits(m))
        {
            Some(m) => m.id,
            None => {
                let name = format!("{w}x{h}_{}.{:02}", want_mhz / 1000, want_mhz % 1000 / 10);
                let mi = randr::ModeInfo {
                    id: 0,
                    width: w,
                    height: h,
                    dot_clock: want_clock,
                    hsync_start: w,
                    hsync_end: w,
                    htotal: w,
                    hskew: 0,
                    vsync_start: h,
                    vsync_end: h,
                    vtotal: h,
                    name_len: name.len() as u16,
                    mode_flags: 0u32.into(),
                };
                let id = randr::create_mode(&self.conn, self.root, mi, name.as_bytes())?
                    .reply()?
                    .mode;
                randr::add_output_mode(&self.conn, output, id)?;
                id
            }
        };
        let c = self
            .current_crtcs()
            .into_iter()
            .find(|c| c.crtc == crtc)
            .ok_or("the CRTC went away")?;
        randr::set_crtc_config(
            &self.conn,
            crtc,
            res.timestamp,
            res.config_timestamp,
            c.x,
            c.y,
            mode,
            randr::Rotation::ROTATE0,
            &[output],
        )?
        .reply()?;
        self.refresh_mhz = refresh_mhz;
        self.crtc_state.insert(
            crtc,
            CrtcSnap {
                crtc,
                output,
                mode,
                x: c.x,
                y: c.y,
                width: w,
                height: h,
            },
        );
        crate::log!(
            "xvfb: output {} is {w}x{h} at {}.{:03} Hz",
            output,
            want_mhz / 1000,
            want_mhz % 1000
        );
        Ok(())
    }

    /// Gives Xvnc one RandR output and CRTC per desktop monitor through its
    /// private RFB socket (`SetDesktopSize`), with the X screen the bounding
    /// box. The connection stays open for Xvnc's frame clock.
    /// A refusal falls back to the old one-output model (and is logged once).
    fn apply_rfb_layout(&mut self, monitors: &[Monitor], w: u16, h: u16) {
        let rects: Vec<(i16, i16, u16, u16)> = monitors
            .iter()
            .filter(|m| m.width > 0 && m.height > 0)
            .map(|m| (m.x, m.y, m.width, m.height))
            .collect();
        if rects.is_empty() || w == 0 || h == 0 {
            return;
        }
        let layout = rfb::Layout::from_rects(w, h, &rects);
        let viewer = rfb::set_desktop_size(&self.rfb_socket, &layout);
        if let Err(e) = viewer.map(|v| self.rfb_viewer = Some(v)) {
            if self.rfb_layout || self.monitors.is_empty() {
                crate::warning!(
                    "xvfb: can't ask Xvnc for the one-output-per-monitor layout ({e}); \
                     keeping one output for the whole screen"
                );
            }
            self.rfb_layout = false;
            return;
        }
        // The request is applied asynchronously: wait for the X server to
        // report exactly the screens asked for (the RFB reply only repeats
        // this and Xvnc sends it with an update).
        let mut want: Vec<(i16, i16, u16, u16)> = layout
            .screens
            .iter()
            .map(|s| (s.x as i16, s.y as i16, s.width, s.height))
            .collect();
        want.sort();
        let mut got: Vec<(i16, i16, u16, u16)> = Vec::new();
        for _ in 0..100 {
            got = self
                .current_crtcs()
                .into_iter()
                .map(|c| (c.x, c.y, c.width, c.height))
                .collect();
            got.sort();
            if got == want {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if got != want {
            if self.rfb_layout || self.monitors.is_empty() {
                crate::warning!(
                    "xvfb: Xvnc did not take the one-output-per-monitor layout (wanted {want:?}, X has {got:?}); \
                     keeping one output for the whole screen"
                );
            }
            self.rfb_layout = false;
            return;
        }
        // the server resized the framebuffer and configured the outputs; take
        // the size it now reports (the bbox) as ours
        let g = self
            .conn
            .get_geometry(self.root)
            .ok()
            .and_then(|c| c.reply().ok());
        if let Some(g) = g
            && (g.width, g.height) != (self.width, self.height)
            && let Err(e) = self.adopt_size(g.width, g.height)
        {
            crate::warning!("xvfb: can't adopt Xvnc's new screen size: {e}");
        }
        self.conn.flush().ok();
        self.layout_ours = true;
        self.rfb_layout = true;
        if self.monitors.is_empty() {
            crate::log!(
                "xvfb: Xvnc laid out with one RandR output per monitor ({} monitor(s), {}x{})",
                layout.screens.len(),
                layout.width,
                layout.height
            );
        } else {
            crate::log!(
                "xvfb: Xvnc laid out again: {} monitor(s), {}x{}",
                layout.screens.len(),
                layout.width,
                layout.height
            );
        }
    }

    /// Sets the screen to `w`x`h`: by having Xwayland's compositor configure
    /// it, or through RandR (Xvnc).
    fn resize(&mut self, w: u16, h: u16, refresh_mhz: u32) -> Result<(), AnyError> {
        if let Some(r) = self.resizer.clone() {
            return match self.resize_by_host(&r, w, h)? {
                Some((w, h)) => {
                    crate::log!("xvfb: screen resized to {w}x{h}");
                    self.adopt_size(w, h)
                }
                None => Ok(()),
            };
        }
        self.resize_randr(w, h, refresh_mhz)
    }

    /// Asks Xwayland's compositor for `w`x`h` and waits (up to 3 s) for the
    /// root window to take it. The size it took, or `None` if it stayed.
    fn resize_by_host(
        &mut self,
        r: &wlhost::Resizer,
        w: u16,
        h: u16,
    ) -> Result<Option<(u16, u16)>, AnyError> {
        r.resize(w, h);
        let start = Instant::now();
        loop {
            let g = self.conn.get_geometry(self.root)?.reply()?;
            if (g.width, g.height) == (w, h) {
                self.refused = None;
                return Ok(Some((w, h)));
            }
            if !r.connected() {
                return Err("Xwayland left its compositor".into());
            }
            if start.elapsed() > Duration::from_secs(3) {
                // Xwayland clamps (320x200 .. 32767x32767): take what it did
                let (aw, ah) = r.acked();
                crate::warning!(
                    "xwayland: asked the X screen for {w}x{h} (Xwayland acknowledged {aw}x{ah}), it stays {}x{}",
                    g.width,
                    g.height
                );
                self.refused = Some((w, h));
                if (g.width, g.height) != (self.width, self.height) {
                    return Ok(Some((g.width, g.height)));
                }
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Sets the screen (and its one output) to `w`x`h` at `refresh_mhz` (0:
    /// any) through RandR, creating the mode. A listed mode of that size
    /// within half a percent (or 0.5 Hz) of the refresh X can state for it is
    /// reused (Xvnc's own ~60 Hz modes for a 60 Hz desktop).
    fn resize_randr(&mut self, w: u16, h: u16, refresh_mhz: u32) -> Result<(), AnyError> {
        let res = randr::get_screen_resources_current(&self.conn, self.root)?.reply()?;
        let (Some(&output), Some(&crtc)) = (res.outputs.first(), res.crtcs.first()) else {
            return Err("the X server has no RandR output".into());
        };
        let info = randr::get_output_info(&self.conn, output, res.config_timestamp)?.reply()?;
        let want_clock = crate::bridge::x11::randr::dot_clock(w, h, refresh_mhz);
        let want_mhz = (u64::from(want_clock) * 1000 / (u64::from(w) * u64::from(h)).max(1)) as u32;
        let fits = |m: &randr::ModeInfo| {
            refresh_mhz == 0 || same_refresh(crate::bridge::x11::randr::refresh_mhz(m), want_mhz)
        };
        let mode = match res
            .modes
            .iter()
            .find(|m| m.width == w && m.height == h && info.modes.contains(&m.id) && fits(m))
        {
            Some(m) => m.id,
            None => {
                let name = if refresh_mhz == 0 {
                    format!("{w}x{h}")
                } else {
                    format!("{w}x{h}_{}.{:02}", want_mhz / 1000, want_mhz % 1000 / 10)
                };
                let mi = randr::ModeInfo {
                    id: 0,
                    width: w,
                    height: h,
                    dot_clock: want_clock,
                    hsync_start: w,
                    hsync_end: w,
                    htotal: w,
                    hskew: 0,
                    vsync_start: h,
                    vsync_end: h,
                    vtotal: h,
                    name_len: name.len() as u16,
                    mode_flags: 0u32.into(),
                };
                let id = randr::create_mode(&self.conn, self.root, mi, name.as_bytes())?
                    .reply()?
                    .mode;
                randr::add_output_mode(&self.conn, output, id)?;
                id
            }
        };
        // The screen has to hold the CRTC at every step. Growing: the screen
        // first; shrinking: the CRTC first. When one side grows and the other
        // shrinks (a rotation: 1920x1080 -> 1080x1920), switch the CRTC off,
        // size the screen, switch it on, as xrandr and RealVNC do -- growing to
        // the union first showed X clients a 1920x1920 screen the desktop never
        // had, and x11vnc -xrandr once crashed on it (display matrix,
        // live_rotate_90).
        let set_crtc = |mode: u32, outputs: &[u32]| -> Result<(), AnyError> {
            randr::set_crtc_config(
                &self.conn,
                crtc,
                res.timestamp,
                res.config_timestamp,
                0,
                0,
                mode,
                randr::Rotation::ROTATE0,
                outputs,
            )?
            .reply()?;
            Ok(())
        };
        if (w > self.width && h < self.height) || (w < self.width && h > self.height) {
            set_crtc(0, &[])?;
            randr::set_screen_size(&self.conn, self.root, w, h, mm(w), mm(h))?;
            set_crtc(mode, &[output])?;
        } else {
            let (gw, gh) = (self.width.max(w), self.height.max(h));
            if (gw, gh) != (self.width, self.height) {
                randr::set_screen_size(&self.conn, self.root, gw, gh, mm(gw), mm(gh))?;
            }
            set_crtc(mode, &[output])?;
            if (gw, gh) != (w, h) {
                randr::set_screen_size(&self.conn, self.root, w, h, mm(w), mm(h))?;
            }
        }
        crate::log!("xvfb: screen resized to {w}x{h}");
        self.adopt_size(w, h)
    }

    /// The screen is `w`x`h` now (we or another client set it): size the
    /// shield and the shm segment for it, and draw the desktop on it.
    fn adopt_size(&mut self, w: u16, h: u16) -> Result<(), AnyError> {
        self.conn.configure_window(
            self.top,
            &ConfigureWindowAux::new()
                .width(u32::from(w))
                .height(u32::from(h)),
        )?;
        let len = w as usize * h as usize * 4;
        if len > self.shm.len {
            shm::detach(&self.conn, self.shm.seg)?;
            self.conn.sync()?;
            // the old mapping goes once the new one is in place
            self.shm = Shm::attach(&self.conn, len)?;
        }
        self.conn.sync()?;
        (self.width, self.height) = (w, h);
        self.push(&[(0, 0, w, h)])
    }

    /// A RandR change: ours (already applied by the time its events are
    /// read, so the size matches), or another client's. A resize goes to the
    /// desktop with `-dynres` (Xvnc); whatever the desktop can't follow, and
    /// an output left off, is put right once the client is done
    /// ([`settle`](Self::settle)).
    fn screen_changed(&mut self) -> Result<(), AnyError> {
        let g = self.conn.get_geometry(self.root)?.reply()?;
        let (w, h) = (g.width, g.height);
        // our own RFB layout (one output per monitor): the size follows it,
        // and this is not a client's resize to settle
        if std::mem::take(&mut self.layout_ours) {
            if (w, h) != (self.width, self.height) {
                self.adopt_size(w, h)?;
            }
            return Ok(());
        }
        if (w, h) == (self.width, self.height) {
            // the size is ours, but a client may have turned an output off
            // (RealVNC does, first thing in a resize)
            if !self.output_on()? {
                self.settle_at = Some(Instant::now() + SETTLE);
            }
            return Ok(());
        }
        crate::log!("xvfb: an X client resized the screen to {w}x{h}");
        self.adopt_size(w, h)?;
        self.settle_at = Some(Instant::now() + SETTLE);
        if !self.resizable {
            crate::warning!(
                "xvfb: Xvfb's screen size is fixed ({}x{}); putting it back (use -engine xvnc to let clients resize)",
                self.fixed.0,
                self.fixed.1
            );
            return Ok(());
        }
        if let Err(why) = self.dynres_target() {
            crate::warning!("xvfb: the desktop can't follow: {why}; putting the screen back");
            return Ok(());
        }
        // asked for once it stands (and the previous one is answered); a
        // newer size replaces it
        let now = Instant::now();
        self.dynres_next = Some(DynresNext {
            size: (w, h),
            since: now,
            due: now + DEBOUNCE,
        });
        Ok(())
    }

    /// Hands a client's screen size to the desktop, unless it has it already
    /// (then the screen just settles).
    fn dynres_ask(&mut self, next: DynresNext) -> Result<(), AnyError> {
        let (w, h) = next.size;
        if (w, h) == self.desktop_size() {
            self.settle_at = Some(Instant::now());
            return Ok(());
        }
        if !self.output_on()? {
            // the client may not have turned its output on yet (RealVNC sets
            // the screen size first); if it never does, this is no size
            // anyone asked to see (xrandr --off shrinks the screen to its
            // minimum), and the screen settles with its output on
            if next.since.elapsed() < SETTLE {
                self.dynres_next = Some(DynresNext {
                    due: Instant::now() + DEBOUNCE,
                    ..next
                });
            } else {
                self.settle_at = Some(Instant::now());
            }
            return Ok(());
        }
        match self.dynres_target() {
            Ok(key) => self.dynres_request(key, w, h),
            Err(why) => {
                crate::warning!("xvfb: the desktop can't follow: {why}");
                self.settle_at = Some(Instant::now());
                Ok(())
            }
        }
    }

    /// The desktop's size as the backend last reported it.
    fn desktop_size(&self) -> (u16, u16) {
        let s = self.server.screen.lock().unwrap();
        (s.width, s.height)
    }

    /// The desktop monitor a screen size can be carried to, or why none.
    fn dynres_target(&self) -> Result<u32, String> {
        if !self.server.config.dynres {
            return Err("dynamic resolution is off (see -dynres)".into());
        }
        let keys: Vec<u32> = {
            let s = self.server.screen.lock().unwrap();
            s.outputs
                .iter()
                .filter(|o| o.is_wayland())
                .map(|o| o.wl_name)
                .collect()
        };
        if keys.len() != 1 {
            return Err(format!(
                "the desktop has {} monitors, and a screen size names no one of them",
                keys.len()
            ));
        }
        if !self.server.dynres.available() {
            return Err("the compositor offers no way to change it".into());
        }
        Ok(keys[0])
    }

    /// Asks the backend for `w`x`h` on a helper thread (it blocks until the
    /// desktop has, or has not, changed; this thread carries the input).
    fn dynres_request(&mut self, key: u32, w: u16, h: u16) -> Result<(), AnyError> {
        let (server, tx) = (self.server.clone(), self.dynres_results.0.clone());
        // its own handle on the wake eventfd, valid however long it takes
        let wake = self.wake.try_clone()?;
        std::thread::Builder::new()
            .name("xvfb-dynres".into())
            .spawn(move || {
                let r = server.dynres.change_mode(key, w, h, DYNRES_TIMEOUT);
                let _ = tx.send(((w, h), r));
                let one: u64 = 1;
                unsafe { libc::write(wake.as_raw_fd(), (&one as *const u64).cast(), 8) };
            })?;
        self.dynres_out = Some((w, h));
        Ok(())
    }

    /// What the desktop made of a client's resize. A newer size set meanwhile
    /// is asked for next (by the loop); otherwise the screen settles, ending
    /// up as the desktop is, whatever came of it.
    fn dynres_answers(&mut self) -> Result<(), AnyError> {
        while let Ok(((w, h), r)) = self.dynres_results.1.try_recv() {
            self.dynres_out = None;
            match r {
                Ok(()) => crate::log!("xvfb: the desktop is now {w}x{h} too"),
                Err(e) => crate::warning!("xvfb: the desktop can't be {w}x{h} ({e})"),
            }
            if self.dynres_next.is_none() {
                self.settle_at = Some(self.settle_at.unwrap_or_else(Instant::now));
            }
        }
        Ok(())
    }

    /// Whether every output is on and inside the screen. With one output per
    /// monitor (Xvnc, built-in) no CRTC covers the whole screen any more, so
    /// this checks all of them, not just the first.
    fn output_on(&self) -> Result<bool, AnyError> {
        let res = randr::get_screen_resources_current(&self.conn, self.root)?.reply()?;
        if res.crtcs.is_empty() {
            return Ok(true); // nothing to turn on
        }
        let mut any = false;
        for &crtc in &res.crtcs {
            let c = randr::get_crtc_info(&self.conn, crtc, res.config_timestamp)?.reply()?;
            if c.mode == 0 || c.outputs.is_empty() {
                return Ok(false);
            }
            if c.x < 0
                || c.y < 0
                || c.x as i32 + c.width as i32 > self.width as i32
                || c.y as i32 + c.height as i32 > self.height as i32
            {
                return Ok(false);
            }
            any = true;
        }
        Ok(any)
    }

    /// After other clients' RandR changes: the screen goes back to the
    /// desktop's size (Xvfb: its fixed size) unless the desktop took the
    /// client's, and an output left off is turned back on.
    fn settle(&mut self) -> Result<(), AnyError> {
        self.restore_changed_outputs()?;
        let target = if self.resizable {
            self.desktop_size()
        } else {
            self.fixed
        };
        if target.0 == 0 || target.1 == 0 {
            return Ok(());
        }
        if (self.width, self.height) != target {
            crate::log!(
                "xvfb: the screen is {}x{} but {} {}x{}; putting it back",
                self.width,
                self.height,
                if self.resizable {
                    "the desktop is"
                } else {
                    "Xvfb's size is"
                },
                target.0,
                target.1
            );
        } else if !self.output_on()? {
            crate::log!("xvfb: an X client left the screen's output off; turning it back on");
        } else {
            return Ok(());
        }
        self.resize(target.0, target.1, self.refresh_mhz)
    }

    /// RandR 1.5 monitors named and placed like the desktop's outputs; the
    /// desktop's primary output is the primary monitor (`xrandr --listmonitors`
    /// puts the `*` there), the first one if it names none.
    /// RandR 1.5 monitors named and placed like the desktop's outputs; the
    /// desktop's primary output is the primary monitor (`xrandr --listmonitors`
    /// puts the `*` there) and RandR's primary output too, the first one if it
    /// names none. Each monitor's RandR 1.5 monitor is bound to the output
    /// whose CRTC sits at that monitor's rectangle (with Xvnc's RFB layout
    /// there is one per monitor; Xvfb keeps its single one).
    fn set_monitors(&mut self, monitors: &[Monitor]) -> Result<(), AnyError> {
        for atom in self.monitor_atoms.drain(..) {
            randr::delete_monitor(&self.conn, self.root, atom)?;
        }
        let res = randr::get_screen_resources_current(&self.conn, self.root)?.reply()?;
        // output id -> its CRTC rectangle
        let mut out_rects: Vec<(u32, i16, i16, u16, u16)> = Vec::new();
        for &crtc in &res.crtcs {
            let c = randr::get_crtc_info(&self.conn, crtc, res.config_timestamp)?.reply()?;
            for &output in &c.outputs {
                out_rects.push((output, c.x, c.y, c.width, c.height));
            }
        }
        let primary = primary_index(monitors);
        let mut used: Vec<u32> = Vec::new();
        let mut monitor_outputs: Vec<Option<u32>> = Vec::with_capacity(monitors.len());
        for m in monitors {
            let found = out_rects
                .iter()
                .find(|(o, x, y, w, h)| {
                    !used.contains(o) && *x == m.x && *y == m.y && *w == m.width && *h == m.height
                })
                .or_else(|| {
                    // Xvfb (and a one-output Xvnc before the RFB layout):
                    // the single output stands for the first monitor
                    out_rects.iter().find(|(o, ..)| !used.contains(o))
                })
                .map(|&(o, ..)| o);
            if let Some(o) = found {
                used.push(o);
            }
            monitor_outputs.push(found);
        }
        self.monitor_outputs = monitor_outputs.iter().flatten().copied().collect();
        // RandR's primary output: GNOME's primary monitor (RandR 1.3's
        // RRSetOutputPrimary is server state, no driver needed)
        let x_primary = monitor_outputs.get(primary).copied().flatten().or_else(|| {
            // another client's radius (Xvnc repurposes the outputs while it
            // writes its layout): the output at the monitor's rectangle
            let m = monitors.get(primary)?;
            out_rects
                .iter()
                .rev()
                .find(|(_, x, y, w, h)| (*x, *y, *w, *h) == (m.x, m.y, m.width, m.height))
                .map(|&(o, ..)| o)
        });
        if let Some(o) = x_primary
            && let Err(e) = randr::set_output_primary(&self.conn, self.root, o)
        {
            crate::vlog!("xvfb: can't set RandR's primary output: {e}");
        }
        for (i, m) in monitors.iter().enumerate() {
            let Monitor {
                name,
                x,
                y,
                width: w,
                height: h,
                scale,
                ..
            } = m;
            let (mw, mh) = (
                u16::try_from((u32::from(*w) + *scale / 2) / (*scale).max(1)).unwrap_or(*w),
                u16::try_from((u32::from(*h) + *scale / 2) / (*scale).max(1)).unwrap_or(*h),
            );
            let atom = self.conn.intern_atom(false, name)?.reply()?.atom;
            let outputs = monitor_outputs
                .get(i)
                .copied()
                .flatten()
                .into_iter()
                .collect();
            randr::set_monitor(
                &self.conn,
                self.root,
                randr::MonitorInfo {
                    name: atom,
                    primary: i == primary,
                    automatic: false,
                    x: *x,
                    y: *y,
                    width: *w,
                    height: *h,
                    // RandR mm is the logical size at 96 dpi (HiDPI: 96*S)
                    width_in_millimeters: mm(mw),
                    height_in_millimeters: mm(mh),
                    outputs,
                },
            )?;
            self.monitor_atoms.push(atom);
        }
        self.monitor_rects = monitor_outputs
            .iter()
            .zip(monitors)
            .map(|(o, m)| o.map(|o| (o, m.x, m.y, m.width, m.height)))
            .collect();
        self.monitor_names = monitors.iter().map(|m| m.name.clone()).collect();
        self.conn.sync()?;
        Ok(())
    }

    /// The output that carries desktop monitor `i`, as X has it now (the
    /// `VNC-<n>` output Xvnc made for the monitor's RFB screen, whose id is
    /// `n + 1`, wins; else an output at the monitor's rectangle; else the
    /// monitor's own output), or `None` while Xvnc's outputs are not there
    /// (its layout is being written).
    fn primary_target(&mut self, i: usize, x_primary: u32) -> Result<Option<u32>, AnyError> {
        let Some((fallback, x, y, w, h)) = self.monitor_rects.get(i).copied().flatten().or(self
            .monitor_rects
            .iter()
            .flatten()
            .next()
            .copied())
        else {
            return Ok(None);
        };
        let crtc_rects: Vec<(u32, (i16, i16, u16, u16))> = self
            .current_crtcs()
            .into_iter()
            .map(|c| (c.output, (c.x, c.y, c.width, c.height)))
            .collect();
        if crtc_rects.is_empty() {
            return Ok(None);
        }
        // each live output with its `VNC-<n>` number, if it has one
        let outputs: Vec<(u32, Option<u32>)> = crtc_rects
            .iter()
            .map(|&(o, _)| (o, self.output_number(o)))
            .collect();
        let number = rfb_output_number(i);
        let at_rect: Vec<(u32, Option<u32>)> = crtc_rects
            .iter()
            .zip(&outputs)
            .filter(|((_, r), _)| *r == (x, y, w, h))
            .map(|(&(o, _), &(_, n))| (o, n))
            .collect();
        let named = outputs
            .iter()
            .find(|&(_, n)| *n == Some(number))
            .map(|&(o, _)| o);
        let Some(output) = primary_output_for(fallback, named, &at_rect) else {
            // mirrored outputs at the monitor's rectangle, none named for
            // it: which one is the primary is not known, so X's is left as
            // it is (once said, not on every sync)
            if !self.primary_mirrored {
                self.primary_mirrored = true;
                crate::warning!(
                    "xvfb: {} outputs sit at the desktop primary monitor's rectangle and none \
                     is named for its RFB screen; leaving RandR's primary output as it is",
                    at_rect.len()
                );
            }
            return Ok(Some(x_primary));
        };
        self.primary_mirrored = false;
        Ok(Some(output))
    }

    /// The desktop's primary monitor changed while Xvnc's RFB layout stayed
    /// the same (V22). Xvnc names no primary: it keeps its RandR state
    /// (`vncRandRUpdateSetTime`), carries the primary over from it and lays
    /// its outputs out from it (while it is writing an RFB screen layout,
    /// `randr_select_timestamps`) - so its first update after a primary
    /// change shows the old primary even when X and the desktop were 1:1 a
    /// moment before, and nothing re-reads it until something reconfigures
    /// the layout. The desktop is the authority: X's primary is moved here to
    /// the target output - the `VNC-<n>` output Xvnc created for the
    /// monitor's RFB screen, at the monitor's rectangle, not the primary now.
    /// The RandR 1.5 monitors are not rebuilt, so a client's `>`/`=`
    /// arrangements (and any other data) stay. Reading X's primary back says
    /// whether Xvnc wrote over it; [`PrimaryFollow`] bounds the tries, and
    /// ends them once the change has settled.
    fn follow_primary(&mut self, i: usize, output: u32) -> Result<(), AnyError> {
        let x_primary = self.x_primary()?;
        if x_primary == output {
            return Ok(());
        }
        randr::set_output_primary(&self.conn, self.root, output)?;
        self.conn.sync()?;
        let now = self.x_primary()?;
        if now != output {
            return Err(format!("X still has primary output {now}, not {output}").into());
        }
        let outputs: Vec<(u32, Option<u32>)> = self
            .current_crtcs()
            .into_iter()
            .map(|c| (c.output, self.output_number(c.output)))
            .collect();
        crate::vlog!(
            "xvfb: the desktop's primary is {:?}: RandR's primary output is now {output} \
             (RFB screen {}); X had {x_primary}; outputs {outputs:?}",
            self.monitor_names
                .get(i)
                .map(|n| String::from_utf8_lossy(n).into_owned()),
            i + 1
        );
        Ok(())
    }

    /// RandR's primary output as X has it now (0 when X names none).
    fn x_primary(&self) -> Result<u32, AnyError> {
        Ok(randr::get_output_primary(&self.conn, self.root)?
            .reply()?
            .output)
    }

    /// The output's name (`VNC-<n>` on Xvnc: the output it made for RFB screen
    /// `n`, whose id is `n + 1`).
    fn output_number(&self, o: u32) -> Option<u32> {
        let info = randr::get_output_info(&self.conn, o, 0)
            .ok()?
            .reply()
            .ok()?;
        String::from_utf8_lossy(&info.name)
            .strip_prefix("VNC-")?
            .parse::<u32>()
            .ok()
    }

    // ---- per-output mode emulation (option B) ----

    /// Every CRTC's mode and position, as the X server has it now.
    fn current_crtcs(&self) -> Vec<CrtcSnap> {
        let Ok(res) = randr::get_screen_resources_current(&self.conn, self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &crtc in &res.crtcs {
            let Ok(c) = randr::get_crtc_info(&self.conn, crtc, res.config_timestamp)
                .ok()
                .and_then(|x| x.reply().ok())
                .ok_or(())
            else {
                continue;
            };
            let Some(&output) = c.outputs.first() else {
                continue;
            };
            out.push(CrtcSnap {
                crtc,
                output,
                mode: c.mode,
                x: c.x,
                y: c.y,
                width: c.width,
                height: c.height,
            });
        }
        out
    }

    /// Records the layout that is the desktop's, to restore after a client's
    /// mode change and to tell a real change from our own reconfiguration.
    fn refresh_crtc_state(&mut self) {
        self.crtc_state = self
            .current_crtcs()
            .into_iter()
            .map(|c| (c.crtc, c))
            .collect();
    }

    /// Puts one CRTC back at `s` (its mode and position).
    fn set_crtc_to(&self, s: &CrtcSnap) -> Result<(), AnyError> {
        let res = randr::get_screen_resources_current(&self.conn, self.root)?.reply()?;
        if !res.modes.iter().any(|m| m.id == s.mode) || s.mode == 0 {
            return Err(format!("mode {} is gone", s.mode).into());
        }
        randr::set_crtc_config(
            &self.conn,
            s.crtc,
            res.timestamp,
            res.config_timestamp,
            s.x,
            s.y,
            s.mode,
            randr::Rotation::ROTATE0,
            &[s.output],
        )?
        .reply()?;
        Ok(())
    }

    /// Puts back every CRTC a client changed without an emulated mode (a
    /// resize that was not a game going fullscreen). Returns whether one was.
    fn restore_changed_outputs(&mut self) -> Result<bool, AnyError> {
        let current = self.current_crtcs();
        let mut restored = false;
        for c in &current {
            if self.emulated.iter().any(|e| e.crtc == c.crtc) {
                continue;
            }
            let Some(old) = self.crtc_state.get(&c.crtc).copied() else {
                continue;
            };
            if *c == old {
                continue;
            }
            match self.set_crtc_to(&old) {
                Ok(()) => {
                    crate::log!(
                        "xvfb: an X client changed CRTC {} to {}x{}+{}+{} (mode {}); putting it back",
                        c.crtc,
                        c.width,
                        c.height,
                        c.x,
                        c.y,
                        c.mode
                    );
                    restored = true;
                }
                Err(e) => crate::vlog!("xvfb: can't restore CRTC {}: {e}", c.crtc),
            }
        }
        if restored {
            self.refresh_crtc_state();
        }
        Ok(restored)
    }

    /// Whether `w` still says it is fullscreen (`_NET_WM_STATE`).
    fn has_fullscreen_state(&self, w: Window) -> bool {
        self.conn
            .get_property(false, w, self.net_wm_state_atom, AtomEnum::ATOM, 0, 64)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| {
                r.value32()
                    .map(|mut v| v.any(|a| a == self.fullscreen_atom))
            })
            .unwrap_or(false)
    }

    /// Whether the reverse thread still has the emulated-mode property on `w`.
    fn has_emulated_mode(&self, w: Window) -> bool {
        self.conn
            .get_property(false, w, self.emulated_mode_atom, AtomEnum::CARDINAL, 0, 6)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.count() >= 6))
            .unwrap_or(false)
    }

    /// The mapped fullscreen window covering `rect` (at least half of it), if
    /// any: the game a mode change is emulated for.
    fn fullscreen_window(&self, rect: (i16, i16, u16, u16)) -> Option<Window> {
        let tree = self.conn.query_tree(self.root).ok()?.reply().ok()?;
        for w in tree.children {
            if w == self.top {
                continue;
            }
            let Ok(attrs) = self.conn.get_window_attributes(w).ok()?.reply() else {
                continue;
            };
            if attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            let Ok(prop) = self
                .conn
                .get_property(false, w, self.net_wm_state_atom, AtomEnum::ATOM, 0, 64)
                .ok()?
                .reply()
            else {
                continue;
            };
            let fullscreen = prop
                .value32()
                .is_some_and(|mut v| v.any(|a| a == self.fullscreen_atom));
            if !fullscreen {
                continue;
            }
            let Ok(g) = self.conn.get_geometry(w).ok()?.reply() else {
                continue;
            };
            let Ok(p) = self
                .conn
                .translate_coordinates(w, self.root, 0, 0)
                .ok()?
                .reply()
            else {
                continue;
            };
            let (x, y) = (i64::from(p.dst_x), i64::from(p.dst_y));
            let (x2, y2) = (x + i64::from(g.width), y + i64::from(g.height));
            let (rx, ry) = (i64::from(rect.0), i64::from(rect.1));
            let (rx2, ry2) = (rx + i64::from(rect.2), ry + i64::from(rect.3));
            let overlap = (x2.min(rx2) - x.max(rx)).max(0) * (y2.min(ry2) - y.max(ry)).max(0);
            // A fullscreen game often keeps its small mode-sized X window
            // (1024x768 on a 1920x1080 monitor is under half the monitor's
            // area): a fullscreen window whose centre is on the monitor is
            // on that monitor too.
            let (cx, cy) = ((x + x2) / 2, (y + y2) / 2);
            let centred = cx >= rx && cx < rx2 && cy >= ry && cy < ry2;
            if overlap * 2 >= i64::from(rect.2) * i64::from(rect.3) || centred {
                return Some(w);
            }
        }
        None
    }

    /// A CRTC changed: ours (already in `crtc_state`), a client restoring the
    /// desktop mode, a game going fullscreen at another mode (emulated), or a
    /// resize with no fullscreen window (refused).
    fn consider_crtc_change(&mut self, cc: &randr::CrtcChange) {
        if !self.server.config.showwindows {
            // no emulation without -showwindows: a client's per-output mode
            // change is refused, as before (the whole-screen path is settle)
            if let Err(e) = self.restore_changed_outputs() {
                crate::vlog!("xvfb: can't restore an output after a client's mode change: {e}");
            }
            return;
        }
        let Some(now) = self.current_crtcs().into_iter().find(|c| c.crtc == cc.crtc) else {
            return;
        };
        // an emulated output already at this mode: its own event
        if self
            .emulated
            .iter()
            .any(|e| e.crtc == now.crtc && (now.width, now.height) == e.mode)
        {
            return;
        }
        let Some(old) = self.crtc_state.get(&now.crtc).copied() else {
            self.refresh_crtc_state();
            return;
        };
        if now == old {
            return;
        }
        // the client put the desktop's mode back (many games do on leave)
        let desktop = self.monitors.iter().any(|m| {
            now.x == m.x && now.y == m.y && now.width == m.width && now.height == m.height
        });
        if desktop {
            if self.emulated.iter().any(|e| e.crtc == now.crtc) {
                self.leave_mode_for_crtc(now.crtc, false);
                crate::log!(
                    "xvfb: a client restored CRTC {} to the desktop mode {}x{}",
                    now.crtc,
                    now.width,
                    now.height
                );
            }
            self.crtc_state.insert(now.crtc, now);
            return;
        }
        let Some(mon) = self
            .monitors
            .iter()
            .find(|m| {
                old.x == m.x && old.y == m.y && old.width == m.width && old.height == m.height
            })
            .cloned()
        else {
            // an output that is not one of the desktop's: leave it alone
            self.crtc_state.insert(now.crtc, now);
            return;
        };
        let rect = (mon.x, mon.y, mon.width, mon.height);
        if let Some(w) = self.fullscreen_window(rect) {
            if self.emulated.iter().any(|e| e.crtc == now.crtc) {
                self.leave_mode_for_crtc(now.crtc, false);
            }
            let vals = [
                mon.x.max(0) as u32,
                mon.y.max(0) as u32,
                u32::from(mon.width),
                u32::from(mon.height),
                u32::from(now.width),
                u32::from(now.height),
            ];
            if let Err(e) = self.conn.change_property32(
                x11rb::protocol::xproto::PropMode::REPLACE,
                w,
                self.emulated_mode_atom,
                AtomEnum::CARDINAL,
                &vals,
            ) {
                crate::warning!(
                    "xvfb: can't mark {w:#x} as a mode-emulated fullscreen window: {e}"
                );
                return;
            }
            // the focus leaving this window is a leave case (Alt+Tab)
            let _ = self.conn.change_window_attributes(
                w,
                &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::FOCUS_CHANGE | EventMask::PROPERTY_CHANGE),
            );
            self.crtc_state.insert(now.crtc, now);
            self.emulated.push(EmulatedMode {
                crtc: now.crtc,
                window: w,
                old,
                mode: (now.width, now.height),
            });
            crate::log!(
                "xvfb: {w:#x} switched CRTC {} from {}x{} to {}x{}: emulating the mode on monitor {}x{}+{}+{}",
                now.crtc,
                old.width,
                old.height,
                now.width,
                now.height,
                mon.width,
                mon.height,
                mon.x,
                mon.y
            );
            return;
        }
        crate::warning!(
            "xvfb: an X client switched CRTC {} to {}x{} with no fullscreen window on monitor {}x{}+{}+{}; putting it back",
            now.crtc,
            now.width,
            now.height,
            mon.width,
            mon.height,
            mon.x,
            mon.y
        );
        if let Err(e) = self.set_crtc_to(&old) {
            crate::vlog!("xvfb: can't put CRTC {} back: {e}", now.crtc);
        }
    }

    /// Ends the emulation of `crtc`, restoring the desktop's mode unless
    /// `keep_current` (the client restored it itself).
    fn leave_mode_for_crtc(&mut self, crtc: u32, keep_current: bool) {
        let Some(i) = self.emulated.iter().position(|e| e.crtc == crtc) else {
            return;
        };
        let em = self.emulated.remove(i);
        self.end_emulation(&em, keep_current);
    }

    /// Ends every emulation of `window` (unfullscreen, minimise, Alt+Tab,
    /// the window going away).
    fn leave_mode_for_window(&mut self, window: Window, keep_current: bool) {
        let mut ended = Vec::new();
        let mut i = 0;
        while i < self.emulated.len() {
            if self.emulated[i].window == window {
                ended.push(self.emulated.remove(i));
            } else {
                i += 1;
            }
        }
        for em in &ended {
            self.end_emulation(em, keep_current);
        }
    }

    fn end_emulation(&mut self, em: &EmulatedMode, keep_current: bool) {
        let _ = self
            .conn
            .delete_property(em.window, self.emulated_mode_atom);
        if !keep_current {
            if let Err(e) = self.set_crtc_to(&em.old) {
                crate::vlog!(
                    "xvfb: can't restore CRTC {} to {}x{}: {e}",
                    em.crtc,
                    em.old.width,
                    em.old.height
                );
            } else {
                crate::log!(
                    "xvfb: {:#x} left its mode: CRTC {} back to {}x{}+{}+{}",
                    em.window,
                    em.crtc,
                    em.old.width,
                    em.old.height,
                    em.old.x,
                    em.old.y
                );
                self.crtc_state.insert(em.crtc, em.old);
            }
        }
    }

    /// Every mode is restored when the desktop's monitor layout changes (the
    /// RFB layout reconfigures the outputs anyway, and a monitor may be gone).
    fn leave_all_modes(&mut self) {
        let list = std::mem::take(&mut self.emulated);
        for em in &list {
            if let Err(e) = self
                .conn
                .delete_property(em.window, self.emulated_mode_atom)
            {
                crate::vlog!("xvfb: can't clear the emulated-mode property: {e}");
            }
        }
        if !list.is_empty() {
            crate::log!(
                "xvfb: the desktop's monitors changed: restoring {} emulated mode(s)",
                list.len()
            );
        }
        self.refresh_crtc_state();
    }

    /// Restores modes whose window went away or was minimised (something a
    /// client that crashed never tells us).
    fn restore_orphaned_modes(&mut self) {
        let mut gone = Vec::new();
        for em in &self.emulated {
            match self
                .conn
                .get_window_attributes(em.window)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                Some(a) if a.map_state == MapState::VIEWABLE => {}
                _ => gone.push(em.window),
            }
        }
        for w in gone {
            self.leave_mode_for_window(w, false);
        }
    }

    fn housekeeping(&mut self) -> Result<(), AnyError> {
        self.target.stats.report();
        self.sync_screen()?;
        self.restore_orphaned_modes();
        self.keep_reverse()?;
        self.sync_cursor()?;
        if let Some(c) = self.clip.as_mut() {
            c.poll(&self.conn, &self.server)?;
        }
        // who is connected, and is anyone watching (holding a DAMAGE object)?
        let clients = res::query_clients(&self.conn)?.reply()?.clients;
        let mut bases = Vec::with_capacity(clients.len());
        let mut watching = false;
        for c in clients {
            if c.resource_base == self.own_base {
                continue;
            }
            bases.push(c.resource_base);
            // -showwindows: the reverse thread's DAMAGE objects watch the shown
            // windows, not the desktop picture (else showing any window would
            // start the whole capture session; games.md finding 2, review F5)
            if reverse::is_reverse_client(c.resource_base) {
                continue;
            }
            if let Ok(r) = res::query_client_resources(&self.conn, c.resource_base)?.reply() {
                if std::env::var_os("XWLBRIDGE_XRES_DEBUG").is_some_and(|v| !v.is_empty()) {
                    let names: Vec<String> = r
                        .types
                        .iter()
                        .map(|t| {
                            let n = self
                                .conn
                                .get_atom_name(t.resource_type)
                                .ok()
                                .and_then(|c| c.reply().ok())
                                .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                                .unwrap_or_default();
                            format!("{n}={}", t.count)
                        })
                        .collect();
                    crate::warning!("xvfb: client {:#x}: {}", c.resource_base, names.join(" "));
                }
                watching |= r
                    .types
                    .iter()
                    .any(|t| t.resource_type == self.damage_atom && t.count > 0);
            }
        }
        self.damage_watching = watching;
        self.update_watching()?;
        if bases.iter().any(|b| !self.clients.contains(b)) || bases.len() < self.clients.len() {
            if self.clients.iter().any(|b| !bases.contains(b))
                && !self.recording.load(Ordering::Acquire)
                && !self.server.config.xtestpersist
            {
                self.release_orphaned_input()?;
            }
            self.clients = bases;
        }
        self.sync_keymap();
        Ok(())
    }

    /// Uploads the compositor keymap if it changed (or a failed upload is due
    /// a retry: a transient failure must not leave the X server on the wrong
    /// layout). At every housekeeping round, and when the keymap's change
    /// wakes us (`Server::keymap_notify`).
    fn sync_keymap(&mut self) {
        let generation = self.server.keymap_gen.load(Ordering::Acquire);
        let due = self
            .keymap_retry
            .is_none_or(|(g, at, _)| g != generation || Instant::now() >= at);
        if generation != self.keymap_gen && due {
            // loud for a new keymap's first failure, quiet for its retries
            let first = self.keymap_retry.is_none_or(|(g, ..)| g != generation);
            if self.upload_keymap(first) {
                self.keymap_gen = generation;
                self.keymap_retry = None;
                self.read_mapping();
            } else {
                let delay = match self.keymap_retry {
                    Some((g, _, d)) if g == generation => (d * 2).min(KEYMAP_RETRY_MAX),
                    _ => KEYMAP_RETRY,
                };
                self.keymap_retry = Some((generation, Instant::now() + delay, delay));
            }
        }
        self.sync_reverse_input();
    }

    /// `-reverseinput` without `-showwindows`: the reverse keyboards get the
    /// desktop's keymap whole and its active layout as their group
    /// (`reverse::keymap::ReverseInput`), each when it changed or a retry is
    /// due. With `-showwindows` the reverse thread does it (from the keymap
    /// and the layout its own keyboard is told).
    fn sync_reverse_input(&mut self) {
        let Some(master) = self.reverse.as_ref().map(|d| d.keyboard) else {
            return;
        };
        if self.server.config.showwindows {
            return;
        }
        let group = self.server.keymap_group.load(Ordering::Acquire);
        // (copied only when something is due: a round is every half second)
        let text = {
            let text = self.server.keymap_text.lock().unwrap();
            match text.as_deref() {
                Some(t) if self.reverse_input.due(t, group, Instant::now()).is_some() => {
                    t.to_owned()
                }
                _ => return,
            }
        };
        self.reverse_input.sync(
            &self.conn,
            self.display,
            &self.auth.file,
            master,
            &text,
            group,
        );
    }

    /// Starts or stops capture for our clients: one holds a DAMAGE object, or
    /// read the root's pixels lately. The desktop is copied onto the root
    /// only meanwhile, so once one starts watching the whole of it goes
    /// there (it may have changed unseen, a session being up for input).
    fn update_watching(&mut self) -> Result<(), AnyError> {
        let last_read = self.root_reads.load(Ordering::Relaxed);
        let reading = last_read != 0 && now_ms().saturating_sub(last_read) < READ_GATE_MS;
        let watching = self.damage_watching || reading;
        if watching == self.watching {
            return Ok(());
        }
        crate::vlog!(
            "xvfb: {}",
            match (watching, self.damage_watching) {
                (true, true) => "a client is watching",
                (true, false) => "a client is reading the screen",
                (false, _) => "nobody is watching",
            }
        );
        self.watching = watching;
        self.server.damage.set_external(watching, None);
        if watching {
            self.push(&[(0, 0, self.width, self.height)])?;
        }
        Ok(())
    }

    /// Releases what the RECORD thread found departed clients left held: at
    /// once, or once a one-shot client's lingering holds are due.
    fn release_departed(&mut self) -> Result<(), AnyError> {
        let mut now = Vec::new();
        while let Ok(list) = self.releases.try_recv() {
            now.extend(list);
        }
        let lingered = record::lock(&self.holds).expire(Instant::now());
        for &(type_, detail) in now.iter().chain(&lingered) {
            xtest::fake_input(&self.conn, type_, detail, 0, self.root, 0, 0, 0)?;
        }
        if !now.is_empty() || !lingered.is_empty() {
            self.conn.flush()?;
        }
        if !now.is_empty() {
            crate::log!(
                "released {} key(s)/button(s) a disconnected X client was holding",
                now.len()
            );
        }
        if !lingered.is_empty() {
            crate::log!(
                "released {} key(s)/button(s) a disconnected X client was holding \
                 (a one-shot client's; no X client released them in time)",
                lingered.len()
            );
        }
        Ok(())
    }

    /// Without RECORD: a client went away: Xorg keeps whatever it held down via XTest, which
    /// would stay down on the desktop too. Release it (the releases come back
    /// as raw events and reach the compositor like any other). Who held what
    /// is unknown here, so everything goes, at once (nothing lingers; under
    /// `-xtestpersist` this isn't called for a departure). Also called by a
    /// restarted agent, for what nobody can release any more.
    fn release_orphaned_input(&mut self) -> Result<(), AnyError> {
        let keys = self.conn.query_keymap()?.reply()?.keys;
        let mut released = 0;
        for (i, byte) in keys.iter().enumerate() {
            for bit in 0..8 {
                if byte & (1 << bit) != 0 {
                    let kc = (i * 8 + bit) as u8;
                    xtest::fake_input(&self.conn, KEY_RELEASE, kc, 0, self.root, 0, 0, 0)?;
                    released += 1;
                }
            }
        }
        let mask = u16::from(self.conn.query_pointer(self.root)?.reply()?.mask);
        for (button, bit) in [(1u8, 8u16), (2, 9), (3, 10), (4, 11), (5, 12)] {
            if mask & (1 << bit) != 0 {
                xtest::fake_input(&self.conn, BUTTON_RELEASE, button, 0, self.root, 0, 0, 0)?;
                released += 1;
            }
        }
        if released > 0 {
            crate::log!(
                "xvfb: released {released} key(s)/button(s) held by a client that went away"
            );
        }
        Ok(())
    }

    /// Makes Xvfb's keyboard the compositor's, so keycodes and keysyms agree.
    /// Returns whether it did (or there is nothing to upload); a failure is
    /// logged as a warning when `loud`, else only with -verbose (retries).
    fn upload_keymap(&self, loud: bool) -> bool {
        let Some(text) = self.server.keymap_text.lock().unwrap().clone() else {
            return true;
        };
        // A compositor keymap (libxkbcommon) can't go to an X server verbatim:
        // it has keycodes up to ~700 and features XKB's protocol rejects. It
        // names the xkeyboard-config components it was built from, though, and
        // compiling those from the X server's own data (what setxkbmap does)
        // gives the same keys, X-compatible.
        let group = self.server.keymap_group.load(Ordering::Acquire);
        let keymap = include_keymap(&text, group).unwrap_or_else(|| {
            if group != 0 {
                crate::warning!(
                    "xvfb: the compositor keymap names no components, so its layout {group} \
                     can't be picked out; X clients see its first"
                );
            }
            // (GNOME 46's): with as many key types as the core keyboards hold, or the X server may refuse it
            reverse::keymap::pad_types(&text, self.core_keyboard_types()).into_owned()
        });
        let ran = run_xkbcomp(&keymap, self.display, &self.auth.file, None);
        match ran {
            Ok(()) => {
                crate::log!("xvfb: uploaded the compositor keymap");
                self.publish_rules_names();
                true
            }
            Err(e) => {
                if loud {
                    crate::warning!(
                        "xvfb: can't upload the compositor keymap, so X clients may type \
                         the wrong characters for a non-US layout (retrying): {e}"
                    );
                } else {
                    crate::vlog!("xvfb: keymap upload failed again: {e}");
                }
                false
            }
        }
    }
}

impl Agent {
    /// The most key types the core keyboard or a keyboard attached to it holds (an upload without a device reaches
    /// them all, and the X server checks each: `reverse::keymap::pad_types`); 0 if unknown.
    fn core_keyboard_types(&self) -> usize {
        use x11rb::protocol::xkb::ConnectionExt as _;
        let core = self
            .conn
            .xkb_get_state(xkb::ID::USE_CORE_KBD.into())
            .map_err(AnyError::from)
            .and_then(|c| c.reply().map_err(AnyError::from));
        let keyboards = core
            .and_then(|s| reverse::keymap::keyboards_of(&self.conn, u16::from(s.device_id)))
            .unwrap_or_default();
        keyboards
            .iter()
            .map(|&k| reverse::keymap::keyboard_types(&self.conn, k))
            .max()
            .unwrap_or(0)
    }

    /// `_XKB_RULES_NAMES` on the root, as setxkbmap leaves it: xkbcomp loads a
    /// keymap without touching it, so `setxkbmap -query` (and whatever else
    /// reads it) would go on naming the X server's default layout ("us") for
    /// any desktop layout. Left as it is when the layout isn't known.
    fn publish_rules_names(&self) {
        use x11rb::protocol::xproto::{AtomEnum, PropMode};
        let rules = self
            .server
            .keymap
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|t| t.xkb.rules.clone());
        let Some(r) = rules else {
            crate::vlog!(
                "xvfb: the desktop's layout has no known rules names; _XKB_RULES_NAMES left as it is"
            );
            return;
        };
        let result = (|| -> Result<(), AnyError> {
            let atom = self
                .conn
                .intern_atom(
                    false,
                    crate::bridge::x11::xkb::RULES_NAMES_PROPERTY.as_bytes(),
                )?
                .reply()?
                .atom;
            self.conn
                .change_property8(
                    PropMode::REPLACE,
                    self.root,
                    atom,
                    AtomEnum::STRING,
                    &r.property(),
                )?
                .check()?;
            Ok(())
        })();
        match result {
            Ok(()) => crate::vlog!(
                "xvfb: _XKB_RULES_NAMES {}, {}, {}, {:?}",
                r.rules,
                r.model,
                r.layout,
                r.variant
            ),
            Err(e) => crate::vlog!("xvfb: can't set _XKB_RULES_NAMES: {e}"),
        }
    }
}

/// Compiles `keymap` into X display `:display` with xkbcomp (connecting with
/// the engine's cookie in `xauthority`), the source fed on stdin: no temp
/// file, so a full or hostile temp dir can't make it fail or block it (another
/// local user could take a predictable name first) and nothing is left behind.
/// Onto the core keyboard and its slaves (`device` None), or that one device.
fn run_xkbcomp(
    keymap: &str,
    display: u32,
    xauthority: &Path,
    device: Option<u16>,
) -> io::Result<()> {
    use std::process::Stdio;
    let _ours = OwnXkbcomp::start();
    let mut child = crate::childenv::pin_x11(&mut Command::new("xkbcomp"))
        .args(xkbcomp_args(display, device))
        .env("XAUTHORITY", xauthority)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("can't run xkbcomp (install x11-xkb-utils): {e}"),
            )
        })?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let source = keymap.to_owned();
    // a writer thread: xkbcomp may fill its stderr before it has read all of
    // a large keymap, so writing and reading must not wait on each other
    let writer = std::thread::spawn(move || {
        use std::io::Write;
        stdin.write_all(source.as_bytes())
        // stdin drops here: xkbcomp sees the end of the source
    });
    let out = child.wait_with_output()?;
    let wrote = writer
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("keymap writer panicked")));
    if !out.status.success() {
        // (a write error then is just xkbcomp having quit early)
        let why = xkbcomp_failure(&String::from_utf8_lossy(&out.stderr));
        return Err(io::Error::other(format!(
            "xkbcomp failed ({}): {why}",
            out.status
        )));
    }
    wrote
}

/// What xkbcomp's `stderr` says went wrong: its first four lines that are not warnings (a warning is a line
/// beginning with "Warning" and the indented lines after it; a libxkbcommon keymap text gets several before the
/// X server's error), or its first four lines if all are.
fn xkbcomp_failure(stderr: &str) -> String {
    let mut warning = false;
    let errors: Vec<&str> = stderr
        .lines()
        .filter(|l| {
            if !l.starts_with(char::is_whitespace) {
                warning = l.starts_with("Warning");
            }
            !warning && !l.trim().is_empty()
        })
        .take(4)
        .map(str::trim)
        .collect();
    if errors.is_empty() {
        stderr.lines().take(4).collect::<Vec<_>>().join(" | ")
    } else {
        errors.join(" | ")
    }
}

/// xkbcomp's arguments: the source on stdin, uploaded to `:display`'s core
/// keyboard, or to `device` (`-i`: that device alone, as XkbSetMap with a
/// device id touches no other).
fn xkbcomp_args(display: u32, device: Option<u16>) -> Vec<String> {
    let mut args = vec!["-w".to_owned(), "0".to_owned()];
    if let Some(d) = device {
        args.extend(["-i".to_owned(), d.to_string()]);
    }
    args.extend(["-".to_owned(), format!(":{display}")]);
    args
}

/// An X-compatible keymap that includes the components `text` (a libxkbcommon
/// keymap) was compiled from, with only its layout `group` (from 0), or `None`
/// if it doesn't name them all.
fn include_keymap(text: &str, group: u32) -> Option<String> {
    let name = |section: &str| crate::bridge::xkbdesc::component_name(text, section);
    Some(format!(
        "xkb_keymap {{\n  xkb_keycodes {{ include \"{}\" }};\n  xkb_types {{ include \"{}\" }};\n  \
         xkb_compat {{ include \"{}\" }};\n  xkb_symbols {{ include \"{}\" }};\n}};\n",
        name("xkb_keycodes")?,
        name("xkb_types")?,
        name("xkb_compatibility")?,
        one_layout(&name("xkb_symbols")?, group),
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        Monitor, PrimaryFollow, PrimaryStep, primary_index, primary_moved, primary_output_for,
        primary_to_set, rfb_output_number,
    };

    /// The desktop's own release of a key or button, on its way back to the shown windows, is never taken for one that
    /// a desktop driver sent, though the driver has pressed the same one again by then (capitals typed without pauses,
    /// each with its own Shift): the agent looks for a driver's release only while the desktop's button is down in a
    /// window of the driver's own.
    #[test]
    fn the_desktops_own_release_does_not_let_go_what_a_driver_holds() {
        use super::*;
        const SHIFT: u8 = 50;
        let input = crate::bridge::input::Input::new(100, 100, Default::default());
        let _log = crate::bridge::input::recorder::install(&input);
        let key = raw_sig(KEY_RELEASE, SHIFT.into(), 1, &[], &[], &[]);
        let button = raw_sig(BUTTON_RELEASE, 1, 1, &[], &[], &[]);
        for (sig, press, detail) in [(key, KEY_PRESS, SHIFT), (button, BUTTON_PRESS, 1)] {
            assert!(!may_be_a_drivers(&input, true, &sig), "it is not down");
            input.fake_input(AGENT_CLIENT, press, detail, 0, 0);
            assert!(!may_be_a_drivers(&input, false, &sig), "the desktop's own");
            assert!(may_be_a_drivers(&input, true, &sig));
        }
    }

    /// The desktop's monitors, as `sync_screen` reads them: output 0 and 1
    /// side by side, `primary` naming the one GNOME shows its top bar on.
    fn two_heads(primary: u32) -> Vec<Monitor> {
        [(7, 0, "DP-1"), (9, 1280, "HDMI-1")]
            .into_iter()
            .map(|(id, x, name)| Monitor {
                name: name.into(),
                x,
                y: 0,
                width: 1280,
                height: 800,
                scale: 1,
                primary: id == primary,
            })
            .collect()
    }

    #[test]
    fn the_desktops_primary_is_randrs_wherever_it_is() {
        // p2_fix item 1: the primary is the desktop's (with GNOME, where
        // its top bar is), not the first output
        assert_eq!(primary_index(&two_heads(7)), 0);
        assert_eq!(primary_index(&two_heads(9)), 1);
        // a desktop that names none: the first monitor
        assert_eq!(primary_index(&two_heads(0)), 0);
        assert_eq!(primary_index(&[]), 0);
    }

    #[test]
    fn a_primary_only_change_reaches_randr() {
        // p2_fix E: the change detection compares these monitors; the
        // primary alone is part of them (before, the tuple was
        // (name, x, y, w, h) and a primary-only change was lost)
        let before = two_heads(7);
        let after = two_heads(9);
        assert_ne!(before, after);
        // and only the primary differs: same names and rectangles
        let geometry = |v: &[Monitor]| {
            v.iter()
                .map(|m| (m.name.clone(), m.x, m.y, m.width, m.height))
                .collect::<Vec<_>>()
        };
        assert_eq!(geometry(&before), geometry(&after));
        // a primary that does not exist keeps the one RandR has
        assert_eq!(primary_to_set(9, 0), 9);
        assert_eq!(primary_to_set(9, 7), 7);
        // nothing known yet
        assert_eq!(primary_to_set(0, 0), 0);
    }

    /// V22: which output `follow_primary` moves the primary to. Xvnc numbers
    /// its outputs by RFB screen, so the one under the RFB screen's name wins;
    /// an output at the monitor's rectangle is the fallback; the output the
    /// monitor was bound to when the RandR 1.5 monitors were made is last.
    /// Several outputs at the rectangle (mirrored) and none named are no
    /// answer at all.
    #[test]
    fn x_vnc_puts_the_primary_on_the_output_of_the_rfb_screen() {
        // the output named for the RFB screen wins, whatever its id
        assert_eq!(
            primary_output_for(41, Some(42), &[(41, Some(1)), (42, Some(2))]),
            Some(42)
        );
        // Xvnc's numbering is not the monitor's order: VNC-0 at the rectangle
        assert_eq!(
            primary_output_for(52, Some(51), &[(52, Some(0)), (51, Some(1))]),
            Some(51)
        );
        // no VNC-<n> output: the single output at the rectangle
        assert_eq!(primary_output_for(52, None, &[(60, Some(0))]), Some(60));
        // mirrored outputs at the rectangle and none named: no guess, X's
        // primary is left as it is
        assert_eq!(
            primary_output_for(52, None, &[(52, None), (60, Some(0))]),
            None
        );
        // nothing at the rectangle: the monitor's own output
        assert_eq!(primary_output_for(52, None, &[]), Some(52));
    }

    /// V22: the number in Xvnc's `VNC-<n>` name is the monitor's index, one
    /// less than its RFB screen's id (rfb.rs numbers the screens 1..=N): the
    /// live e2e (run_bridge_sync.sh primary) caught the port matching the id
    /// instead, which made every `VNC-<n>` one monitor too far.
    #[test]
    fn the_vnc_output_number_is_the_monitors_index() {
        let layout =
            super::rfb::Layout::from_rects(2560, 800, &[(0, 0, 1280, 800), (1280, 0, 1280, 800)]);
        for (i, screen) in layout.screens.iter().enumerate() {
            assert_eq!(screen.id, i as u32 + 1);
            assert_eq!(rfb_output_number(i), i as u32);
            assert_eq!(rfb_output_number(i) + 1, screen.id);
        }
    }

    /// V22: X's primary is read back (`GetOutputPrimary`): the model's monitor
    /// is followed when its output differs, and nothing is moved when X already
    /// has it.
    #[test]
    fn x_primary_is_read_back_and_followed_when_it_differs() {
        let before = two_heads(7);
        // X is on VNC-1 (output 9); the model says monitor 1 (VNC-0, output 7)
        assert!(primary_moved(Some(1), Some(7), 9));
        // the model agrees with X: nothing to do
        assert!(!primary_moved(Some(0), Some(7), 7));
        // no answer from the model: nothing is moved (never a guess)
        assert!(!primary_moved(None, Some(7), 9));
        // X names no primary output (nothing to move from)
        assert!(!primary_moved(Some(1), Some(7), 0));
        // no output of the model's monitor is known: no answer either
        assert!(!primary_moved(Some(1), None, 9));
        // the same monitors read the same before and after a primary-only
        // change (mutter's stale pair): only the read-back can tell
        assert_eq!(before, two_heads(7));
    }

    /// V22: after Xvnc's layout is written, the primary is retried once and
    /// then the disagreement is said once; no loop, and a new change gets its
    /// own try.
    #[test]
    fn a_primary_follow_retries_once_then_reports_once() {
        let mut f = PrimaryFollow::default();
        let t = Instant::now();
        f.changed(t);
        assert_eq!(f.step(Some(1), 9, true, t), PrimaryStep::Try);
        assert_eq!(f.step(Some(1), 9, true, t), PrimaryStep::Retry);
        assert_eq!(f.step(Some(1), 9, true, t), PrimaryStep::GiveUp);
        assert_eq!(f.step(Some(1), 9, true, t), PrimaryStep::Reported);
        // X follows the desktop: the tries end
        assert_eq!(f.step(Some(1), 7, false, t), PrimaryStep::Idle);
        // a new primary change gets a first try and one retry of its own
        f.changed(t);
        assert_eq!(f.step(Some(0), 9, true, t), PrimaryStep::Try);
        assert_eq!(f.step(Some(0), 9, true, t), PrimaryStep::Retry);
        // no model or no X primary: never a guess
        assert_eq!(f.step(None, 9, true, t), PrimaryStep::Idle);
        assert_eq!(f.step(Some(0), 0, true, t), PrimaryStep::Idle);
    }

    /// The primary that a client chose itself (`xrandr --primary`) stays, as in
    /// 0.3.0, until the desktop's monitors change. The passes are half a second
    /// apart ([`super::HOUSEKEEPING`]).
    #[test]
    fn a_clients_own_primary_stays_until_the_desktop_changes() {
        let (mut f, t) = (PrimaryFollow::default(), Instant::now());
        let ms = |ms: u64| t + Duration::from_millis(ms);
        // the desktop's monitors changed; X has its primary (output 7), and
        // Xvnc writes the old one (9) back a moment later: moved again
        f.changed(t);
        assert_eq!(f.step(Some(0), 7, false, t), PrimaryStep::Idle);
        assert_eq!(f.step(Some(0), 9, true, ms(500)), PrimaryStep::Try);
        assert_eq!(f.step(Some(0), 7, false, ms(1000)), PrimaryStep::Idle);
        // from here on it is a client's choice, whichever output it takes
        for (pass, output) in [(1500, 9), (2000, 9), (9000, 11), (9500, 9)] {
            let step = f.step(Some(0), output, true, ms(pass));
            assert_eq!(step, PrimaryStep::Idle, "after {pass} ms");
        }
        // the desktop's next change moves it
        f.changed(ms(10_000));
        assert_eq!(f.step(Some(1), 9, true, ms(10_000)), PrimaryStep::Try);
        // a pass that comes late (the server was busy) still has its retry
        assert_eq!(f.step(Some(1), 9, true, ms(14_000)), PrimaryStep::Retry);
        assert_eq!(f.step(Some(1), 12, false, ms(14_500)), PrimaryStep::Idle);
        assert_eq!(f.step(Some(1), 9, true, ms(15_000)), PrimaryStep::Idle);
    }

    /// A BellNotify from keyboard `device_id`.
    fn bell_on(device_id: u8, event_only: bool) -> super::xkb::BellNotifyEvent {
        super::xkb::BellNotifyEvent {
            response_type: 0,
            xkb_type: 8,
            sequence: 0,
            time: 0,
            device_id,
            bell_class: super::xkb::BellClassResult::KBD_FEEDBACK_CLASS,
            bell_id: 0,
            percent: 50,
            pitch: 400,
            duration: 100,
            name: 0,
            window: 0,
            event_only,
        }
    }

    #[test]
    fn bells_of_shown_windows_ring_from_the_reverse_master_keyboard() {
        use super::BellKeyboards;
        // the virtual core keyboard 3, the reverse master's keyboard 12 and
        // its XTest slave 14
        let k = BellKeyboards::new(Some(3), Some(12));
        assert_eq!(k, BellKeyboards(vec![3, 12]));
        // a client without a window rings on the core keyboard
        assert!(k.rings(&bell_on(3, false)));
        // one with a shown window was adopted: it rings on the reverse master's
        assert!(k.rings(&bell_on(12, false)));
        // the server also rings a master's slaves; nobody selects those (nor
        // does mutter), so a bell is one BellNotify and rings once
        assert!(!k.rings(&bell_on(14, false)));
        // each keyboard is selected once
        assert_eq!(BellKeyboards::new(Some(3), Some(3)), BellKeyboards(vec![3]));
        assert_eq!(BellKeyboards::new(Some(3), None), BellKeyboards(vec![3]));
        assert_eq!(BellKeyboards::new(None, Some(12)), BellKeyboards(vec![12]));
        assert_eq!(BellKeyboards::new(None, None), BellKeyboards(vec![]));
    }

    #[test]
    fn an_event_only_bell_rings_as_mutter_rings_it() {
        // XkbBellEvent: the client asks the bell listener (mutter on GNOME's
        // Xwayland) for the sound instead of the server, and mutter rings it
        let k = super::BellKeyboards::new(Some(3), Some(12));
        assert!(k.rings(&bell_on(3, true)));
        assert!(k.rings(&bell_on(12, true)));
    }

    /// A real Xvfb, for the tests that need the X server's own behaviour.
    /// Where none is installed, the test is skipped; GitHub's Ubuntu runners
    /// have one (and CI installs it), so the test runs there. An Xvfb that is
    /// installed but does not start fails the test: a broken one must not
    /// look like a missing one. The engine modules' tests use it too, and
    /// [`TestXvfb::start_engine`] starts the other stock engines' servers the
    /// same way.
    /// The test process runs many beds at once (each an Xvfb, its
    /// connections and pipes): a container's soft limit of 1024 open files
    /// ran out ("Too many open files"). Raise it to the hard limit, once.
    fn raise_fd_limit() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let mut l = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < l.rlim_max {
                l.rlim_cur = l.rlim_max;
                libc::setrlimit(libc::RLIMIT_NOFILE, &l);
            }
        });
    }

    /// What makes a test Xwayland's seat on its compositor (see
    /// [`TestXvfb::start_xwayland_with_seat`]): the wl_seat's registry name.
    type MakeSeat = dyn Fn(&super::wlhost::Host) -> Option<u32>;

    pub(super) struct TestXvfb {
        child: std::process::Child,
        pub(super) display: String,
        /// -engine xwayland's private compositor, the rootful Xwayland's.
        _host: Option<super::wlhost::Host>,
        /// The registry name of its seat's wl_seat, when it was made with one.
        seat: Option<u32>,
        /// Xvnc's RFB socket's directory.
        _dir: Option<super::PrivateDir>,
    }

    impl TestXvfb {
        pub(super) fn start() -> Option<TestXvfb> {
            Self::start_engine(crate::config::EngineType::Xvfb)
        }

        /// A real X server of `engine`'s kind, started much as the bridge
        /// starts it (no cookie): Xvfb, Xvnc with no RFB listener but a private
        /// socket, or a rootful Xwayland on the bridge's private compositor.
        /// None where that server is not installed.
        pub(super) fn start_engine(engine: crate::config::EngineType) -> Option<TestXvfb> {
            Self::spawn(engine, None)
        }

        /// A rootful Xwayland as -engine xwayland -showwindows starts it: its
        /// seat made by the bridge's own [`super::showwindows_seat`] before
        /// Xwayland started, with the wl_seat global's registry name. None
        /// where Xwayland is not installed.
        pub(super) fn start_xwayland_showwindows() -> Option<(TestXvfb, u32)> {
            let make = |h: &super::wlhost::Host| super::showwindows_seat(h, (640, 480));
            let x = Self::spawn(crate::config::EngineType::Xwayland, Some(&make))?;
            let name = x.seat.expect("the compositor made the seat");
            Some((x, name))
        }

        /// A rootful Xwayland as [`TestXvfb::start_engine`] starts it, on a
        /// compositor whose seat was made with `caps` before Xwayland
        /// started (as the input router will), with the wl_seat global's
        /// registry name. None where Xwayland is not installed.
        pub(super) fn start_xwayland_with_seat(caps: u32) -> Option<(TestXvfb, u32)> {
            let make = move |h: &super::wlhost::Host| h.seat().create_seat(caps);
            let x = Self::spawn(crate::config::EngineType::Xwayland, Some(&make))?;
            let name = x.seat.expect("the compositor made the seat");
            Some((x, name))
        }

        /// `make_seat`: -engine xwayland only, makes its compositor's seat
        /// before Xwayland starts (the wl_seat's registry name).
        fn spawn(
            engine: crate::config::EngineType,
            make_seat: Option<&MakeSeat>,
        ) -> Option<TestXvfb> {
            raise_fd_limit();
            use crate::config::EngineType;
            use std::io::BufRead;
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::PermissionsExt as _;
            use std::os::unix::process::CommandExt as _;
            // Xtrans creates this itself, but servers starting together in a
            // fresh container can race its mkdir. Make it once here instead.
            let socket_dir = std::path::Path::new("/tmp/.X11-unix");
            if std::fs::create_dir_all(socket_dir).is_ok() {
                let _ =
                    std::fs::set_permissions(socket_dir, std::fs::Permissions::from_mode(0o1777));
            }
            let (mut host, mut dir, mut wl_sock, mut seat) = (None, None, None, None);
            let mut cmd = match engine {
                EngineType::Xvnc => {
                    let d = super::PrivateDir(
                        super::mkdtemp(&std::env::temp_dir().join("xwlbridge-test-xvnc-XXXXXX"))
                            .ok()?,
                    );
                    let mut c = std::process::Command::new("Xvnc");
                    c.args(["-geometry", "640x480", "-depth", "24", "-rfbport", "-1"])
                        .arg("-rfbunixpath")
                        .arg(d.0.join(super::XVNC_SOCKET))
                        .args(["-rfbunixmode", "0600", "-SecurityTypes", "None"]);
                    dir = Some(d);
                    c
                }
                EngineType::Xwayland => {
                    let (h, sock) = super::wlhost::Host::start(640, 480).ok()?;
                    if let Some(make) = make_seat {
                        seat = Some(make(&h)?);
                    }
                    let mut c = std::process::Command::new("Xwayland");
                    c.args(["-geometry", "640x480", "-shm"])
                        .env("WAYLAND_SOCKET", sock.as_raw_fd().to_string())
                        .env_remove("WAYLAND_DISPLAY");
                    host = Some(h);
                    wl_sock = Some(sock);
                    c
                }
                _ => {
                    let mut c = std::process::Command::new("Xvfb");
                    c.args(["-screen", "0", "640x480x24"]);
                    c
                }
            };
            cmd.args(["-displayfd", "1", "-nolisten", "tcp", "-noreset"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
            if let Some(fd) = wl_sock.as_ref().map(AsRawFd::as_raw_fd) {
                // Xwayland's end of its compositor connection survives exec
                unsafe {
                    cmd.pre_exec(move || {
                        libc::fcntl(fd, libc::F_SETFD, 0);
                        Ok(())
                    });
                }
            }
            let program = cmd.get_program().to_string_lossy().into_owned();
            let spawned = {
                let _spawning = SPAWNING
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cmd.spawn()
            };
            let child = match spawned {
                Ok(child) => child,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    eprintln!("skipped: no {program} here");
                    return None;
                }
                Err(e) => panic!("{program} is installed but can't be started: {e}"),
            };
            super::ENGINE_PID.store(child.id(), std::sync::atomic::Ordering::Relaxed);
            drop(wl_sock);
            let mut x = TestXvfb {
                child,
                display: String::new(),
                _host: host,
                seat,
                _dir: dir,
            };
            let out = x.child.stdout.take().expect("the X server's stdout");
            let mut line = String::new();
            let read = std::io::BufReader::new(out).read_line(&mut line);
            let status = x.child.try_wait().ok().flatten();
            let n = line.trim().parse::<u32>().unwrap_or_else(|_| {
                panic!("{program} reported no display ({read:?}, {line:?}, exit {status:?})")
            });
            x.display = format!(":{n}");
            Some(x)
        }

        pub(super) fn connect(&self) -> x11rb::rust_connection::RustConnection {
            x11rb::rust_connection::RustConnection::connect(Some(&self.display))
                .expect("connect to the test Xvfb")
                .0
        }

        /// Xvnc's private RFB socket (an Xvnc's only).
        pub(super) fn rfb_socket(&self) -> Option<std::path::PathBuf> {
            self._dir.as_ref().map(|d| d.0.join(super::XVNC_SOCKET))
        }

        /// -engine xwayland: what asks for its screen's size.
        pub(super) fn resizer(&self) -> Option<super::wlhost::Resizer> {
            self._host.as_ref().map(super::wlhost::Host::resizer)
        }

        /// The X server's process id.
        pub(super) fn pid(&self) -> u32 {
            self.child.id()
        }

        /// -engine xwayland: its compositor's seat (made only by
        /// [`TestXvfb::start_xwayland_with_seat`]).
        pub(super) fn seat(&self) -> Option<super::wlhost::Seat> {
            self._host.as_ref().map(super::wlhost::Host::seat)
        }
    }

    impl Drop for TestXvfb {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn a_real_x_server_reports_each_bell_once_on_the_keyboard_it_rang_on() {
        use super::{CreateWindowAux, Event, WindowClass, xinput};
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xinput::ConnectionExt as _;
        use x11rb::protocol::xkb::{self, ConnectionExt as _};
        use x11rb::protocol::xproto::ConnectionExt as _;
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        // the agent: the reverse master (as setup_reverse makes it), then the bells
        let agent = xvfb.connect();
        agent
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let devs = super::reverse::create_master(&agent).unwrap();
        let bells = super::select_bells(&agent, Some(devs.keyboard));
        let core = agent
            .xkb_get_state(xkb::ID::USE_CORE_KBD.into())
            .unwrap()
            .reply()
            .unwrap()
            .device_id;
        let reverse = u8::try_from(devs.keyboard).unwrap();
        assert_eq!(bells, super::BellKeyboards(vec![core, reverse]));
        // a client with a top-level, adopted as the reverse thread does at its
        // CreateNotify (reverse::adopt_at_create), and one without a window
        let shown = xvfb.connect();
        let w = shown.generate_id().unwrap();
        let s = &shown.setup().roots[0];
        shown
            .create_window(
                0,
                w,
                s.root,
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
        shown.get_input_focus().unwrap().reply().unwrap();
        agent
            .xinput_xi_set_client_pointer(w, devs.pointer)
            .unwrap()
            .check()
            .unwrap();
        let plain = xvfb.connect();
        for c in [&shown, &plain] {
            assert!(
                c.xkb_use_extension(1, 0)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .supported
            );
        }
        let xkb_bell = |c: &x11rb::rust_connection::RustConnection, device, event_only, window| {
            c.xkb_bell(
                device,
                xkb::BellClass::DFLT_XI_CLASS.into(),
                xkb::ID::DFLT_XI_ID.into(),
                0,
                false,
                event_only,
                0,
                0,
                0,
                window,
            )
            .unwrap()
            .check()
            .unwrap();
        };
        let core_kbd: u16 = xkb::ID::USE_CORE_KBD.into();
        // the shown window's client: core Bell (XBell), XkbBell (xterm, GTK)
        // and an event-only XkbBell
        shown.bell(0).unwrap().check().unwrap();
        xkb_bell(&shown, core_kbd, false, w);
        xkb_bell(&shown, core_kbd, true, w);
        // the client without a window: the same three
        plain.bell(0).unwrap().check().unwrap();
        xkb_bell(&plain, core_kbd, false, 0);
        xkb_bell(&plain, core_kbd, true, 0);
        // a bell on the reverse master's XTest keyboard, a slave: not one we
        // (or mutter, on the core keyboard's) hear
        let slave = agent
            .xinput_xi_query_device(xinput::Device::ALL)
            .unwrap()
            .reply()
            .unwrap()
            .infos
            .into_iter()
            .find(|d| {
                d.type_ == xinput::DeviceType::SLAVE_KEYBOARD && d.attachment == devs.keyboard
            })
            .expect("the reverse master's XTest keyboard")
            .deviceid;
        xkb_bell(&shown, slave, false, w);
        // every BellNotify they caused is queued for the agent before this reply
        agent.get_input_focus().unwrap().reply().unwrap();
        let mut got = Vec::new();
        while let Some(ev) = agent.poll_for_event().unwrap() {
            if let Event::XkbBellNotify(e) = ev {
                assert!(bells.rings(&e), "a bell from keyboard {}", e.device_id);
                got.push((e.device_id, e.event_only));
            }
        }
        assert_eq!(
            got,
            [
                (reverse, false),
                (reverse, false),
                (reverse, true),
                (core, false),
                (core, false),
                (core, true),
            ]
        );
    }

    /// xdotool, x11vnc and RealVNC put a keysym that no key has on a spare
    /// keycode right before they press it. The agent, an XKB client for its
    /// bells, must still be told.
    #[test]
    fn a_real_x_server_tells_the_agent_of_a_keysym_on_a_spare_keycode() {
        use super::Event;
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, Mapping};
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let agent = xvfb.connect();
        super::select_bells(&agent, None);
        let client = xvfb.connect();
        client
            .change_keyboard_mapping(1, 248, 2, &[0x63, 0x63])
            .unwrap()
            .check()
            .unwrap();
        agent.get_input_focus().unwrap().reply().unwrap();
        let mut told = Vec::new();
        while let Some(ev) = agent.poll_for_event().unwrap() {
            if let Event::MappingNotify(e) = ev {
                told.push((e.request, e.first_keycode, e.count));
            }
        }
        assert_eq!(told, [(Mapping::KEYBOARD, 248, 1)]);
    }

    /// The title of a shown window as mutter makes it, read from a real X
    /// server: a 4096-byte Latin-1 WM_NAME (the title that ended every shown
    /// window's connection), a `_NET_WM_NAME` longer than what is read, a
    /// COMPOUND_TEXT WM_NAME, mutter's cut of a title whose first 513 bytes
    /// hold more than 512 characters, its rules for a NUL and a wrong type,
    /// and the host suffix with `_NET_WM_VISIBLE_NAME`.
    #[test]
    fn a_real_x_server_gives_shown_windows_mutters_titles() {
        use super::reverse::TitleAtoms;
        use super::{CreateWindowAux, WindowClass};
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
        use x11rb::wrapper::ConnectionExt as _;
        let Some(xvfb) = TestXvfb::start() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let c = xvfb.connect();
        let atom = |n: &[u8]| c.intern_atom(false, n).unwrap().reply().unwrap().atom;
        let (net, utf8) = (atom(b"_NET_WM_NAME"), atom(b"UTF8_STRING"));
        let (machine, visible) = (atom(b"WM_CLIENT_MACHINE"), atom(b"_NET_WM_VISIBLE_NAME"));
        let (wm_name, string) = (AtomEnum::WM_NAME.into(), AtomEnum::STRING.into());
        let compound = atom(b"COMPOUND_TEXT");
        let atoms = TitleAtoms {
            net_wm_name: net,
            utf8_string: utf8,
            wm_client_machine: machine,
            net_wm_visible_name: visible,
            string,
            compound_text: compound,
        };
        let w = c.generate_id().unwrap();
        let root = c.setup().roots[0].root;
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
        let set = |prop: u32, ty: u32, v: &[u8]| {
            c.change_property8(PropMode::REPLACE, w, prop, ty, v)
                .unwrap()
                .check()
                .unwrap();
        };
        let title = || super::reverse::read_title(&c, atoms, w, "testhost");
        assert_eq!(title(), "");
        // mutter's cut counts the characters in the first 513 bytes, so a
        // Latin-1 WM_NAME decoded to 'é' is kept whole (the wire guard cuts)
        set(wm_name, string, &[0xe9; 4096]);
        assert_eq!(title(), "\u{e9}".repeat(4096));
        set(wm_name, string, "x".repeat(600).as_bytes());
        assert_eq!(title(), "x".repeat(512));
        // 6000 bytes: the first 4096 are read (1365 whole characters)
        set(net, utf8, "日".repeat(2000).as_bytes());
        assert_eq!(title(), "日".repeat(1365));
        set(net, utf8, "Grüße 日本".as_bytes());
        assert_eq!(title(), "Grüße 日本");
        // COMPOUND_TEXT: an ISO-8859-1 GR segment is decoded
        c.delete_property(w, net).unwrap().check().unwrap();
        set(wm_name, compound, b"Gr\x1b-A\xfc\xdfe");
        assert_eq!(title(), "Grüße");
        // a NUL: _NET_WM_NAME is invalid, WM_NAME ends there
        set(net, utf8, b"a\0b");
        set(wm_name, string, b"first\0second");
        assert_eq!(title(), "first");
        // a _NET_WM_NAME that is not UTF8_STRING is not one
        set(net, string, b"not UTF8_STRING");
        assert_eq!(title(), "first");
        // an empty one is a title
        set(net, utf8, b"");
        assert_eq!(title(), "");
        c.delete_property(w, net).unwrap().check().unwrap();
        assert_eq!(title(), "first");
        // another machine's client gets the suffix and the visible name
        set(machine, string, b"otherhost");
        assert_eq!(title(), "first (on otherhost)");
        let shown = c
            .get_property(false, w, visible, utf8, 0, 1024)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(shown.value, b"first (on otherhost)");
        // this host's name (or localhost) gets neither
        for local in [b"testhost".as_slice(), b"localhost"] {
            set(machine, string, local);
            assert_eq!(title(), "first");
            let reply = c
                .get_property(false, w, visible, utf8, 0, 1024)
                .unwrap()
                .reply()
                .unwrap();
            assert!(reply.value.is_empty(), "{reply:?}");
        }
    }

    #[test]
    fn a_closed_windows_damage_goes_without_an_x_error() {
        use super::{CreateWindowAux, Event, WindowClass, damage};
        use x11rb::connection::Connection as _;
        use x11rb::errors::ReplyError;
        use x11rb::protocol::ErrorKind;
        use x11rb::protocol::xfixes;
        use x11rb::protocol::xproto::ConnectionExt as _;
        let Some(xvfb) = TestXvfb::start() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        // an app with two windows, and the bridge's reverse thread watching both
        let app = xvfb.connect();
        let bridge = xvfb.connect();
        damage::query_version(&bridge, 1, 1)
            .unwrap()
            .reply()
            .unwrap();
        // the reverse thread negotiates XFIXES when it starts (new_state);
        // regions are its requests, so this connection does too
        xfixes::query_version(&bridge, 5, 0)
            .unwrap()
            .reply()
            .unwrap();
        let root = app.setup().roots[0].root;
        let window = || {
            let w = app.generate_id().unwrap();
            app.create_window(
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
            w
        };
        let (closed, open) = (window(), window());
        app.get_input_focus().unwrap().reply().unwrap();
        let watch = |w| {
            let d = bridge.generate_id().unwrap();
            damage::create(&bridge, d, w, damage::ReportLevel::NON_EMPTY)
                .unwrap()
                .check()
                .unwrap();
            d
        };
        let (gone, kept) = (watch(closed), watch(open));
        // the app closes one: the server frees its Damage with it
        app.destroy_window(closed).unwrap();
        app.get_input_focus().unwrap().reply().unwrap();
        // the bridge, later: a DamageNotify sent before the close is re-armed
        // (reverse's DamageNotify arm), then both windows are let go (hide)
        super::take_damage(&bridge, gone);
        super::destroy_damage(&bridge, gone);
        super::destroy_damage(&bridge, kept);
        // every error of the requests above is in by the time this is answered
        bridge.get_input_focus().unwrap().reply().unwrap();
        let mut errors = Vec::new();
        while let Some(ev) = bridge.poll_for_event().unwrap() {
            if let Event::Error(e) = ev {
                errors.push(e);
            }
        }
        assert!(
            errors.is_empty(),
            "X errors reached the event loop: {errors:?}"
        );
        // and the open window's Damage was really destroyed, not skipped: it is
        // gone from the server, as the closed one's was
        for d in [kept, gone] {
            match damage::destroy(&bridge, d).unwrap().check() {
                Err(ReplyError::X11Error(e)) => {
                    assert_eq!(e.error_kind, ErrorKind::DamageBadDamage)
                }
                other => panic!("Damage {d:#x} still existed: {other:?}"),
            }
        }
    }

    /// Held by the tests that spawn processes while they bind sockets: a child
    /// forked by one test holds the other's listening socket until it execs, and
    /// a connect() in that window is answered, so the socket seemed alive (the
    /// sweep tests failed now and then when they ran in parallel).
    static SPAWNING: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn the_root_selection_keeps_the_focus_events() {
        // -engine xwayland's stop_xwayland_commits selects on the root again;
        // without FocusChange input attribution sends every key to the desktop (echo)
        use x11rb::protocol::xproto::EventMask;
        let m = u32::from(super::root_events());
        assert_ne!(m & u32::from(EventMask::FOCUS_CHANGE), 0);
        assert_ne!(m & u32::from(EventMask::SUBSTRUCTURE_NOTIFY), 0);
    }

    #[test]
    fn the_reverse_keyboard_window_keeps_count_of_its_focus() {
        use super::{NotifyDetail as D, NotifyMode as M, Target};
        let mut t = Target::default();
        // keep_reverse focuses it: FocusIn(Nonlinear), mode Normal
        t.own_focus_event(true, M::NORMAL, D::NONLINEAR);
        assert!(t.focus_ours);
        // a keyboard grab and its end move nothing (keyboard_grabbed does)
        t.own_focus_event(false, M::GRAB, D::NONLINEAR);
        assert!(t.focus_ours);
        t.own_focus_event(true, M::UNGRAB, D::NONLINEAR);
        assert!(t.focus_ours);
        // the pointer's window under PointerRoot is not the focus
        t.own_focus_event(false, M::NORMAL, D::POINTER);
        assert!(t.focus_ours);
        // a client takes the focus to its window: FocusOut(Nonlinear)
        t.own_focus_event(false, M::NORMAL, D::NONLINEAR);
        assert!(!t.focus_ours);
        // and while grabbed
        t.own_focus_event(true, M::WHILE_GRABBED, D::NONLINEAR);
        assert!(t.focus_ours);
    }

    /// A desktop key the -showwindows thread typed on the core keyboard for an
    /// X client's grab of it (`reverse::coreroute`) is never forwarded, also
    /// when RECORD pairs it with nothing (an unpaired injected key is
    /// forwarded otherwise); the ledger's entry is used up by its event.
    #[test]
    fn a_desktop_key_routed_to_the_core_keyboard_stays_here_without_records() {
        use super::reverse::coreroute::Routed;
        use super::{Target, first_verdict};
        let routed = Routed::new();
        let mut t = Target::default();
        // RECORD is unavailable: an injected key no one typed for a grab is forwarded, as before
        assert!(!t.routed_key(&routed, true, 38));
        assert_eq!(first_verdict(false, None), Some(true));
        // the reverse thread notes its key before it types it
        routed.note(38, true, 1);
        routed.note(38, false, 1);
        let press = t.routed_key(&routed, true, 38);
        assert!(press);
        assert_eq!(first_verdict(press, None), Some(false), "it stays here");
        assert!(t.routed_key(&routed, false, 38), "and so does its release");
        assert_eq!(t.routed_logged, 1);
        // once: the same key typed again by a display client is forwarded
        assert!(!t.routed_key(&routed, true, 38));
        assert_eq!(first_verdict(false, None), Some(true));
    }

    #[test]
    fn the_focus_follows_the_roots_focus_events() {
        use super::{NotifyDetail as D, Target};
        let mut t = Target::default();
        // PointerRoot -> window W below the root: FocusOut(Pointer...),
        // FocusOut(PointerRoot), FocusIn(NonlinearVirtual) on the root
        t.focus_event(false, D::POINTER);
        t.focus_event(false, D::POINTER_ROOT);
        t.focus_event(true, D::NONLINEAR_VIRTUAL);
        assert!(t.focus_inferior);
        // W -> another window below the root: nothing reaches the root
        assert!(t.focus_inferior);
        // W -> PointerRoot: FocusOut(NonlinearVirtual), FocusIn(PointerRoot),
        // FocusIn(Pointer)
        t.focus_event(false, D::NONLINEAR_VIRTUAL);
        t.focus_event(true, D::POINTER_ROOT);
        t.focus_event(true, D::POINTER);
        assert!(!t.focus_inferior);
        // the root itself -> a child: FocusOut(Inferior) only
        t.focus_event(false, D::INFERIOR);
        assert!(t.focus_inferior);
        // a child -> the root: FocusIn(Inferior)
        t.focus_event(true, D::INFERIOR);
        assert!(!t.focus_inferior);
        // a child of a child -> its parent: FocusIn(Virtual) on the root's
        // side... and None
        t.focus_event(true, D::VIRTUAL);
        assert!(t.focus_inferior);
        t.focus_event(false, D::NONLINEAR_VIRTUAL);
        t.focus_event(true, D::NONE);
        assert!(!t.focus_inferior);
    }

    use super::{
        AGENT_RESTART_WINDOW, AGENT_RESTARTS, Auth, Failures, PrivateDir, XVNC_SOCKET,
        include_keymap, mkdtemp, one_layout, pid_gone, remove_stale_private_dirs_with_liveness,
        remove_stale_rfb_sockets_with_liveness, xauth_entry,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    /// Waits until nothing answers on the socket at `path`, which the test has
    /// just closed. Another test in this process may have forked between the
    /// bind and the close, and its child briefly inherits the listening fd
    /// until it execs; without this a loaded host can make a dead socket look
    /// live for that moment.
    fn wait_until_socket_refuses(path: &std::path::Path) {
        use std::os::unix::net::UnixStream;
        for _ in 0..5_000 {
            match UnixStream::connect(path) {
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => return,
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        panic!("{} still answers after it was closed", path.display());
    }

    #[test]
    fn authority_file_is_private_and_well_formed() {
        let dir = PrivateDir(mkdtemp(&std::env::temp_dir().join("xwlbridge-test-XXXXXX")).unwrap());
        assert_eq!(
            std::fs::metadata(&dir.0).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let a = Auth::create(&dir.0).unwrap();
        let b = Auth::create(&mkdtemp(&dir.0.join("b-XXXXXX")).unwrap()).unwrap();
        assert_ne!(a.cookie, b.cookie, "a fresh cookie each time");
        assert_ne!(a.cookie, [0; 16]);
        let meta = std::fs::metadata(&a.file).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        // libXau's format: family, address, number, name, data; big-endian lengths
        let data = std::fs::read(&a.file).unwrap();
        assert_eq!(data, xauth_entry(&a.cookie));
        let mut want = vec![0xff, 0xff, 0, 0, 0, 0, 0, 18];
        want.extend_from_slice(b"MIT-MAGIC-COOKIE-1");
        want.extend_from_slice(&[0, 16]);
        want.extend_from_slice(&a.cookie);
        assert_eq!(data, want);
        // never written through an existing file (or a planted link)
        assert!(Auth::create(&dir.0).is_err());
        drop(dir);
    }

    #[test]
    fn pid_gone_never_reports_our_own_pid() {
        // the sweep must never remove the directory of the bridge running it
        assert!(!pid_gone(std::process::id() as libc::pid_t));
        assert!(!pid_gone(0));
        assert!(!pid_gone(-1));
    }

    #[test]
    fn only_dead_bridges_private_dirs_are_removed() {
        let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
        use std::os::unix::net::UnixListener;
        let base =
            PrivateDir(mkdtemp(&std::env::temp_dir().join("xwlbridge-test-sweep-XXXXXX")).unwrap());
        let mk = |name: String| {
            let d = base.0.join(name);
            std::fs::create_dir(&d).unwrap();
            std::fs::write(d.join("Xauthority"), b"x").unwrap();
            d
        };
        // fake pids: liveness is spelled out below, so a pid reuse on a busy
        // host can't change the answer
        let dead = 1_000_000u32;
        let gone = mk(format!("xwlbridge-{dead}-abcdef"));
        let gone_xvnc = mk(format!("xwlbridge-{}-abcdef", dead + 1));
        drop(UnixListener::bind(gone_xvnc.join(XVNC_SOCKET)).unwrap());
        wait_until_socket_refuses(&gone_xvnc.join(XVNC_SOCKET));
        // a live bridge's, ours, and a dead pid's whose socket answers
        let alive = mk(format!("xwlbridge-{}-abcdef", dead + 2));
        let own = mk(format!("xwlbridge-{}-abcdef", std::process::id()));
        let answering = mk(format!("xwlbridge-{}-abcdef", dead + 3));
        let _listening = UnixListener::bind(answering.join(XVNC_SOCKET)).unwrap();
        // not ours: another name, a plain file, a link to a directory
        let other = mk("xwlbridge-ui-abcdef".into());
        let plain = base.0.join(format!("xwlbridge-{}-zzzzzz", dead + 4));
        std::fs::write(&plain, b"").unwrap();
        let target = mk("elsewhere".into());
        let link = base.0.join(format!("xwlbridge-{}-yyyyyy", dead + 5));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // the dead ones are gone; alive and ours are not, and a socket that
        // answers is never touched whatever the pid says
        let dead_pids = [dead, dead + 1, dead + 3, dead + 4, dead + 5];
        remove_stale_private_dirs_with_liveness(&base.0, |pid| dead_pids.contains(&(pid as u32)));
        assert!(!gone.exists());
        assert!(!gone_xvnc.exists());
        for kept in [&alive, &own, &answering, &other, &plain, &link, &target] {
            assert!(
                std::fs::symlink_metadata(kept).is_ok(),
                "{} kept",
                kept.display()
            );
        }
        assert!(target.join("Xauthority").exists());
    }

    #[test]
    fn only_dead_bridges_rfb_sockets_are_removed() {
        let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
        use std::os::unix::net::UnixListener;
        let dir = std::env::temp_dir().join(format!("xwlbridge-test-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let dead = 1_000_000u32;
        let live = dead + 1;
        let other = dead + 2;
        let plain_pid = dead + 3;
        let sock = |pid: u32| dir.join(format!("xwlbridge-xvnc-{pid}.sock"));
        // left by a dead bridge: a socket nothing listens on
        drop(UnixListener::bind(sock(dead)).unwrap());
        wait_until_socket_refuses(&sock(dead));
        // a live bridge's (its Xvnc may not listen yet)
        drop(UnixListener::bind(sock(live)).unwrap());
        // ours
        drop(UnixListener::bind(sock(std::process::id())).unwrap());
        // a dead pid, but something answers on it
        let other_sock = sock(other);
        let _listening = UnixListener::bind(&other_sock).unwrap();
        // not a socket, or not our name
        std::fs::write(dir.join(format!("xwlbridge-xvnc-{dead}.sock.bak")), b"").unwrap();
        let plain = sock(plain_pid);
        std::fs::write(&plain, b"").unwrap();
        let dead_pids = [dead, other, plain_pid];
        remove_stale_rfb_sockets_with_liveness(&dir, |pid| dead_pids.contains(&(pid as u32)));
        assert!(!sock(dead).exists());
        assert!(sock(live).exists());
        assert!(sock(std::process::id()).exists());
        assert!(other_sock.exists());
        assert!(plain.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_restarts_are_limited_per_window() {
        let mut f = Failures::default();
        let t0 = Instant::now();
        for i in 0..AGENT_RESTARTS {
            assert!(
                f.record(t0 + Duration::from_secs(i as u64)),
                "failure {i} may restart"
            );
        }
        assert!(
            !f.record(t0 + Duration::from_secs(10)),
            "one too many within the window"
        );
        // once the earlier ones are out of the window, restarting is allowed again
        assert!(f.record(t0 + AGENT_RESTART_WINDOW + Duration::from_secs(20)));
    }

    #[test]
    fn one_layout_is_picked_out() {
        let s = "pc+us+de(nodeadkeys):2+us:3+inet(evdev)+group(alts_toggle)";
        assert_eq!(one_layout(s, 0), "pc+us+inet(evdev)+group(alts_toggle)");
        assert_eq!(
            one_layout(s, 1),
            "pc+de(nodeadkeys)+inet(evdev)+group(alts_toggle)"
        );
        assert_eq!(one_layout(s, 2), "pc+us+inet(evdev)+group(alts_toggle)");
        // past the last layout: wraps, as xkb does
        assert_eq!(one_layout(s, 4), one_layout(s, 1));
        // one layout: unchanged
        assert_eq!(one_layout("pc+us+inet(evdev)", 0), "pc+us+inet(evdev)");
        assert_eq!(one_layout("pc+us+inet(evdev)", 1), "pc+us+inet(evdev)");
        // a per-layout option part goes with its layout
        assert_eq!(
            one_layout("pc+us+ru:2+level3(ralt_switch):2", 1),
            "pc+ru+level3(ralt_switch)"
        );
        assert_eq!(one_layout("pc+us+ru:2+level3(ralt_switch):2", 0), "pc+us");
    }

    #[test]
    fn the_active_layout_is_uploaded() {
        let text = "xkb_keymap {\nxkb_keycodes \"evdev_aliases(qwerty)\" {\n};\nxkb_types \"complete\" {\n};\n\
                    xkb_compatibility \"complete\" {\n};\nxkb_symbols \"pc_us_de_2_us_3_inet(evdev)\" {\n};\n};";
        let k = include_keymap(text, 1).unwrap();
        assert!(k.contains("include \"pc+de+inet(evdev)\""), "{k}");
        let k = include_keymap(text, 0).unwrap();
        assert!(k.contains("include \"pc+us+inet(evdev)\""), "{k}");
    }

    #[test]
    fn keymap_component_names_are_restored() {
        let text = "xkb_keymap {\nxkb_keycodes \"evdev_aliases(qwerty)\" {\n};\nxkb_types \"complete\" {\n};\n\
                    xkb_compatibility \"complete\" {\n};\nxkb_symbols \"pc_us_fr(oss_latin9):2_inet(evdev)\" {\n};\n};";
        let k = include_keymap(text, 1).unwrap();
        assert!(k.contains("include \"evdev+aliases(qwerty)\""));
        assert!(k.contains("include \"pc+fr(oss_latin9)+inet(evdev)\""));
    }

    #[test]
    fn group_indices_are_restored() {
        let text = "xkb_keymap {\nxkb_keycodes \"evdev_aliases(qwerty)\" {\n};\nxkb_types \"complete\" {\n};\n\
                    xkb_compatibility \"complete\" {\n};\nxkb_symbols \"pc_us_us_2_inet(evdev)\" {\n};\n};";
        let k = include_keymap(text, 1).unwrap();
        assert!(k.contains("include \"pc+us+inet(evdev)\""), "{k}");
    }

    #[test]
    fn unnamed_components_give_up() {
        let text = "xkb_keymap {\nxkb_keycodes \"(unnamed)\" {\n};\nxkb_types \"(unnamed)\" {\n};\n\
                    xkb_compatibility \"(unnamed)\" {\n};\nxkb_symbols \"(unnamed)\" {\n};\n};";
        assert!(include_keymap(text, 0).is_none());
    }

    #[test]
    fn xkbcomp_uploads_to_the_core_keyboard_unless_given_a_device() {
        // the agent's upload (the forward path): exactly as before
        assert_eq!(super::xkbcomp_args(20, None), ["-w", "0", "-", ":20"]);
        // the reverse thread's fallback: that one device
        assert_eq!(
            super::xkbcomp_args(20, Some(11)),
            ["-w", "0", "-i", "11", "-", ":20"]
        );
    }

    #[test]
    fn an_xkbcomp_failure_is_told_by_its_error_not_its_warnings() {
        // what xkbcomp printed for GNOME 50's fr keymap text after its de one (libxkbcommon 1.13)
        let stderr = "Warning:          Unsupported maximum keycode 708, clipping.\n\
                      \x20                 X11 cannot support keycodes above 255.\n\
                      Warning:          Virtual modifier Hyper multiply defined\n\
                      \x20                 Using 0, ignoring 0\n\
                      X Error of failed request:  BadValue (integer parameter out of range for operation)\n\
                      \x20 Major opcode of failed request:  135 (XKEYBOARD)\n\
                      \x20 Minor opcode of failed request:  9 (XkbSetMap)\n\
                      \x20 Value in failed request:  0x1314000b\n\
                      \x20 Serial number of failed request:  54\n";
        assert_eq!(
            super::xkbcomp_failure(stderr),
            "X Error of failed request:  BadValue (integer parameter out of range for operation) | \
             Major opcode of failed request:  135 (XKEYBOARD) | Minor opcode of failed request:  9 (XkbSetMap) | \
             Value in failed request:  0x1314000b"
        );
        // nothing but warnings: those
        assert_eq!(
            super::xkbcomp_failure("Warning: a\n  b\n"),
            "Warning: a |   b"
        );
        assert_eq!(super::xkbcomp_failure(""), "");
    }

    #[test]
    fn our_xkbcomps_are_ours_while_any_runs() {
        let _held = super::XKBCOMP_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ours = || super::XKBCOMP_RUNNING.load(std::sync::atomic::Ordering::Acquire);
        assert!(!ours());
        let agent = super::OwnXkbcomp::start();
        let reverse = super::OwnXkbcomp::start();
        drop(agent);
        // the reverse thread's still runs
        assert!(ours());
        drop(reverse);
        assert!(!ours());
    }

    #[test]
    fn missing_sections_give_up() {
        assert!(include_keymap("xkb_keymap { xkb_keycodes \"evdev\" {}; };", 0).is_none());
    }
}

#[cfg(test)]
mod server_args_tests {
    use std::ffi::OsString;
    use std::path::Path;

    use super::server_args;
    use crate::config::EngineType;

    const STOCK: [EngineType; 3] = [EngineType::Xvfb, EngineType::Xvnc, EngineType::Xwayland];

    fn args(engine: EngineType, display: u32, size: (u16, u16)) -> Vec<String> {
        server_args(
            engine,
            display,
            7,
            Path::new("/run/user/1000/xwlbridge-1-abcdef/Xauthority"),
            Path::new("/run/user/1000/xwlbridge-1-abcdef/rfb.sock"),
            size,
        )
        .into_iter()
        .map(|a: OsString| a.into_string().unwrap())
        .collect()
    }

    /// The value an X server takes for the dix option `flag`: os/utils.c
    /// reads the command line in order, so the last one wins.
    fn dix_value(args: &[String], flag: &str) -> Option<String> {
        let mut value = None;
        let mut i = 0;
        while i < args.len() {
            if args[i] == flag {
                value = args.get(i + 1).cloned();
                i += 1;
            }
            i += 1;
        }
        value
    }

    #[test]
    fn every_stock_engine_starts_with_the_screen_saver_off() {
        // inhibit I7(a): GNOME's Xwayland has timeout 0 and cycle 0 (and those
        // as the defaults); the stock servers' 600 s made the saver go On while
        // the person worked in native apps, which X input never reaches
        for engine in STOCK {
            for display in [0, 20] {
                let a = args(engine, display, (1920, 1080));
                assert_eq!(
                    dix_value(&a, "-s").as_deref(),
                    Some("0"),
                    "{engine:?}: {a:?}"
                );
                assert_eq!(
                    dix_value(&a, "-p").as_deref(),
                    Some("0"),
                    "{engine:?}: {a:?}"
                );
            }
        }
    }

    #[test]
    fn the_engine_command_lines_are_the_stock_ones_plus_the_saver() {
        let common = [
            ":20",
            "-displayfd",
            "7",
            "-nolisten",
            "tcp",
            "-noreset",
            "-auth",
            "/run/user/1000/xwlbridge-1-abcdef/Xauthority",
            "-s",
            "0",
            "-p",
            "0",
        ];
        let with = |rest: &[&str]| -> Vec<String> {
            common.iter().chain(rest).map(|s| s.to_string()).collect()
        };
        assert_eq!(
            args(EngineType::Xvfb, 20, (1920, 1080)),
            with(&["-screen", "0", "1920x1080x24"])
        );
        assert_eq!(
            args(EngineType::Xvnc, 20, (1920, 1080)),
            with(&[
                "-geometry",
                "1920x1080",
                "-depth",
                "24",
                "-rfbport",
                "-1",
                "-rfbunixpath",
                "/run/user/1000/xwlbridge-1-abcdef/rfb.sock",
                "-rfbunixmode",
                "0600",
                "-SecurityTypes",
                "None",
                "-AcceptKeyEvents=0",
                "-AcceptPointerEvents=0",
                "-AcceptCutText=0",
                "-SendCutText=0",
                "-AcceptSetDesktopSize=1",
                "-CompareFB=0",
            ])
        );
        assert_eq!(
            args(EngineType::Xwayland, 20, (1920, 1080)),
            with(&["-geometry", "1920x1080", "-shm"])
        );
        // Xwayland's smallest screen; the others take the size as it is
        assert_eq!(
            args(EngineType::Xwayland, 20, (64, 64)),
            with(&["-geometry", "320x200", "-shm"])
        );
        assert_eq!(
            args(EngineType::Xvfb, 20, (64, 64)),
            with(&["-screen", "0", "64x64x24"])
        );
        // always a number: with -displayfd alone the X server would take the
        // first one whose abstract socket is free, whoever has the display
        for engine in STOCK {
            assert_eq!(args(engine, 0, (1920, 1080))[0], ":0", "{engine:?}");
        }
    }
}

/// An agent restarted while the -showwindows thread runs (see `AgentBase`).
#[cfg(test)]
mod agent_restart_tests {
    use super::tests::TestXvfb;

    /// The agent's resource base is the agent's from before its first window
    /// until it stops, and only then (the X server gives the slot to the next
    /// client): `reverse::bridge_window` knows the bridge's windows by it, and
    /// by the reverse thread's own base, and every other window is a client's.
    #[test]
    fn the_agents_resource_base_is_published_while_it_runs() {
        use super::{AgentBase, is_agent_client, reverse::bridge_window};
        let _turn = super::AGENT_BASE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mask, own) = (0x1f_ffff, 0x60_0000);
        assert!(!is_agent_client(0x20_0000));
        let mut a = AgentBase::publish(0x20_0000);
        assert!(is_agent_client(0x20_0000));
        assert!(!is_agent_client(0x40_0000));
        assert!(!is_agent_client(0));
        // its windows (the shield, the focus window, the clipboard's), the
        // reverse thread's own, and a client's
        assert!(bridge_window(0x20_0009, mask, own));
        assert!(bridge_window(0x60_0001, mask, own));
        assert!(!bridge_window(0x80_0001, mask, own));
        // it stopped: the next client in its slot is a client
        a.retire();
        assert!(!is_agent_client(0x20_0000));
        assert!(!bridge_window(0x20_0009, mask, own));
        // a new agent in the same slot: the old one's guard leaves it alone
        let b = AgentBase::publish(0x20_0000);
        a.retire();
        drop(a);
        assert!(is_agent_client(0x20_0000));
        drop(b);
        assert!(!is_agent_client(0x20_0000));
        // an agent that never got to run (an error in Agent::new, a panic)
        {
            let _c = AgentBase::publish(0x40_0000);
            assert!(is_agent_client(0x40_0000));
        }
        assert!(!is_agent_client(0x40_0000));
    }

    /// An agent restarted while the -showwindows thread runs (the bridge's
    /// error recovery: the thread outlives agents) creates its windows in front
    /// of that thread, its clipboard window a top-level that is not
    /// override-redirect, here in the slot of the agent that went. The thread
    /// knows them by their owner (`AgentBase`, `reverse::bridge_window`), so
    /// the agent's connection keeps the core devices: its housekeeping
    /// (`keep_reverse`, then `grab_core`) sees the core keyboard on its own
    /// focus window and leaves the keyboard shown windows type with alone.
    /// When the thread gave the agent's connection the reverse master, the
    /// agent saw a shown window's focus there and took it back every half
    /// second: shown windows got no keys. X clients are adopted as before,
    /// also the next one in the slot of an agent that has gone.
    #[test]
    fn a_restarted_agent_keeps_the_core_keyboard_and_shown_windows_keep_theirs() {
        use super::{Agent, AgentBase, CreateWindowAux, Event, EventMask, WindowClass, reverse};
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xinput::ConnectionExt as _;
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::rust_connection::RustConnection;
        /// Xorg's virtual core keyboard (the core pointer's pair).
        const CORE_KEYBOARD: u16 = 3;
        let _turn = super::AGENT_BASE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let base = |c: &RustConnection| c.setup().resource_id_base;
        let round_trip = |c: &RustConnection| {
            c.get_input_focus().unwrap().reply().unwrap();
        };
        let core_focus = |c: &RustConnection| c.get_input_focus().unwrap().reply().unwrap().focus;
        // an agent as Agent::new makes one: its base published before its
        // first window, the reverse master, its focus window with the core
        // keyboard on it and the core pointer grabbed (setup_reverse), and its
        // clipboard window (clip::Clip::new: InputOnly, not override-redirect,
        // a child of the root)
        let start_agent = || {
            let conn = xvfb.connect();
            let published = AgentBase::publish(base(&conn));
            let root = conn.setup().roots[0].root;
            conn.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
            let (devs, kfocus) = Agent::setup_reverse(&conn, root).unwrap();
            let clip = conn.generate_id().unwrap();
            conn.create_window(
                0,
                clip,
                root,
                -1,
                -1,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .unwrap()
            .check()
            .unwrap();
            (conn, published, devs, kfocus)
        };
        // the first agent: its windows predate the reverse thread
        let (a, mut a_published, devs, a_focus) = start_agent();
        let root = a.setup().roots[0].root;
        // the reverse thread, from here on for the life of the process: its
        // ClientPointer is the reverse master, it hears every top-level's
        // CreateNotify, and its CreateNotify arm (x_event) gives the client of
        // a top-level the reverse master unless the window is the bridge's
        let rev = xvfb.connect();
        rev.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        let rdevs = reverse::create_master(&rev).unwrap();
        assert_eq!(
            (rdevs.pointer, rdevs.keyboard),
            (devs.pointer, devs.keyboard)
        );
        rev.xinput_xi_set_client_pointer(x11rb::NONE, devs.pointer)
            .unwrap()
            .check()
            .unwrap();
        rev.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
        )
        .unwrap()
        .check()
        .unwrap();
        let (mask, rev_base) = (rev.setup().resource_id_mask, base(&rev));
        let mut adopted = Vec::new();
        let mut created = || {
            round_trip(&rev);
            while let Some(ev) = rev.poll_for_event().unwrap() {
                if let Event::CreateNotify(e) = ev
                    && e.parent == root
                    && !e.override_redirect
                    && !reverse::bridge_window(e.window, mask, rev_base)
                {
                    rev.xinput_xi_set_client_pointer(e.window, devs.pointer)
                        .unwrap()
                        .check()
                        .unwrap();
                    adopted.push(e.window & !mask);
                }
            }
            std::mem::take(&mut adopted)
        };
        // a shown window, with the desktop's keyboard: the reverse thread puts
        // the reverse keyboard's focus on it (keyboard enter)
        let window = |c: &RustConnection| {
            let w = c.generate_id().unwrap();
            c.create_window(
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
            c.map_window(w).unwrap().check().unwrap();
            w
        };
        let shown = xvfb.connect();
        let s = window(&shown);
        assert_eq!(created(), vec![base(&shown)]);
        rev.xinput_xi_set_focus(s, x11rb::CURRENT_TIME, devs.keyboard)
            .unwrap()
            .check()
            .unwrap();
        // the shown window's client types with the reverse keyboard; the first
        // agent has the core keyboard on its focus window
        assert_eq!(core_focus(&shown), s);
        assert_eq!(core_focus(&a), a_focus);
        // the agent's connection is killed (xkill), the agent stops, and the
        // supervisor starts a new one, which gets the departed agent's slot
        rev.kill_client(a_focus).unwrap().check().unwrap();
        a_published.retire();
        drop(a);
        let (b, mut b_published, _, b_focus) = start_agent();
        assert_eq!(
            base(&b),
            a_focus & !mask,
            "the new agent is in the departed agent's slot"
        );
        let xi_focus = |device| {
            rev.xinput_xi_get_focus(device)
                .unwrap()
                .reply()
                .unwrap()
                .focus
        };
        // the reverse thread hears its windows
        let b_adopted = created();
        // the new agent's housekeeping, as keep_reverse does it every round:
        // where its core focus requests say the keyboard is, and grab_core
        // to take it back when that is not its focus window
        let focus = core_focus(&b);
        if focus != b_focus {
            Agent::grab_core(&b, root, b_focus).unwrap();
        }
        round_trip(&b);
        // the keyboard shown windows type with still has the shown window
        assert_eq!(xi_focus(devs.keyboard), s, "the reverse keyboard's focus");
        assert_eq!(
            xi_focus(CORE_KEYBOARD),
            b_focus,
            "the core keyboard's focus"
        );
        // as the agent's connection was not adopted: its core focus is the
        // core keyboard's, and grab_core moves that keyboard only
        assert_eq!(b_adopted, Vec::<u32>::new());
        assert_eq!(focus, b_focus, "the agent's core keyboard focus");
        Agent::grab_core(&b, root, b_focus).unwrap();
        round_trip(&b);
        assert_eq!(xi_focus(devs.keyboard), s);
        assert_eq!(core_focus(&shown), s);
        // an X client after the restart is adopted, as before
        let after = xvfb.connect();
        window(&after);
        assert_eq!(created(), vec![base(&after)]);
        assert_eq!(core_focus(&after), s);
        // and so is the next client in the slot of an agent that has gone
        rev.kill_client(b_focus).unwrap().check().unwrap();
        b_published.retire();
        drop(b);
        let next = xvfb.connect();
        assert_eq!(base(&next), a_focus & !mask, "the departed agent's slot");
        window(&next);
        assert_eq!(created(), vec![base(&next)]);
        assert_eq!(core_focus(&next), s);
    }

    /// A display client's XTest moves the core pointer while the agent holds
    /// it: the agent grabs the master, not its slaves (an XI2 grab floats a
    /// slave, which would leave the core pointer at the screen centre).
    #[test]
    fn a_display_client_moves_the_core_pointer_while_the_bridge_holds_it() {
        use super::Agent;
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xinput::ConnectionExt as _;
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::protocol::xtest;
        use x11rb::wrapper::ConnectionExt as _;
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let bridge = xvfb.connect();
        bridge
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let root = bridge.setup().roots[0].root;
        Agent::setup_reverse(&bridge, root).unwrap();
        // this connection maps nothing, so its ClientPointer stays the core
        // pointer (device 2)
        let client = xvfb.connect();
        xtest::fake_input(&client, super::MOTION_NOTIFY, 0, 0, root, 123, 77, 0)
            .unwrap()
            .check()
            .unwrap();
        client.sync().unwrap();
        let p = client.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!(
            (p.root_x, p.root_y),
            (123, 77),
            "the core pointer did not follow the display client's XTest motion"
        );
    }

    /// A window mapped under the parked core pointer gets no crossing events
    /// from it: device 2 is grabbed by the agent, so its XI_Enter/XI_Motion go
    /// to the grab, not to the window (a free master would give the window a
    /// phantom XI_Enter with deviceid 2, and a core EnterNotify, at map).
    #[test]
    fn a_window_under_the_parked_core_pointer_gets_no_crossing_events_from_it() {
        use super::{Agent, CORE_POINTER, CreateWindowAux, Event, EventMask, WindowClass, xinput};
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xinput::ConnectionExt as _;
        use x11rb::protocol::xproto::ConnectionExt as _;
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let bridge = xvfb.connect();
        bridge
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let root = bridge.setup().roots[0].root;
        let (devs, _kfocus) = Agent::setup_reverse(&bridge, root).unwrap();
        // the reverse master's pointer away from where the window will be
        bridge
            .xinput_xi_warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 0, 0, devs.pointer)
            .unwrap()
            .check()
            .unwrap();
        // a client that maps nothing reads the core pointer's position
        let query = xvfb.connect();
        let p = query.query_pointer(root).unwrap().reply().unwrap();
        let (cx, cy) = (i32::from(p.root_x), i32::from(p.root_y));
        let client = xvfb.connect();
        client
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let w = client.generate_id().unwrap();
        client
            .create_window(
                0,
                w,
                root,
                i16::try_from(cx - 100).unwrap(),
                i16::try_from(cy - 100).unwrap(),
                200,
                200,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(
                    EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW | EventMask::POINTER_MOTION,
                ),
            )
            .unwrap();
        client
            .xinput_xi_select_events(
                w,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![
                        xinput::XIEventMask::ENTER
                            | xinput::XIEventMask::LEAVE
                            | xinput::XIEventMask::MOTION,
                    ],
                }],
            )
            .unwrap()
            .check()
            .unwrap();
        client.map_window(w).unwrap().check().unwrap();
        // the map may send crossing events from the masters; wait a moment
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        let mut bad = Vec::new();
        while std::time::Instant::now() < deadline {
            while let Some(ev) = client.poll_for_event().unwrap() {
                match &ev {
                    Event::EnterNotify(_) | Event::MotionNotify(_) => bad.push(format!("{ev:?}")),
                    Event::XinputEnter(e) if e.deviceid == CORE_POINTER => {
                        bad.push(format!("{ev:?}"))
                    }
                    Event::XinputLeave(e) if e.deviceid == CORE_POINTER => {
                        bad.push(format!("{ev:?}"))
                    }
                    Event::XinputMotion(e) if e.deviceid == CORE_POINTER => {
                        bad.push(format!("{ev:?}"))
                    }
                    _ => {}
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            bad.is_empty(),
            "the window under the parked core pointer got {bad:?}"
        );
    }

    /// A display client's core WarpPointer reaches the agent through its grab
    /// of the core pointer, which forwards it to the desktop: the agent sees
    /// XI_Motion for device 2, and the window it warped over sees nothing (an
    /// ungrabbed master would move over the window: the window would get the
    /// events and the agent none).
    #[test]
    fn a_display_clients_warp_reaches_the_agent_as_the_core_pointer() {
        use super::{Agent, CORE_POINTER, CreateWindowAux, Event, EventMask, WindowClass, xinput};
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xinput::ConnectionExt as _;
        use x11rb::protocol::xproto::ConnectionExt as _;
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let bridge = xvfb.connect();
        bridge
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let root = bridge.setup().roots[0].root;
        let (devs, _kfocus) = Agent::setup_reverse(&bridge, root).unwrap();
        bridge
            .xinput_xi_warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 0, 0, devs.pointer)
            .unwrap()
            .check()
            .unwrap();
        // a window covering the warp target (200, 150), not (0, 0)
        let watcher = xvfb.connect();
        watcher
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let w = watcher.generate_id().unwrap();
        watcher
            .create_window(
                0,
                w,
                root,
                100,
                100,
                200,
                200,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .event_mask(EventMask::POINTER_MOTION | EventMask::ENTER_WINDOW),
            )
            .unwrap();
        watcher
            .xinput_xi_select_events(
                w,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![xinput::XIEventMask::MOTION | xinput::XIEventMask::ENTER],
                }],
            )
            .unwrap()
            .check()
            .unwrap();
        watcher.map_window(w).unwrap().check().unwrap();
        // a display client that maps nothing: its ClientPointer stays device 2
        let client = xvfb.connect();
        client
            .warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 200, 150)
            .unwrap()
            .check()
            .unwrap();
        // the agent's grab receives the warp as XI_Motion for device 2 (the loop ends as
        // soon as it does; the long bound only keeps a loaded run from failing)
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut got = None;
        while std::time::Instant::now() < deadline && got.is_none() {
            while let Some(ev) = bridge.poll_for_event().unwrap() {
                if let Event::XinputMotion(e) = ev
                    && e.deviceid == CORE_POINTER
                {
                    got = Some((e.root_x >> 16, e.root_y >> 16));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            got,
            Some((200, 150)),
            "the agent's core-pointer grab did not receive the display client's warp"
        );
        // and the window under the warp target got nothing from it
        let mut bad = Vec::new();
        while let Some(ev) = watcher.poll_for_event().unwrap() {
            match &ev {
                Event::EnterNotify(_) | Event::MotionNotify(_) => bad.push(format!("{ev:?}")),
                Event::XinputEnter(e) if e.deviceid == CORE_POINTER => bad.push(format!("{ev:?}")),
                Event::XinputMotion(e) if e.deviceid == CORE_POINTER => bad.push(format!("{ev:?}")),
                _ => {}
            }
        }
        assert!(
            bad.is_empty(),
            "the warped-over window got {bad:?} instead of nothing"
        );
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::{remode_for_refresh, same_refresh};

    #[test]
    fn xvnc_modes_stand_for_the_desktop_refresh_within_tolerance() {
        assert!(same_refresh(59_963, 60_000)); // Xvnc's 1920x1080
        assert!(same_refresh(60_000, 59_940)); // a 59.94 Hz monitor
        assert!(!same_refresh(59_375, 60_000)); // Xvnc's 640x480: 0.625 Hz off
        assert!(same_refresh(144_000, 143_500)); // 0.5 % at 144 Hz is 0.72 Hz
        assert!(!same_refresh(120_000, 144_000));
        assert!(!same_refresh(0, 60_000));
    }

    #[test]
    fn remode_only_towards_the_desktop_refresh() {
        assert!(remode_for_refresh(59_375, 60_000, 640, 480)); // Xvnc's 640x480 -> 60
        assert!(!remode_for_refresh(59_963, 60_000, 1920, 1080)); // close enough
        assert!(remode_for_refresh(59_963, 144_000, 1920, 1080));
        // 8K@144 can only say 129.45 Hz, still closer than 60
        assert!(remode_for_refresh(60_000, 144_000, 7680, 4320));
        assert!(!remode_for_refresh(129_453, 144_000, 7680, 4320));
        // 16384x16384 can say at most 16 Hz: never re-mode a 60 Hz output to that
        assert!(!remode_for_refresh(60_000, 60_000, 16384, 16384));
        assert!(!remode_for_refresh(59_000, 60_000, 16384, 16384));
    }
}
