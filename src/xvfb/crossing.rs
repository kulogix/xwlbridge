//! The desktop pointer's core crossing events on the window under the core
//! pointer's parked sprite (-showwindows, -reverseinput).
//!
//! The agent grabs the virtual core pointer (device 2), and only display
//! clients move it: its sprite stays on one window, S (the one at the screen
//! centre, typically), and the X server keeps the window it is in, in
//! `PointerWindows[2]` (`dix/enterleave.c`, `CoreEnterLeaveEvents`, and
//! `CheckMotion` at every map, unmap and configure). Its multi-pointer rule
//! then changes the reverse master's core EnterNotify and LeaveNotify on that
//! window and its ancestors, where a server with one master pointer (GNOME's
//! own Xwayland) sends them all:
//! - on the window itself it sends none (cases 2A and 3A: `HasPointer`);
//! - on an ancestor it sends no virtual one (3B: `FirstPointerChild`), and an
//!   ancestor the reverse pointer enters or leaves itself gets detail
//!   Inferior instead of Ancestor or Nonlinear (2B);
//! - while the reverse master is grabbed, `HasPointer` is false, so the
//!   window gets its events and only the ancestors' change.
//!
//! `PointerWindows[2]` also follows the agent's grab: a grab of device 2 that
//! changes window runs its own crossing to the grab window
//! (`ActivatePointerGrab`, dix/events.c), which leaves the entry there until
//! the sprite next changes window. So [`Park`] (the agent's) moves the grab
//! to the agent's window off the screen and back to the root at every change
//! of S: on the root the rule touches no client window, and the X server
//! sends every crossing itself, in order. The grab off the screen shows a
//! copy of device 2's cursor, so display clients see no change.
//!
//! What the park leaves, [`Fixer`] (the -showwindows thread's) sends: the
//! crossings the rule withholds in the moment between a change of S and the
//! park, and the root's own while parked. XI2 crossing has no such rule
//! (`DeviceEnterLeaveEvents`): the reverse master's XI_Enter and XI_Leave on
//! those windows are the core events a one-master server sends, detail for
//! detail. So the agent's grab reports S ([`Sprite`]), the fixer selects the
//! reverse master's XI_Enter/XI_Leave on S and its ancestors, works out which
//! of them the rule withheld ([`dix_detail`], which the tests check against
//! `mirror`, a port of `enterleave.c`), leaves out those the X server sent
//! after all (an oracle connection that selects those windows' core
//! crossings: the park landed first), and sends the rest with SendEvent: the
//! same type, root, child, coordinates, state, mode, detail, focus and
//! same-screen flag, to the window's EnterWindow/LeaveWindow selections, not
//! propagated. Such an event has send_event set and comes after the X
//! server's own events of that crossing; the changed event of 2B (detail
//! Inferior) went out and cannot be taken back; under a grab of the reverse
//! master nothing is sent, since the X server then gives crossing events only
//! to the grabbing client, which SendEvent cannot single out. A window mapped
//! under both pointers by one request is on the chain before anything could
//! select it: the fixer infers its events from where the pointer came from.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use x11rb::connection::Connection as _;
use x11rb::cookie::Cookie;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, ConnectionExt as _, EnterNotifyEvent, EventMask, GrabMode, GrabStatus, KeymapNotifyEvent,
    Window,
};
use x11rb::rust_connection::RustConnection;

/// Core and XI2 detail values (they are the same numbers).
pub const ANCESTOR: u8 = 0;
pub const VIRTUAL: u8 = 1;
pub const INFERIOR: u8 = 2;
pub const NONLINEAR: u8 = 3;
pub const NONLINEAR_VIRTUAL: u8 = 4;

/// Xorg's virtual core pointer.
const CORE_POINTER: u16 = 2;

/// `PointerWindows[2]` as the agent's grab reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpriteState {
    /// The window the multi-pointer rule tests the reverse master's crossings
    /// against.
    pub window: Window,
    /// The window device 2's sprite is on. They differ while the agent's grab
    /// parks `PointerWindows[2]` on the root ([`Park`]): a crossing of the
    /// grab (mode Grab, ours) moves `PointerWindows[2]` to the grab window,
    /// while the sprite stays where it is until it next changes window (then
    /// both are that window, until the agent parks it again).
    pub sprite: Window,
    /// The X time device 2's sprite last changed window (0: not since the
    /// grab).
    pub time: u32,
}

/// Device 2's sprite window, shared from the agent (which hears it through its
/// grab) with the reverse thread (which sends what the rule withheld). Each
/// change has a new generation; `None` is unknown (no agent holds device 2).
pub struct Sprite {
    shared: Mutex<Shared>,
}

struct Shared {
    generation: u64,
    /// One per grab of device 2 (an agent's): only that agent's end clears it.
    epoch: u64,
    state: Option<SpriteState>,
    /// Device 2's position as the agent's grab last reported it (its
    /// motions and crossings); a change makes no new generation.
    position: Option<(i16, i16)>,
}

impl Default for Sprite {
    fn default() -> Self {
        Self::new()
    }
}

impl Sprite {
    pub const fn new() -> Sprite {
        Sprite {
            shared: Mutex::new(Shared {
                generation: 0,
                epoch: 0,
                state: None,
                position: None,
            }),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Shared) -> R) -> R {
        let mut g = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut g)
    }

    fn set(g: &mut Shared, s: Option<SpriteState>) {
        if g.state != s {
            g.generation += 1;
            g.state = s;
        }
    }

    /// An agent grabbed device 2 on `root` with the sprite on `sprite`; the
    /// grab's number, for [`stopped`](Self::stopped).
    pub fn grabbed(&self, root: Window, sprite: Window) -> u64 {
        self.with(|g| {
            g.epoch += 1;
            Self::set(
                g,
                Some(SpriteState {
                    window: root,
                    sprite,
                    time: 0,
                }),
            );
            g.epoch
        })
    }

    /// A crossing of device 2 the agent's grab saw.
    pub fn crossed(&self, c: SpriteCrossing) {
        self.with(|g| {
            let next = match (c, g.state) {
                (SpriteCrossing::Moved(w, time), _) => SpriteState {
                    window: w,
                    sprite: w,
                    time,
                },
                (SpriteCrossing::Regrabbed(w), Some(st)) => SpriteState { window: w, ..st },
                // (a grab's crossing before anyone published the grab)
                (SpriteCrossing::Regrabbed(_), None) => return,
            };
            Self::set(g, Some(next))
        });
    }

    /// The agent of grab `epoch` stopped: no one holds device 2, unless a
    /// newer agent grabbed it already.
    pub fn stopped(&self, epoch: u64) {
        self.with(|g| {
            if g.epoch == epoch {
                Self::set(g, None);
            }
        });
    }

    /// The generation and the state.
    pub fn get(&self) -> (u64, Option<SpriteState>) {
        self.with(|g| (g.generation, g.state))
    }

    /// Device 2 is at (x, y) on the root (its motion or crossing through
    /// the agent's grab, or a query).
    pub fn at(&self, x: i16, y: i16) {
        self.with(|g| g.position = Some((x, y)));
    }

    /// Where device 2 was last reported, if anywhere.
    pub fn position(&self) -> Option<(i16, i16)> {
        self.with(|g| g.position)
    }
}

/// Device 2's position from an event of the agent's grab (its crossings and
/// motions carry the sprite's root position).
pub fn core_position_of(ev: &Event) -> Option<(i16, i16)> {
    match ev {
        Event::XinputEnter(e) | Event::XinputLeave(e) if e.deviceid == CORE_POINTER => {
            Some((fp(e.root_x), fp(e.root_y)))
        }
        Event::XinputMotion(e) if e.deviceid == CORE_POINTER => Some((fp(e.root_x), fp(e.root_y))),
        _ => None,
    }
}

/// Device 2's position on `root` now (one round trip).
pub fn core_position(x: &RustConnection, root: Window) -> Option<(i16, i16)> {
    let r = x
        .xinput_xi_query_pointer(root, CORE_POINTER)
        .ok()?
        .reply()
        .ok()?;
    Some((fp(r.root_x), fp(r.root_y)))
}

/// The process's: the running agent's device 2.
pub static CORE_SPRITE: Sprite = Sprite::new();

/// What a crossing of device 2 did, from an event of the agent's grab:
/// device 2's XI_Enter on the window it ended in (detail Ancestor, Inferior
/// or Nonlinear; the virtual ones are on the windows in between).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpriteCrossing {
    /// Its sprite went to this window at this X time (mode Normal: a display
    /// client moved it, or a window mapped, went, moved or was raised under
    /// it, the bridge's raise of the window the desktop pointer enters
    /// among them), and `PointerWindows[2]` with it (`CheckMotion`).
    Moved(Window, u32),
    /// Its grab changed window (mode Grab or Ungrab: the agent's own grabs):
    /// `PointerWindows[2]` is this window now (`ActivatePointerGrab`), the
    /// sprite stays where it is.
    Regrabbed(Window),
}

pub fn sprite_crossing(ev: &Event) -> Option<SpriteCrossing> {
    match ev {
        Event::XinputEnter(e)
            if e.deviceid == CORE_POINTER
                && matches!(u8::from(e.detail), ANCESTOR | INFERIOR | NONLINEAR) =>
        {
            Some(if e.mode == xinput::NotifyMode::NORMAL {
                SpriteCrossing::Moved(e.event, e.time)
            } else {
                SpriteCrossing::Regrabbed(e.event)
            })
        }
        _ => None,
    }
}

/// How long a re-park that failed waits before the next try (a client's
/// synchronous grab freezes device 2: `GrabFrozen`).
const PARK_RETRY: Duration = Duration::from_millis(50);

/// The agent's side: keeps `PointerWindows[2]` on the root, where the
/// multi-pointer rule touches no client window.
///
/// `ActivatePointerGrab` (dix/events.c) runs the grab's own crossing
/// whenever the grab window changes, and `CoreEnterLeaveEvents` ends it with
/// `EnterWindow`: `PointerWindows[2]` is then the grab window until device
/// 2's sprite next changes window (`CheckMotion` sets it to the sprite's
/// new one). On the root the rule touches no client window: `HasPointer`
/// holds only for the root itself, and `FirstPointerChild` for nothing (the
/// root is no window's descendant). So the X server sends the reverse
/// master's core crossings itself, in order, on every client window. At
/// each change of device 2's sprite window (its XI_Enter through the grab)
/// the agent moves its grab to `spot` (its own InputOnly window off the
/// screen, which no pointer enters) and back to the root: two crossings of
/// mode Grab, which only the agent's grab gets (an XI2 grab's core mask is
/// 0), and `PointerWindows[2]` is the root again. A grab on the window it is
/// on already makes no crossing (`ActivatePointerGrab`), hence the stop on
/// `spot`. Until that lands, [`Fixer`] sends what the rule withheld.
///
/// The grab on `spot` carries a copy of device 2's cursor: `PostNewCursor`
/// takes a grab's cursor, else the cursor of the grab window's chain when
/// that window is no ancestor of the sprite's (here the root's), and display
/// clients (XFixes readers with device 2 as their ClientPointer, Xvnc's
/// viewers, to which TigerVNC sends every device's cursor at once) would see
/// that for the moment between the two grabs. The copy shows them the same
/// image; the grab on the root gives the sprite window's own cursor back.
pub struct Park {
    root: Window,
    spot: Window,
    /// The grab's event mask (`Agent::grab_core`'s).
    mask: u32,
    argb: Option<super::cursor::Argb>,
    /// Device 2's sprite changed window since the last re-park.
    due: bool,
    /// After a re-park that failed: not before then.
    retry_at: Option<Instant>,
    /// Re-parks done, and the last failure's status (logged once a row).
    done: u64,
    failing: Option<xproto::GrabStatus>,
}

impl Park {
    /// For the agent's grab of device 2 on `root` (event mask `mask`), with
    /// `spot` its window off the screen.
    pub fn new(conn: &RustConnection, root: Window, spot: Window, mask: u32) -> Park {
        // GetCursorImage is XFixes 1 (a client that asked for no version has 0)
        let fixes = xfixes::query_version(conn, 5, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        let argb = if fixes {
            super::cursor::Argb::new(conn, root).ok().flatten()
        } else {
            None
        };
        if argb.is_none() {
            crate::vlog!(
                "-showwindows: no ARGB cursors or XFixes: parking the core pointer shows the root's cursor in between"
            );
        }
        Park {
            root,
            spot,
            mask,
            argb,
            due: false,
            retry_at: None,
            done: 0,
            failing: None,
        }
    }

    /// An event of the agent's grab: device 2's crossings go to `sprite`, and
    /// a new sprite window makes a re-park due. True if it was one.
    pub fn event(&mut self, sprite: &Sprite, ev: &Event) -> bool {
        if let Some((x, y)) = core_position_of(ev) {
            sprite.at(x, y);
        }
        let Some(c) = sprite_crossing(ev) else {
            return matches!(ev, Event::XinputLeave(e) if e.deviceid == CORE_POINTER);
        };
        sprite.crossed(c);
        if let SpriteCrossing::Moved(w, _) = c {
            // (on the root it is where it belongs already)
            self.due = w != self.root;
        }
        true
    }

    /// The status of the last re-park that failed, while it has not
    /// succeeded since.
    #[cfg(test)]
    pub fn failing(&self) -> Option<xproto::GrabStatus> {
        self.failing
    }

    /// When [`run`](Self::run) has work: now, or the retry's time.
    pub fn next_due(&self) -> Option<Instant> {
        self.due.then(|| self.retry_at.unwrap_or_else(Instant::now))
    }

    /// Parks `PointerWindows[2]` on the root again, if due: one round trip
    /// for device 2's cursor and one for the two grabs.
    pub fn run(&mut self, conn: &RustConnection) {
        if !self.due || self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        match self.repark(conn) {
            Ok((xproto::GrabStatus::SUCCESS, xproto::GrabStatus::SUCCESS)) => {
                self.due = false;
                self.retry_at = None;
                self.done += 1;
                if self.failing.take().is_some() || self.done <= 2 || self.done.is_multiple_of(500)
                {
                    crate::vlog!(
                        "-showwindows: the core pointer's sprite changed window: parked it on the root again ({} so far)",
                        self.done
                    );
                }
            }
            Ok((a, b)) => {
                let status = if a == xproto::GrabStatus::SUCCESS {
                    b
                } else {
                    a
                };
                if self.failing != Some(status) {
                    crate::vlog!(
                        "-showwindows: can't park the core pointer ({status:?}): its window's crossings are the bridge's until it can"
                    );
                }
                self.failing = Some(status);
                self.retry_at = Some(Instant::now() + PARK_RETRY);
            }
            Err(e) => {
                crate::vlog!("-showwindows: can't park the core pointer: {e}");
                self.retry_at = Some(Instant::now() + PARK_RETRY);
            }
        }
    }

    /// The two grabs' statuses.
    fn repark(
        &self,
        conn: &RustConnection,
    ) -> Result<(xproto::GrabStatus, xproto::GrabStatus), ReplyError> {
        let copy = self.cursor_copy(conn);
        let via =
            super::Agent::grab_core_on(conn, self.spot, copy.unwrap_or(x11rb::NONE), self.mask)?;
        let back = super::Agent::grab_core_on(conn, self.root, x11rb::NONE, self.mask)?;
        // (the grab holds its own reference)
        if let Some(c) = copy {
            conn.free_cursor(c)?.ignore_error();
        }
        Ok((via.reply()?.status, back.reply()?.status))
    }

    /// An ARGB cursor of device 2's cursor image (the agent's ClientPointer is
    /// device 2), if it can make one.
    fn cursor_copy(&self, conn: &RustConnection) -> Option<xproto::Cursor> {
        let argb = self.argb.as_ref()?;
        let img = xfixes::get_cursor_image(conn).ok()?.reply().ok()?;
        let (c, made) = argb
            .cursor(
                conn,
                self.root,
                (img.width, img.height),
                (img.xhot, img.yhot),
                &img.cursor_image,
            )
            .ok()?;
        made.ignore_error();
        Some(c)
    }
}

/// The windows from the root down to the one `device`'s sprite is on (each
/// one's `XIQueryPointer` child is the next).
pub fn sprite_path(
    x: &RustConnection,
    root: Window,
    device: u16,
) -> Result<Vec<Window>, ReplyError> {
    let mut path = vec![root];
    loop {
        let w = *path.last().unwrap_or(&root);
        let r = x.xinput_xi_query_pointer(w, device)?.reply()?;
        if r.child == x11rb::NONE || path.len() > 64 {
            return Ok(path);
        }
        path.push(r.child);
    }
}

/// The windows from the root down to `w` (QueryTree's parents).
fn parents(x: &RustConnection, w: Window) -> Result<Vec<Window>, ReplyError> {
    let mut path = vec![w];
    loop {
        let parent = x.query_tree(*path.last().unwrap_or(&w))?.reply()?.parent;
        if parent == x11rb::NONE || path.len() > 64 {
            path.reverse();
            return Ok(path);
        }
        path.push(parent);
    }
}

/// The core event dix sends on window W for the reverse master's crossing
/// event of `detail` there, when device 2's `PointerWindows` entry is W
/// (`on_s`) or a descendant of W (W is then a strict ancestor of S): `None`
/// for none, else its detail. On any other window it is the event itself.
///
/// `enterleave.c` (xserver ad26c26): every function there tests the window an
/// event is for with `HasPointer` (another master's `PointerWindows` entry is
/// that window, unless the moving device is grabbed) and, all but the
/// Inferior ones, with `FirstPointerChild` (another master's entry is a
/// descendant): Leave Inferior (case 6, `CoreEnterLeaveToDescendant`) and Enter
/// Inferior (case 8, `CoreEnterLeaveToAncestor`) only with `HasPointer`; the
/// virtual ones (`CoreEnterNotifies`, `CoreLeaveNotifies`) with both, and
/// none; Ancestor and Nonlinear (cases 2 and 4) with `HasPointer`, and
/// `FirstPointerChild` makes them Inferior. `CoreLeaveNotifies` stops at the
/// first such window, but every window above it is an ancestor of S as well.
pub fn dix_detail(detail: u8, on_s: bool, grabbed: bool) -> Option<u8> {
    if on_s {
        // FirstPointerChild(S) is none: device 2 is on S itself
        return grabbed.then_some(detail);
    }
    match detail {
        VIRTUAL | NONLINEAR_VIRTUAL => None,
        ANCESTOR | NONLINEAR => Some(INFERIOR),
        d => Some(d),
    }
}

/// What of the reverse keyboard's XKB controls the core event state takes
/// (`XkbGetControls` on the reverse master keyboard).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Controls {
    pub num_groups: u8,
    /// `groups_wrap`: the out-of-range action (bits 6-7) and the redirect
    /// group (bits 4-5).
    pub groups_wrap: u8,
    /// The internal modifiers' mask (`ctrls->internal.mask`).
    pub internal: u8,
    /// The ignore-lock modifiers' mask (`ctrls->ignore_lock.mask`).
    pub ignore_lock: u8,
}

impl Default for Controls {
    /// The X server's for a keymap of four groups (none to wrap but the core
    /// state's own two bits) and no internal or ignore-lock modifiers, as the
    /// engines' keymaps have: used when the controls can't be read.
    fn default() -> Self {
        Controls {
            num_groups: 4,
            groups_wrap: 0,
            internal: 0,
            ignore_lock: 0,
        }
    }
}

impl Controls {
    pub fn of(r: &xkb::GetControlsReply) -> Controls {
        Controls {
            num_groups: r.num_groups,
            groups_wrap: r.groups_wrap,
            internal: u16::from(r.internal_mods_mask) as u8,
            ignore_lock: u16::from(r.ignore_lock_mods_mask) as u8,
        }
    }

    /// `XkbAdjustGroup` (xkb/xkbUtils.c, xserver ad26c26): a group number out
    /// of `0..num_groups` brought into it by `groups_wrap`'s action.
    fn adjust_group(&self, mut group: i32) -> u8 {
        let n = i32::from(self.num_groups);
        if n == 0 {
            return 0;
        }
        // XkbOutOfRangeGroupAction, XkbOutOfRangeGroupNumber
        let action = self.groups_wrap & 0xc0;
        let redirect = || {
            let g = i32::from((self.groups_wrap & 0x30) >> 4);
            if g >= n { 0 } else { g }
        };
        if group < 0 {
            while group < 0 {
                group = match action {
                    // XkbClampIntoRange
                    0x40 => 0,
                    // XkbRedirectIntoRange
                    0x80 => redirect(),
                    // XkbWrapIntoRange
                    _ => group + n,
                };
            }
        } else if group >= n {
            group = match action {
                0x40 => n - 1,
                0x80 => redirect(),
                _ => group % n,
            };
        }
        group as u8
    }
}

/// `XkbCharToInt`: a group byte of the X server's state as a signed number.
fn char_to_int(v: u8) -> i32 {
    i32::from(v as i8)
}

/// The core event state of a crossing from its XI2 one, as the X server
/// builds a core crossing's (`CoreEnterLeaveEvent`, dix/events.c: the
/// buttons 1 to 5, then `XkbGrabStateFromRec`, the keyboard's `grab_mods`
/// and `group`). An XI2 crossing carries the master keyboard's base, latched
/// and locked modifiers and groups only (`DeviceEnterLeaveEvent` callocs the
/// event and leaves the effective ones 0), so the derived ones are worked out
/// as `XkbComputeDerivedState` (xkb/xkbUtils.c) does, with the keyboard's
/// controls `c`: the modifiers are the three together, less the internal
/// ones, less the ignore-lock ones but for those down or latched; the group
/// is the sum of the three (the locked one is in range already), in the
/// X server's byte, brought into the keymap's groups when it is not.
pub fn core_state(e: &xinput::EnterEvent, c: &Controls) -> u16 {
    let (base, latched, locked) = (e.mods.base as u8, e.mods.latched as u8, e.mods.locked as u8);
    let lookup = (base | latched | locked) & !c.internal;
    let grab = (lookup & !c.ignore_lock) | ((base | latched) & c.ignore_lock);
    let sum = e
        .group
        .locked
        .wrapping_add(e.group.base)
        .wrapping_add(e.group.latched);
    let group = if sum >= c.num_groups {
        c.adjust_group(char_to_int(sum))
    } else {
        sum
    };
    // XkbBuildCoreState
    let mut state = u16::from(grab) | (u16::from(group & 3) << 13);
    for b in 1..=5u32 {
        let (word, bit) = ((b / 32) as usize, b % 32);
        if e.buttons.get(word).is_some_and(|m| m & (1 << bit) != 0) {
            state |= 1 << (7 + b);
        }
    }
    state
}

/// Whether the XI2 event says a button is down: the press made an implicit
/// grab (whoever selected the press), and the X server gives a grabbed
/// pointer's crossing events only to the grabbing client.
fn buttons_down(e: &xinput::EnterEvent) -> bool {
    e.buttons.iter().any(|&m| m != 0)
}

fn fp(v: i32) -> i16 {
    (v >> 16) as i16
}

/// Each chain window's child at a position (None where there is none, or the
/// window is gone).
fn replies(
    cookies: Vec<Cookie<'_, RustConnection, xproto::TranslateCoordinatesReply>>,
) -> Vec<Window> {
    cookies
        .into_iter()
        .map(|c| c.reply().map_or(x11rb::NONE, |r| r.child))
        .collect()
}

/// One XI2 crossing event of the reverse master.
#[derive(Clone, Debug)]
struct Crossing {
    enter: bool,
    e: xinput::EnterEvent,
    /// The event's sequence number: the request of ours the X server had
    /// done last when it sent it.
    seq: u64,
}

/// A core crossing event the oracle connection got: the X server sent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Delivered {
    enter: bool,
    window: Window,
    detail: u8,
    time: u32,
    root: (i16, i16),
}

/// What the fixer sends for one withheld event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Send {
    at: usize,
    detail: u8,
    child: Window,
    /// The rule withheld the whole EnterNotify, so also the KeymapNotify dix
    /// sends after it to the window's KeymapState selections.
    keymap: bool,
}

/// A raise of the bridge's (`Fixer::raised`): the requests from `from` to
/// `until` (its motion's, once sent), and device 2's path from before it.
#[derive(Clone, Debug)]
struct Raise {
    from: u64,
    until: u64,
    /// Its motion is not sent yet.
    open: bool,
    path: Vec<Window>,
}

/// The reverse thread's side: selects the reverse master's XI_Enter/XI_Leave on
/// S and its ancestors and sends the core crossing events the multi-pointer
/// rule withheld there. Its X connection is the one whose XTest moves the
/// reverse master (its ClientPointer), so what it sends goes out after the
/// crossing's own events and before the next request of that connection.
///
/// A window mapped (or moved, or raised) under both pointers by one request
/// moves both sprites at once, device 2's first (the X server walks its
/// devices in order, `WindowsRestructured`), so the rule already uses the new
/// window for the reverse master's crossing, on windows nothing selected yet.
/// Every top-level is selected too: the crossing's LeaveNotify on the one the
/// pointer came from (or the root's) says where it came from, and with the
/// windows at its position that gives the EnterNotify each new window of the
/// chain got from a one-master server (`infer`).
///
/// Most of the time there is nothing to do: the agent parks
/// `PointerWindows[2]` on the root ([`Park`]), so the chain is the root
/// alone, and the X server sends every client window's crossings itself.
/// The fixer works in the moment between a change of device 2's sprite
/// window and the agent's park, and for the root's own crossings while it
/// is parked there. Which of the rule's events the X server did send after
/// all (the park landed before the crossing) the oracle says: a connection
/// of its own that selects the core crossings of the chain's windows, so it
/// gets what their clients get. An event it got is not sent again.
pub struct Fixer {
    sprite: Option<&'static Sprite>,
    pointer: u16,
    /// The reverse master keyboard (the core state's modifiers and group).
    keyboard: u16,
    /// Its XKB controls, as the core state takes them (None: to be read).
    controls: Option<Controls>,
    root: Window,
    generation: Option<u64>,
    /// The root down to the window device 2's sprite must be on.
    sprite_path: Vec<Window>,
    /// The root down to S (`PointerWindows[2]`).
    chain: Vec<Window>,
    /// The X time the chain last changed at (device 2's crossing), if known.
    changed_at: Option<u32>,
    /// The deepest window of `chain` the reverse pointer is in and the child
    /// of it (not on `chain`) it is in, as of the last crossing: the child a
    /// virtual LeaveNotify names when the pointer leaves from there.
    inner: Option<(Window, Window)>,
    /// Windows with our XI_Enter/XI_Leave selection for the reverse master,
    /// besides the root (whose selection the thread keeps) and the top-levels.
    selected: HashSet<Window>,
    /// The root's children, selected for as long as they live.
    toplevels: HashSet<Window>,
    /// The last crossing that touched no window of the chain: it may be the
    /// one a new chain's change came with.
    stray: Option<Vec<Crossing>>,
    pending: Vec<Crossing>,
    /// XTest moved the reverse pointer since the last settle.
    moved: bool,
    /// The request numbers of the motions whose crossing is not worked yet.
    unsettled: VecDeque<u64>,
    /// `moving` found this motion may withhold: `moved_by` takes it.
    motion_due: bool,
    /// The request numbers of the last XTest motions: their crossings are
    /// the motions', never a restructure's (device 2 moved by another
    /// request).
    motions: VecDeque<u64>,
    /// The X time of device 2's last change of sprite window taken in.
    seen_change: Option<u32>,
    /// The bridge's raises of the top-level the desktop pointer enters,
    /// which it sends right before that motion (the last few).
    raises: VecDeque<Raise>,
    /// The reverse pointer is (or may be) on the root's own background: its
    /// crossings there are the root's own, which the rule withholds while
    /// `PointerWindows[2]` is the root.
    on_root: bool,
    /// The oracle's connection (none: every withheld event is sent).
    oracle: Option<RustConnection>,
    /// The windows it selects the core crossings of.
    oracle_on: HashSet<Window>,
    /// What it got that no event the rule withheld matched yet.
    delivered: Vec<Delivered>,
    sent: u64,
    /// Withheld by the rule as the fixer saw it, sent by the X server all the
    /// same (the oracle got them).
    vetoed: u64,
    /// A selection or an event went out on the reverse connection since
    /// [`take_wrote`](Self::take_wrote): with the Wayland seat moving the
    /// reverse master (seatroute.rs), the seat's next input must wait until
    /// the X server has done them.
    wrote: std::cell::Cell<bool>,
    /// Tests only: run once when `flush` has sent events, before it writes
    /// them out (a test stops the X server there, to have the bridge's next
    /// seat input reach it first unless the bridge waits).
    #[cfg(test)]
    pub before_write: Option<Box<dyn FnOnce() + std::marker::Send>>,
}

impl Fixer {
    /// One that does nothing (no agent's sprite to work with).
    pub fn off(root: Window) -> Fixer {
        Fixer {
            sprite: None,
            pointer: 0,
            keyboard: 0,
            controls: None,
            root,
            generation: None,
            sprite_path: Vec::new(),
            chain: Vec::new(),
            changed_at: None,
            inner: None,
            selected: HashSet::new(),
            toplevels: HashSet::new(),
            stray: None,
            pending: Vec::new(),
            moved: false,
            unsettled: VecDeque::new(),
            motion_due: false,
            motions: VecDeque::new(),
            seen_change: None,
            raises: VecDeque::new(),
            on_root: true,
            oracle: None,
            oracle_on: HashSet::new(),
            delivered: Vec::new(),
            sent: 0,
            vetoed: 0,
            wrote: std::cell::Cell::new(false),
            #[cfg(test)]
            before_write: None,
        }
    }

    /// For the reverse master `pointer` and its keyboard `keyboard`, with
    /// device 2's sprite from `sprite`. The connection must select the
    /// reverse master's XI_Enter and XI_Leave on `root` itself (it keeps its
    /// other root selections), and the root's SubstructureNotify (top-levels
    /// coming and going), and have done XkbUseExtension. `oracle` is a
    /// connection to the same X server that does nothing else.
    pub fn new(
        sprite: &'static Sprite,
        pointer: u16,
        keyboard: u16,
        root: Window,
        oracle: Option<RustConnection>,
    ) -> Fixer {
        Fixer {
            sprite: Some(sprite),
            pointer,
            keyboard,
            oracle,
            ..Fixer::off(root)
        }
    }

    /// Selects the top-levels there are already, and the reverse keyboard's
    /// XKB keyboard and controls changes; takes where the reverse pointer is
    /// (a new reverse master starts at the screen centre, `InitializeSprite`,
    /// and one an earlier agent made stays where it was, maybe in a
    /// top-level) and the keyboard's controls. One round trip.
    pub fn start(&mut self, x: &RustConnection) {
        if self.sprite.is_none() {
            return;
        }
        self.oracle_select(&[self.root]);
        let at = x.xinput_xi_query_pointer(self.root, self.pointer);
        let controls = x.xkb_get_controls(self.keyboard);
        let tree = x.query_tree(self.root);
        if let Ok(c) = x.xkb_select_events(
            self.keyboard,
            xkb::EventType::from(0u16),
            xkb::EventType::NEW_KEYBOARD_NOTIFY | xkb::EventType::CONTROLS_NOTIFY,
            xkb::MapPart::from(0u16),
            xkb::MapPart::from(0u16),
            &xkb::SelectEventsAux::new(),
        ) {
            c.ignore_error();
        }
        // child None: on the root's own background
        if let Some(r) = at.ok().and_then(|c| c.reply().ok()) {
            self.on_root = r.child == x11rb::NONE;
        }
        self.controls = Some(Self::controls_of(controls.ok()));
        if let Ok(tree) = tree.map(|c| c.reply()) {
            for w in tree.map(|t| t.children).unwrap_or_default() {
                self.toplevel(x, w);
            }
        }
        let _ = x.flush();
    }

    /// The controls from an XkbGetControls cookie (the defaults without one).
    fn controls_of(c: Option<Cookie<'_, RustConnection, xkb::GetControlsReply>>) -> Controls {
        match c.map(|c| c.reply()) {
            Some(Ok(r)) => Controls::of(&r),
            Some(Err(e)) => {
                crate::vlog!(
                    "-showwindows: can't read the reverse keyboard's XKB controls ({e}): the sent crossings' group is not wrapped into its groups"
                );
                Controls::default()
            }
            None => Controls::default(),
        }
    }

    /// The bridge loaded a keymap onto the reverse keyboard: its controls
    /// (the number of groups) are read again before the next event is sent.
    pub fn keyboard_changed(&mut self) {
        self.controls = None;
    }

    /// The bridge raised top-level `w` (requests `first` to `last`: its own
    /// and the popups' above it) for the desktop pointer entering it, right
    /// before that motion; `rect` is its outer rectangle on the root (x, y,
    /// width, height) as the bridge has it. When `w` covers device 2's
    /// position and device 2 is not in it already, the raise can move device
    /// 2's sprite into `w` (`WindowsRestructured`, before the reverse
    /// master's crossing): `PointerWindows[2]` then leaves the root, and the
    /// rule withholds the crossing into `w`. Whether it did is known only
    /// once the crossing is read (`batch`), against device 2's path from
    /// before the raise, kept here; the agent's park normally cannot land
    /// between the raise and its motion, which leave in one flush (a pending
    /// display-client report can make `motion`'s `wm_facts` round trip first,
    /// rare: F10). Elsewhere it moves nothing, and nothing changes.
    pub fn raised(&mut self, w: Window, first: u64, last: u64, rect: Option<(i16, i16, u16, u16)>) {
        let Some(sprite) = self.sprite else {
            return;
        };
        if self.chain.is_empty() || self.sprite_path.get(1) == Some(&w) {
            return;
        }
        let clear = match (sprite.position(), rect) {
            (Some((px, py)), Some((x, y, width, height))) => {
                let (px, py) = (i32::from(px), i32::from(py));
                let (x, y) = (i32::from(x), i32::from(y));
                px < x || py < y || px >= x + i32::from(width) || py >= y + i32::from(height)
            }
            _ => false,
        };
        if clear {
            return;
        }
        // (the motion's refresh is skipped until the raise's motion is sent)
        self.end_raise();
        if self.raises.len() == 4 {
            self.raises.pop_front();
        }
        self.raises.push_back(Raise {
            from: first,
            until: last,
            open: true,
            path: self.sprite_path.clone(),
        });
    }

    /// A raise is sent and its motion not yet (see [`raised`](Self::raised)).
    pub fn raising(&self) -> bool {
        self.raises.back().is_some_and(|r| r.open)
    }

    /// No motion follows the last raise.
    fn end_raise(&mut self) {
        if let Some(r) = self.raises.back_mut() {
            r.open = false;
        }
    }

    /// Device 2's path from before the raise whose requests (or motion)
    /// include `seq`, if one may have moved it.
    fn raise_of(&mut self, seq: u64) -> Option<Vec<Window>> {
        // (sequence numbers only grow: an older raise is done with)
        while self
            .raises
            .front()
            .is_some_and(|r| r.until < seq && !r.open)
        {
            self.raises.pop_front();
        }
        self.raises
            .iter()
            .find(|r| r.from <= seq && seq <= r.until)
            .map(|r| r.path.clone())
    }

    fn toplevel(&mut self, x: &RustConnection, w: Window) {
        if self.toplevels.insert(w) && !self.selected.contains(&w) {
            self.select(x, w, true);
        }
    }

    /// How many events it sent.
    #[cfg(test)]
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// How many events the rule withheld as the fixer saw it that the X
    /// server sent all the same.
    #[cfg(test)]
    pub fn vetoed(&self) -> u64 {
        self.vetoed
    }

    /// The reverse master's XI2 crossing event, of sequence number `seq`: kept
    /// for [`flush`](Self::flush) (true: nobody else's). A top-level's
    /// creation and end are seen too.
    pub fn event(&mut self, x: &RustConnection, ev: &Event, seq: u64) -> bool {
        if self.sprite.is_none() {
            return false;
        }
        let (enter, e) = match ev {
            Event::XinputEnter(e) => (true, e),
            Event::XinputLeave(e) => (false, e),
            Event::CreateNotify(e) if e.parent == self.root => {
                self.toplevel(x, e.window);
                return false;
            }
            // reparented to the root (a window manager's frame let go), or
            // away from it (into another client's window: XEmbed)
            Event::ReparentNotify(e) if e.parent == self.root => {
                self.toplevel(x, e.window);
                return false;
            }
            Event::ReparentNotify(e) => {
                if self.toplevels.remove(&e.window) && !self.selected.contains(&e.window) {
                    self.select(x, e.window, false);
                }
                return false;
            }
            Event::DestroyNotify(e) => {
                self.toplevels.remove(&e.window);
                self.selected.remove(&e.window);
                return false;
            }
            // a new keymap (number of groups) or new controls: read again
            Event::XkbNewKeyboardNotify(_) | Event::XkbControlsNotify(_) => {
                self.controls = None;
                return false;
            }
            _ => return false,
        };
        if e.deviceid != self.pointer {
            return false;
        }
        // the root's own: the pointer went down into a top-level, or came
        // back up onto the background
        if e.event == self.root && u8::from(e.detail) == INFERIOR {
            self.on_root = enter;
        }
        self.pending.push(Crossing {
            enter,
            e: e.clone(),
            seq,
        });
        true
    }

    /// The XTest motion [`moving`](Self::moving) announced went out as
    /// request `seq` (and a request after it, so that what the X server does
    /// after the motion has a later number).
    pub fn moved_by(&mut self, seq: u64) {
        if self.sprite.is_none() {
            return;
        }
        if self.motions.len() == 16 {
            self.motions.pop_front();
        }
        self.motions.push_back(seq);
        if self.motion_due {
            if self.unsettled.len() == 16 {
                self.unsettled.pop_front();
            }
            self.unsettled.push_back(seq);
            self.motion_due = false;
        }
        // the raise's motion: its crossing is the raise's to check
        if let Some(r) = self.raises.back_mut()
            && r.open
        {
            r.open = false;
            r.until = seq;
        }
    }

    /// XTest is about to move the reverse pointer. Parked on the root, only
    /// the root's own crossings are withheld, and a motion from a top-level
    /// to a shown window has none, unless the bridge's raise of that window
    /// right before may have moved device 2's sprite into it. A motion that
    /// follows (mutter sends one with the enter's coordinates, maybe more
    /// before the same dispatch's click) does not settle it either: the mark
    /// lasts until the next `settled` (a click or wheel step's round trip) or
    /// until `batch` has worked that motion's crossing (`worked`).
    pub fn moving(&mut self) {
        let due = self.sprite.is_some()
            && !self.chain.is_empty()
            && (self.chain.len() > 1 || self.on_root || self.raising());
        self.moved |= due;
        self.motion_due = due;
    }

    /// Whether events of a motion may still be unread (see `settle`).
    pub fn unsettled(&self) -> bool {
        self.moved
    }

    /// Whether the motion [`moving`](Self::moving) just announced may
    /// withhold an event (its request number then matters: seatroute.rs
    /// makes it exact).
    pub fn motion_is_due(&self) -> bool {
        self.motion_due
    }

    /// Whether a selection or an event went out on the reverse connection
    /// since the last call.
    pub fn take_wrote(&self) -> bool {
        self.wrote.replace(false)
    }

    /// The caller read every event up to now (a round trip after the motion).
    pub fn settled(&mut self) {
        self.moved = false;
        self.motion_due = false;
    }

    /// The crossings of the motions up to `seq` are worked: none of them can
    /// withhold an event any more (a later motion's still can).
    fn worked(&mut self, seq: u64) {
        while self.unsettled.front().is_some_and(|&s| s <= seq) {
            self.unsettled.pop_front();
        }
        if self.unsettled.is_empty() && !self.motion_due {
            self.moved = false;
        }
    }

    /// Takes a new sprite state from the agent: the chain and its selections.
    pub fn refresh(&mut self, x: &RustConnection) {
        let Some(sprite) = self.sprite else {
            return;
        };
        self.end_raise();
        let (generation, state) = sprite.get();
        if self.generation == Some(generation) {
            return;
        }
        self.generation = Some(generation);
        let Some(st) = state else {
            self.set_chain(x, Vec::new(), Vec::new());
            return;
        };
        let paths = parents(x, st.window).and_then(|chain| {
            let path = if st.sprite == st.window {
                chain.clone()
            } else {
                parents(x, st.sprite)?
            };
            Ok((chain, path))
        });
        match paths {
            Ok((chain, path)) if chain.first() == Some(&self.root) => {
                self.set_chain(x, chain, path)
            }
            // gone already: its crossing has moved PointerWindows[2]
            _ => match sprite_path(x, self.root, CORE_POINTER) {
                Ok(path) => self.set_chain(x, path.clone(), path),
                Err(e) => {
                    crate::vlog!("-showwindows: can't find the core pointer's window: {e}");
                    self.set_chain(x, Vec::new(), Vec::new());
                }
            },
        }
        // (also when the agent parked it again before we looked: the
        // sprite's path is the chain the rule used until then)
        if st.time != 0 && self.seen_change != Some(st.time) {
            self.seen_change = Some(st.time);
            self.changed_at = Some(st.time);
        }
        self.inner = self.inner_now(x);
        self.select_inner(x, None);
        // the crossing the change came with, read before it
        if let Some(stray) = self.stray.take()
            && self
                .changed_at
                .is_some_and(|t| stray.first().is_some_and(|c| close(c.e.time, t)))
            && let Err(e) = self.batch(x, &stray)
        {
            crate::vlog!("-showwindows: core crossing: {e}");
        }
        let _ = x.flush();
    }

    fn set_chain(&mut self, x: &RustConnection, chain: Vec<Window>, path: Vec<Window>) {
        if chain != self.chain {
            match chain.as_slice() {
                [_] => crate::vlog!(
                    "-showwindows: the core pointer is parked on the root: the X server sends the desktop pointer's core crossings"
                ),
                _ => crate::vlog!(
                    "-showwindows: the core pointer's sprite is on {:#x}: the desktop pointer's core crossings there are the bridge's to send",
                    chain.last().copied().unwrap_or(x11rb::NONE)
                ),
            }
        }
        self.chain = chain;
        self.sprite_path = path;
        self.inner = None;
        let chain = self.chain.clone();
        self.oracle_select(&chain);
        let want: HashSet<Window> = self
            .chain
            .iter()
            .copied()
            .filter(|&w| w != self.root)
            .collect();
        for &w in self.selected.difference(&want) {
            if !self.toplevels.contains(&w) {
                self.select(x, w, false);
            }
        }
        for &w in want.difference(&self.selected) {
            if !self.toplevels.contains(&w) {
                self.select(x, w, true);
            }
        }
        self.selected = want;
    }

    /// The oracle selects the core crossings of `windows` (and the root's)
    /// and no others; in place before this returns (a round trip when it
    /// selects a new one), so before the next motion.
    fn oracle_select(&mut self, windows: &[Window]) {
        let Some(o) = self.oracle.as_ref() else {
            return;
        };
        let want: HashSet<Window> = windows
            .iter()
            .copied()
            .chain(std::iter::once(self.root))
            .collect();
        let mask = |m: EventMask| xproto::ChangeWindowAttributesAux::new().event_mask(m);
        for &w in self.oracle_on.difference(&want) {
            if let Ok(c) = o.change_window_attributes(w, &mask(EventMask::NO_EVENT)) {
                c.ignore_error();
            }
        }
        let mut new = false;
        for &w in want.difference(&self.oracle_on) {
            new = true;
            if let Ok(c) = o.change_window_attributes(
                w,
                &mask(EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW),
            ) {
                c.ignore_error();
            }
        }
        if new && let Err(e) = o.get_input_focus().map(|c| c.reply()) {
            crate::vlog!("-showwindows: core crossing oracle: {e}");
        }
        self.oracle_on = want;
    }

    /// Takes in the core crossings the oracle got. With `round_trip`, all of
    /// them up to now (the X server's events for whatever it did before).
    fn oracle_read(
        oracle: Option<&RustConnection>,
        delivered: &mut Vec<Delivered>,
        round_trip: bool,
    ) {
        let Some(o) = oracle else {
            return;
        };
        if round_trip && o.get_input_focus().map(|c| c.reply()).is_err() {
            return;
        }
        while let Ok(Some(ev)) = o.poll_for_event() {
            // (not the fixer's own: SendEvent's reach it too)
            if let Event::EnterNotify(e) | Event::LeaveNotify(e) = ev
                && e.response_type & 0x80 == 0
            {
                delivered.push(Delivered {
                    enter: e.response_type & 0x7f == xproto::ENTER_NOTIFY_EVENT,
                    window: e.event,
                    detail: u8::from(e.detail),
                    time: e.time,
                    root: (e.root_x, e.root_y),
                });
            }
        }
        // (what matched nothing within seconds never will)
        if let Some(last) = delivered.last().map(|d| d.time) {
            delivered.retain(|d| last.wrapping_sub(d.time) < 5_000);
        }
        let n = delivered.len();
        if n > 256 {
            delivered.drain(..n - 256);
        }
    }

    /// Whether the X server sent `c` with `detail` itself (the oracle got it).
    fn dix_sent(&mut self, c: &Crossing, detail: u8) -> bool {
        let at = self.delivered.iter().position(|d| {
            (d.enter, d.window, d.detail, d.time, d.root)
                == (
                    c.enter,
                    c.e.event,
                    detail,
                    c.e.time,
                    (fp(c.e.root_x), fp(c.e.root_y)),
                )
        });
        at.map(|i| self.delivered.remove(i)).is_some()
    }

    fn select(&self, x: &RustConnection, w: Window, on: bool) {
        self.wrote.set(true);
        let mask = if on {
            vec![xinput::XIEventMask::ENTER | xinput::XIEventMask::LEAVE]
        } else {
            Vec::new()
        };
        if let Ok(c) = x.xinput_xi_select_events(
            w,
            &[xinput::EventMask {
                deviceid: self.pointer,
                mask,
            }],
        ) {
            c.ignore_error();
        }
    }

    /// Keeps the selection on the inner child: its LeaveNotify comes in the
    /// same crossing as the virtual one of its parent, which names it.
    fn select_inner(&mut self, x: &RustConnection, before: Option<(Window, Window)>) {
        let old = before.map(|(_, c)| c);
        let new = self.inner.map(|(_, c)| c);
        if old == new {
            return;
        }
        if let Some(c) = old
            && !self.chain.contains(&c)
            && self.selected.remove(&c)
            && !self.toplevels.contains(&c)
        {
            self.select(x, c, false);
        }
        if let Some(c) = new
            && self.selected.insert(c)
            && !self.toplevels.contains(&c)
        {
            self.select(x, c, true);
        }
    }

    /// Where the reverse pointer is now on the chain (its sprite's path).
    fn inner_now(&self, x: &RustConnection) -> Option<(Window, Window)> {
        let cookies: Vec<_> = self
            .chain
            .iter()
            .map(|&w| x.xinput_xi_query_pointer(w, self.pointer).ok())
            .collect();
        let children: Vec<Window> = cookies
            .into_iter()
            .map(|c| {
                c.and_then(|c| c.reply().ok())
                    .map_or(x11rb::NONE, |r| r.child)
            })
            .collect();
        inner_of(&self.chain, &children)
    }

    /// Works the crossing events read so far.
    pub fn flush(&mut self, x: &RustConnection) {
        if self.pending.is_empty() {
            Self::oracle_read(self.oracle.as_ref(), &mut self.delivered, false);
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        #[cfg(test)]
        let sent = self.sent;
        let mut start = 0;
        for i in 1..=pending.len() {
            let split = i == pending.len() || {
                let (a, b) = (&pending[i - 1].e, &pending[i].e);
                (a.time, a.root_x, a.root_y, a.mode) != (b.time, b.root_x, b.root_y, b.mode)
            };
            if split {
                if let Err(e) = self.batch(x, &pending[start..i]) {
                    crate::vlog!("-showwindows: core crossing: {e}");
                }
                start = i;
            }
        }
        #[cfg(test)]
        if self.sent > sent
            && let Some(hook) = self.before_write.take()
        {
            hook();
        }
        let _ = x.flush();
    }

    /// One crossing: the events of one move of the reverse pointer.
    fn batch(&mut self, x: &RustConnection, batch: &[Crossing]) -> Result<(), ReplyError> {
        let Some(first) = batch.first().map(|c| &c.e) else {
            return Ok(());
        };
        let (px, py) = (fp(first.root_x), fp(first.root_y));
        let before = self.inner;
        let seq = batch.first().map_or(0, |c| c.seq);
        // the chain changed with this crossing (device 2's at the same time,
        // and the crossing is not one of our motions: it came with another
        // request, a map, a move): the rule used the sprite's new window, also
        // if the agent has parked it on the root again since
        let ours = self.motions.contains(&seq);
        let mut new_chain = !ours && self.changed_at.is_some_and(|t| close(first.time, t));
        // the crossing came with the bridge's raise of the window the desktop
        // pointer enters, or with that motion: device 2's path from before the
        // raise says whether the raise moved its sprite (no park can land in
        // between), whatever reached us first, the agent's report or the
        // crossing
        let raise = self.raise_of(seq);
        // The raise's crossings, and parked, one that is not one of our
        // motions (a map, a move: it may have moved device 2 too), are
        // checked against device 2 now: the agent's report may come after a
        // click
        let parked = self.chain.len() == 1;
        let check = raise.is_some() || (parked && !ours);
        let mut chain = if new_chain {
            self.sprite_path.clone()
        } else {
            self.chain.clone()
        };
        let on_chain = batch.iter().any(|c| chain.contains(&c.e.event));
        if !on_chain && !new_chain && !check {
            // only the inner child: the pointer left it for a sibling or for
            // its parent, which is where it is now
            if before.is_some_and(|(_, c)| batch.iter().any(|d| d.e.event == c)) {
                let children = self.children_cookies(x, &chain, px, py)?;
                let children = replies(children);
                self.inner = inner_of(&self.chain, &children);
                self.select_inner(x, before);
            }
            self.stray = Some(batch.to_vec());
            return Ok(());
        }
        if chain.is_empty() {
            return Ok(());
        }
        let mode = first.mode;
        let held = batch.iter().any(|c| buttons_down(&c.e));
        // all in one round trip: device 2's sprite (is the chain still S's?),
        // the reverse master's grab, the chain's children at the position, the
        // reverse keyboard's keys, its focus, and its controls when not known
        let path = raise.clone().unwrap_or_else(|| self.sprite_path.clone());
        let verify = Self::verify_cookies(x, &path)?;
        // A GrabPointer (the ClientPointer is the reverse master) dated in the
        // future: AlreadyGrabbed if a client holds it, else InvalidTime, and
        // nothing is grabbed either way (GrabDevice, dix/events.c). A grab's
        // own crossing (mode Grab) comes before that grab is in place.
        let probe = (mode == xinput::NotifyMode::NORMAL && !held)
            .then(|| {
                x.grab_pointer(
                    false,
                    self.root,
                    EventMask::NO_EVENT,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    first.time.wrapping_add(1 << 30),
                )
            })
            .transpose()?;
        let keys = x.query_keymap()?;
        let focus = x.get_input_focus()?;
        let controls = self
            .controls
            .is_none()
            .then(|| x.xkb_get_controls(self.keyboard).ok())
            .flatten();
        let mut children = self.children_cookies(x, &chain, px, py)?;
        x.flush()?;
        // meanwhile, what the X server sent the chain's windows (the
        // crossing's events are read: it is done)
        Self::oracle_read(self.oracle.as_ref(), &mut self.delivered, true);
        let mut inner = before.filter(|_| chain == self.chain);
        if self.controls.is_none() {
            self.controls = Some(Self::controls_of(controls));
        }
        if !Self::verified(verify, &path) {
            // device 2 crossed too (a window mapped under both pointers, or
            // raised by the bridge over it): the rule used its new window
            let now = sprite_path(x, self.root, CORE_POINTER)?;
            drop(children);
            if raise.is_some() && now == self.sprite_path && now != self.chain {
                // the agent's report of the raise's change is in already (and
                // maybe its park): the chain stays the agent's, the rule used
                // the new window for this crossing
                chain = now;
            } else {
                self.set_chain(x, now.clone(), now);
                chain = self.chain.clone();
            }
            self.changed_at = Some(first.time);
            new_chain = true;
            inner = None;
            children = self.children_cookies(x, &chain, px, py)?;
        } else if !on_chain && !new_chain {
            // device 2 is where it was (the raise did not move it): nothing
            // withheld here
            self.stray = Some(batch.to_vec());
            return Ok(());
        }
        let grabbed = match probe {
            Some(c) => match c.reply()?.status {
                GrabStatus::ALREADY_GRABBED => true,
                GrabStatus::SUCCESS => {
                    // (never: the time is in the future) give it straight back
                    x.ungrab_pointer(x11rb::CURRENT_TIME)?.ignore_error();
                    true
                }
                _ => false,
            },
            None => held,
        };
        let places: Vec<(Window, i16, i16)> = children
            .into_iter()
            .map(|c| {
                c.reply()
                    .map_or((x11rb::NONE, 0, 0), |r| (r.child, r.dst_x, r.dst_y))
            })
            .collect();
        let children: Vec<Window> = places.iter().map(|p| p.0).collect();
        let keys = keys.reply().ok().map(|r| r.keys);
        let focus = focus.reply().map_or(x11rb::NONE, |r| r.focus);
        let core_mode = u8::from(mode);
        if !grabbed && core_mode <= 2 {
            let mut events = batch.to_vec();
            if new_chain {
                let came_from = self.came_from(x, batch);
                events.extend(infer(&chain, batch, &places, came_from, focus));
            }
            for s in withheld(&chain, &events, &children, inner) {
                if self.dix_sent(&events[s.at], s.detail) {
                    // the agent parked device 2 on the root before the crossing
                    self.vetoed += 1;
                    if self.vetoed <= 4 || self.vetoed.is_multiple_of(500) {
                        crate::vlog!(
                            "-showwindows: the X server sent the desktop pointer's core crossing on {:#x} itself (the core pointer was parked first; {} so far)",
                            events[s.at].e.event,
                            self.vetoed
                        );
                    }
                    continue;
                }
                self.send(x, &events[s.at], &s, core_mode, keys.as_ref())?;
            }
        }
        if chain == self.chain {
            self.inner = inner_of(&chain, &children);
            self.select_inner(x, inner);
        }
        self.worked(seq);
        Ok(())
    }

    /// Where a crossing came from, from the highest LeaveNotify it has (the
    /// windows it left are those we hear of: the chain, the inner child, the
    /// top-levels): the window itself for detail Inferior (the pointer went
    /// down from it), else the window's ancestry (it came from outside those).
    fn came_from(&self, x: &RustConnection, batch: &[Crossing]) -> Option<CameFrom> {
        let left = batch.iter().rev().find(|c| !c.enter)?;
        match u8::from(left.e.detail) {
            INFERIOR => Some(CameFrom::Above(left.e.event)),
            NONLINEAR | NONLINEAR_VIRTUAL => parents(x, left.e.event).ok().map(CameFrom::Beside),
            _ => None,
        }
    }

    /// XIQueryPointer of device 2 on the last two windows of `path`.
    fn verify_cookies<'c>(
        x: &'c RustConnection,
        path: &[Window],
    ) -> Result<Vec<Cookie<'c, RustConnection, xinput::XIQueryPointerReply>>, ConnectionError> {
        let n = path.len();
        path[n.saturating_sub(2)..]
            .iter()
            .map(|&w| x.xinput_xi_query_pointer(w, CORE_POINTER))
            .collect()
    }

    /// Whether device 2's sprite is still on the window `path` ends in: the
    /// child of its parent on the sprite's way is that window, and it has
    /// none.
    fn verified(
        cookies: Vec<Cookie<'_, RustConnection, xinput::XIQueryPointerReply>>,
        path: &[Window],
    ) -> bool {
        let replies: Vec<_> = cookies.into_iter().map(|c| c.reply().ok()).collect();
        let n = path.len();
        match (n, replies.as_slice()) {
            (1, [Some(at)]) => at.child == x11rb::NONE,
            (_, [Some(parent), Some(at)]) => parent.child == path[n - 1] && at.child == x11rb::NONE,
            _ => false,
        }
    }

    fn children_cookies<'c>(
        &self,
        x: &'c RustConnection,
        chain: &[Window],
        px: i16,
        py: i16,
    ) -> Result<Vec<Cookie<'c, RustConnection, xproto::TranslateCoordinatesReply>>, ConnectionError>
    {
        chain
            .iter()
            .map(|&w| x.translate_coordinates(self.root, w, px, py))
            .collect()
    }

    fn send(
        &mut self,
        x: &RustConnection,
        c: &Crossing,
        s: &Send,
        mode: u8,
        keys: Option<&[u8; 32]>,
    ) -> Result<(), ConnectionError> {
        let e = &c.e;
        let ev = EnterNotifyEvent {
            response_type: if c.enter {
                xproto::ENTER_NOTIFY_EVENT
            } else {
                xproto::LEAVE_NOTIFY_EVENT
            },
            detail: s.detail.into(),
            sequence: 0,
            time: e.time,
            root: e.root,
            event: e.event,
            child: s.child,
            root_x: fp(e.root_x),
            root_y: fp(e.root_y),
            event_x: fp(e.event_x),
            event_y: fp(e.event_y),
            state: core_state(e, &self.controls.unwrap_or_default()).into(),
            mode: mode.into(),
            same_screen_focus: u8::from(e.focus) | (u8::from(e.same_screen) << 1),
        };
        let mask = if c.enter {
            EventMask::ENTER_WINDOW
        } else {
            EventMask::LEAVE_WINDOW
        };
        x.send_event(false, e.event, mask, ev)?.ignore_error();
        if s.keymap
            && let Some(keys) = keys
        {
            let mut map = [0u8; 31];
            map.copy_from_slice(&keys[1..32]);
            let ke = KeymapNotifyEvent {
                response_type: xproto::KEYMAP_NOTIFY_EVENT,
                keys: map,
            };
            x.send_event(false, e.event, EventMask::KEYMAP_STATE, ke)?
                .ignore_error();
        }
        self.sent += 1;
        self.wrote.set(true);
        if self.sent <= 4 || self.sent.is_multiple_of(500) {
            crate::vlog!(
                "-showwindows: sent the core {} detail {} on {:#x} the X server withheld from the desktop pointer (it is under the core pointer's sprite; {} so far)",
                if c.enter {
                    "EnterNotify"
                } else {
                    "LeaveNotify"
                },
                s.detail,
                e.event,
                self.sent
            );
        }
        Ok(())
    }
}

/// Two X times of one request's crossings (the X server may read its clock
/// between devices).
fn close(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) <= 1 || b.wrapping_sub(a) <= 1
}

/// Where a crossing came from, for the windows it entered that no selection
/// reported (`infer`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum CameFrom {
    /// From this window down into a descendant (it got LeaveNotify detail
    /// Inferior): the windows below it on the way got Virtual, the last one
    /// Ancestor.
    Above(Window),
    /// From a window outside the new one's line (these are the root down to
    /// the highest one it left): NonlinearVirtual and Nonlinear.
    Beside(Vec<Window>),
}

/// The EnterNotify events a one-master server sent on the chain's windows
/// that the crossing `batch` does not have (they had no selection yet: the
/// chain changed with it), from where it came from and what each chain window
/// has at its position (`places[i]`: `chain[i]`'s child there, and the
/// position relative to it). `focus` is the reverse keyboard's focus.
fn infer(
    chain: &[Window],
    batch: &[Crossing],
    places: &[(Window, i16, i16)],
    came_from: Option<CameFrom>,
    focus: Window,
) -> Vec<Crossing> {
    let (Some(came_from), Some(first)) = (came_from, batch.first()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in 1..chain.len() {
        // the pointer is in chain[i] (its parent's child there)
        if places.get(i - 1).map(|p| p.0) != Some(chain[i]) {
            break;
        }
        let w = chain[i];
        let entered = match &came_from {
            Above(a) => chain[..i].contains(a),
            Beside(path) => !path.contains(&w),
        };
        if !entered || batch.iter().any(|c| c.e.event == w) {
            continue;
        }
        let (child, ex, ey) = places.get(i).copied().unwrap_or((x11rb::NONE, 0, 0));
        let here = child == x11rb::NONE;
        let detail = match (&came_from, here) {
            (Above(_), true) => ANCESTOR,
            (Above(_), false) => VIRTUAL,
            (Beside(_), true) => NONLINEAR,
            (Beside(_), false) => NONLINEAR_VIRTUAL,
        };
        let mut e = first.e.clone();
        e.event_type = 7;
        e.event = w;
        e.child = child;
        e.detail = detail.into();
        e.event_x = i32::from(ex) << 16;
        e.event_y = i32::from(ey) << 16;
        // EnterLeaveEvent's: the focus is the window, an ancestor, or PointerRoot
        e.focus = focus == w || focus == 1 || chain[..i].contains(&focus);
        out.push(Crossing {
            enter: true,
            e,
            seq: first.seq,
        });
    }
    out
}
use CameFrom::{Above, Beside};

/// The deepest window of `chain` a position is in and its child there off the
/// chain, from each chain window's child at that position (`children[i]`, None
/// when it has none there). The root's is no one's: it never gets a virtual
/// event.
fn inner_of(chain: &[Window], children: &[Window]) -> Option<(Window, Window)> {
    let mut d = 0;
    while d + 1 < chain.len() && children.get(d) == Some(&chain[d + 1]) {
        d += 1;
    }
    let c = *children.get(d)?;
    (d > 0 && c != x11rb::NONE).then_some((chain[d], c))
}

/// The events of one crossing (`batch`, the reverse master's XI2 ones, in the
/// X server's order) the rule withheld on `chain` (the root down to S),
/// unless the pointer is grabbed. `children[i]` is `chain[i]`'s child at the
/// crossing's position; `inner` where the pointer was before it.
fn withheld(
    chain: &[Window],
    batch: &[Crossing],
    children: &[Window],
    inner: Option<(Window, Window)>,
) -> Vec<Send> {
    let mut out = Vec::new();
    let has = |enter: bool, w: Window| batch.iter().any(|d| d.enter == enter && d.e.event == w);
    for (at, c) in batch.iter().enumerate() {
        let Some(i) = chain.iter().position(|&w| w == c.e.event) else {
            continue;
        };
        let detail = u8::from(c.e.detail);
        if detail > NONLINEAR_VIRTUAL {
            continue;
        }
        let dix = dix_detail(detail, i + 1 == chain.len(), false);
        if dix == Some(detail) {
            continue;
        }
        let child = if !matches!(detail, VIRTUAL | NONLINEAR_VIRTUAL) {
            x11rb::NONE
        } else {
            // the next window of the pointer's way: the chain's own next one
            // when the crossing passes it too, else the child at the position
            // (entering) or where the pointer was (leaving)
            let next = chain.get(i + 1).copied().filter(|&n| has(c.enter, n));
            let off = if c.enter {
                children.get(i).copied().filter(|&w| w != x11rb::NONE)
            } else {
                inner.filter(|&(d, _)| d == chain[i]).map(|(_, w)| w)
            };
            match next.or(off) {
                Some(w) => w,
                None => {
                    crate::vlog!(
                        "-showwindows: don't know the child of {:#x} for its virtual crossing: not sent",
                        chain[i]
                    );
                    continue;
                }
            }
        };
        out.push(Send {
            at,
            detail,
            child,
            keymap: c.enter && dix.is_none(),
        });
    }
    out
}

/// A port of the core half of `dix/enterleave.c` (xserver ad26c26) over a
/// window tree given by each window's parent: the core crossing events one
/// master pointer moving from `a` to `b` sends, with the other masters'
/// `PointerWindows` entries `others` (the moving device's own is cleared
/// first, `LeaveWindow`) and the moving device grabbed or not. With no
/// others it is the one-master server's (and XI2's) sequence.
#[cfg(test)]
pub mod mirror {
    use std::collections::HashMap;

    use super::{ANCESTOR, INFERIOR, NONLINEAR, NONLINEAR_VIRTUAL, VIRTUAL};

    /// (enter, window, detail, child)
    pub type Core = (bool, u32, u8, u32);

    pub struct Tree {
        pub parent: HashMap<u32, u32>,
    }

    impl Tree {
        /// `IsParent(a, b)`: `a` is a strict ancestor of `b`.
        fn is_parent(&self, a: u32, b: u32) -> bool {
            let mut w = b;
            while let Some(&p) = self.parent.get(&w) {
                if p == a {
                    return true;
                }
                w = p;
            }
            false
        }

        fn parent(&self, w: u32) -> Option<u32> {
            self.parent.get(&w).copied()
        }

        fn common_ancestor(&self, a: u32, b: u32) -> Option<u32> {
            let mut w = self.parent(b);
            while let Some(p) = w {
                if self.is_parent(p, a) {
                    return Some(p);
                }
                w = self.parent(p);
            }
            None
        }
    }

    struct Ctx<'a> {
        tree: &'a Tree,
        others: &'a [u32],
        grabbed: bool,
        out: Vec<Core>,
    }

    impl Ctx<'_> {
        fn has_pointer(&self, w: u32) -> bool {
            !self.grabbed && self.others.contains(&w)
        }

        fn first_pointer_child(&self, w: u32) -> bool {
            self.others.iter().any(|&o| self.tree.is_parent(w, o))
        }

        fn event(&mut self, enter: bool, detail: u8, w: u32, child: u32) {
            self.out.push((enter, w, detail, child));
        }

        fn enter_notifies(&mut self, ancestor: u32, child: u32, detail: u8) {
            let Some(parent) = self.tree.parent(child) else {
                return;
            };
            if ancestor == parent {
                return;
            }
            self.enter_notifies(ancestor, parent, detail);
            if !self.has_pointer(parent) && !self.first_pointer_child(parent) {
                self.event(true, detail, parent, child);
            }
        }

        fn leave_notifies(&mut self, mut child: u32, ancestor: u32, detail: u8) {
            if ancestor == child {
                return;
            }
            let mut w = self.tree.parent(child);
            while let Some(win) = w {
                if win == ancestor {
                    break;
                }
                if self.has_pointer(win) || self.first_pointer_child(win) {
                    return;
                }
                self.event(false, detail, win, child);
                child = win;
                w = self.tree.parent(win);
            }
        }

        fn enter_leave_non_linear(&mut self, a: u32, b: u32) {
            let Some(x) = self.tree.common_ancestor(a, b) else {
                return;
            };
            if !self.has_pointer(a) {
                let d = if self.first_pointer_child(a) {
                    INFERIOR
                } else {
                    NONLINEAR
                };
                self.event(false, d, a, 0);
            }
            self.leave_notifies(a, x, NONLINEAR_VIRTUAL);
            self.enter_notifies(x, b, NONLINEAR_VIRTUAL);
            if !self.has_pointer(b) {
                let d = if self.first_pointer_child(b) {
                    INFERIOR
                } else {
                    NONLINEAR
                };
                self.event(true, d, b, 0);
            }
        }

        fn enter_leave_to_ancestor(&mut self, a: u32, b: u32) {
            if !self.has_pointer(a) {
                let d = if self.first_pointer_child(a) {
                    INFERIOR
                } else {
                    ANCESTOR
                };
                self.event(false, d, a, 0);
            }
            self.leave_notifies(a, b, VIRTUAL);
            if !self.has_pointer(b) {
                self.event(true, INFERIOR, b, 0);
            }
        }

        fn enter_leave_to_descendant(&mut self, a: u32, b: u32) {
            if !self.has_pointer(a) {
                self.event(false, INFERIOR, a, 0);
            }
            self.enter_notifies(a, b, VIRTUAL);
            if !self.has_pointer(b) {
                let d = if self.first_pointer_child(b) {
                    INFERIOR
                } else {
                    ANCESTOR
                };
                self.event(true, d, b, 0);
            }
        }
    }

    /// `CoreEnterLeaveEvents(dev, a, b)`.
    pub fn core_events(tree: &Tree, others: &[u32], grabbed: bool, a: u32, b: u32) -> Vec<Core> {
        let mut c = Ctx {
            tree,
            others,
            grabbed,
            out: Vec::new(),
        };
        if a == b {
            return c.out;
        }
        if tree.is_parent(a, b) {
            c.enter_leave_to_descendant(a, b);
        } else if tree.is_parent(b, a) {
            c.enter_leave_to_ancestor(a, b);
        } else {
            c.enter_leave_non_linear(a, b);
        }
        c.out
    }
}

#[cfg(test)]
mod tests {
    use super::mirror::{Core, Tree, core_events};
    use super::{Crossing, Send, dix_detail, inner_of, withheld};
    use std::collections::HashMap;
    use x11rb::protocol::xinput;

    /// root 1; top-levels 2, 3; 2's children 4, 5; 4's child 6, 5's child 7;
    /// 3's child 8.
    fn tree() -> Tree {
        Tree {
            parent: HashMap::from([(2, 1), (3, 1), (4, 2), (5, 2), (6, 4), (7, 5), (8, 3)]),
        }
    }

    fn chain_of(t: &Tree, mut w: u32) -> Vec<u32> {
        let mut c = vec![w];
        while let Some(&p) = t.parent.get(&w) {
            c.push(p);
            w = p;
        }
        c.reverse();
        c
    }

    fn event(enter: bool, w: u32, detail: u8) -> Crossing {
        Crossing {
            enter,
            e: xinput::EnterEvent {
                response_type: 35,
                extension: 0,
                sequence: 0,
                length: 0,
                event_type: if enter { 7 } else { 8 },
                deviceid: 9,
                time: 1,
                sourceid: 9,
                mode: xinput::NotifyMode::NORMAL,
                detail: detail.into(),
                root: 1,
                event: w,
                child: 0,
                root_x: 0,
                root_y: 0,
                event_x: 0,
                event_y: 0,
                same_screen: true,
                focus: false,
                mods: xinput::ModifierInfo {
                    base: 0,
                    latched: 0,
                    locked: 0,
                    effective: 0,
                },
                group: xinput::GroupInfo {
                    base: 0,
                    latched: 0,
                    locked: 0,
                    effective: 0,
                },
                buttons: Vec::new(),
            },
            seq: 0,
        }
    }

    /// Every move between any two windows, with device 2 on any window: what
    /// the fixer sends plus what dix sends is what a one-master server sends,
    /// except that dix's changed events (Inferior on an ancestor of S) stay,
    /// and `dix_detail` predicts dix's events from the one-master ones.
    #[test]
    fn the_rule_as_dix_detail_has_it_is_enterleave_cs() {
        let t = tree();
        let all = [1u32, 2, 3, 4, 5, 6, 7, 8];
        for &s in &all {
            let chain = chain_of(&t, s);
            for grabbed in [false, true] {
                for &a in &all {
                    for &b in &all {
                        let classic = core_events(&t, &[], false, a, b);
                        let dix = core_events(&t, &[s], grabbed, a, b);
                        // dix_detail, event by event, on the one-master sequence
                        let predicted: Vec<Core> = classic
                            .iter()
                            .filter_map(|&(enter, w, detail, child)| {
                                if !chain.contains(&w) {
                                    return Some((enter, w, detail, child));
                                }
                                dix_detail(detail, w == s, grabbed).map(|d| (enter, w, d, child))
                            })
                            .collect();
                        assert_eq!(
                            predicted, dix,
                            "move {a} -> {b}, device 2 on {s}, grabbed {grabbed}"
                        );
                    }
                }
            }
        }
    }

    /// The fixer's choice on a crossing's XI2 events (the one-master ones):
    /// the withheld and changed ones on the chain, each with the child the
    /// one-master event has.
    #[test]
    fn withheld_events_are_the_one_master_ones_dix_did_not_send() {
        let t = tree();
        let all = [1u32, 2, 3, 4, 5, 6, 7, 8];
        for &s in &all {
            let chain = chain_of(&t, s);
            for &a in &all {
                for &b in &all {
                    let classic = core_events(&t, &[], false, a, b);
                    let dix = core_events(&t, &[s], false, a, b);
                    let batch: Vec<Crossing> = classic
                        .iter()
                        .map(|&(enter, w, d, _)| event(enter, w, d))
                        .collect();
                    // each chain window's child toward b (the pointer's new place)
                    let children: Vec<u32> = chain
                        .iter()
                        .map(|&w| {
                            chain_of(&t, b)
                                .windows(2)
                                .find(|p| p[0] == w)
                                .map_or(0, |p| p[1])
                        })
                        .collect();
                    // where the pointer was: the chain window above a and its child toward a
                    let a_children: Vec<u32> = chain
                        .iter()
                        .map(|&w| {
                            chain_of(&t, a)
                                .windows(2)
                                .find(|p| p[0] == w)
                                .map_or(0, |p| p[1])
                        })
                        .collect();
                    let inner = inner_of(&chain, &a_children);
                    let sends: Vec<Send> = withheld(&chain, &batch, &children, inner);
                    let sent: Vec<Core> = sends
                        .iter()
                        .map(|s| (batch[s.at].enter, batch[s.at].e.event, s.detail, s.child))
                        .collect();
                    let missing: Vec<Core> = classic
                        .iter()
                        .copied()
                        .filter(|c| !dix.contains(c))
                        .collect();
                    assert_eq!(sent, missing, "move {a} -> {b}, device 2 on {s}");
                    for s in &sends {
                        let c = &batch[s.at];
                        let dix_sent_one = dix
                            .iter()
                            .any(|&(enter, w, _, _)| enter == c.enter && w == c.e.event);
                        assert_eq!(s.keymap, c.enter && !dix_sent_one);
                    }
                }
            }
        }
    }

    #[test]
    fn inner_is_the_chains_deepest_window_and_its_child_off_it() {
        // chain 1 2 4 6; the pointer in 5 (2's child off the chain)
        assert_eq!(inner_of(&[1, 2, 4, 6], &[2, 5, 0, 0]), Some((2, 5)));
        // in 6 itself
        assert_eq!(inner_of(&[1, 2, 4, 6], &[2, 4, 6, 0]), None);
        // in another top-level: the root's child is no one's
        assert_eq!(inner_of(&[1, 2, 4, 6], &[3, 0, 0, 0]), None);
        // in 4 itself
        assert_eq!(inner_of(&[1, 2, 4, 6], &[2, 4, 0, 0]), None);
    }

    #[test]
    fn core_state_has_the_modifiers_group_and_buttons() {
        use super::Controls;
        // as the X server sends it: base, latched and locked filled, the
        // effective ones 0 (DeviceEnterLeaveEvent callocs the event)
        let mut e = event(true, 2, 3).e;
        e.mods.base = 0x01; // Shift held
        e.mods.latched = 0x04; // Control latched
        e.mods.locked = 0x10; // Num Lock (Mod2)
        e.group.locked = 1;
        e.buttons = vec![0b10];
        let two = Controls {
            num_groups: 2,
            ..Controls::default()
        };
        assert_eq!(
            super::core_state(&e, &two),
            0x01 | 0x04 | 0x10 | (1 << 13) | (1 << 8)
        );
        // a group sum past the keymap's groups (locked 1 + latched 1 of 2) is
        // wrapped into them (WrapIntoRange), as XkbComputeDerivedState does
        e.group.latched = 1;
        assert_eq!(super::core_state(&e, &two), 0x01 | 0x04 | 0x10 | (1 << 8));
        // three groups: in range
        let three = Controls {
            num_groups: 3,
            ..two
        };
        assert_eq!(
            super::core_state(&e, &three),
            0x01 | 0x04 | 0x10 | (2 << 13) | (1 << 8)
        );
        // clamped, and redirected to group 1 (index 0x10 >> 4)
        let clamp = Controls {
            groups_wrap: 0x40,
            ..two
        };
        assert_eq!(super::core_state(&e, &clamp) >> 13, 1);
        let redirect = Controls {
            groups_wrap: 0x80 | 0x10,
            ..two
        };
        e.group.latched = 2;
        assert_eq!(super::core_state(&e, &redirect) >> 13, 1);
        // a negative base group (a SetGroup action of -1: 0xff) with one locked:
        // 0 of 2, in range
        e.group.latched = 0;
        e.group.base = 0xff;
        assert_eq!(super::core_state(&e, &two) >> 13, 0);
        // and alone, -1 wrapped into 2 groups: 1
        e.group.locked = 0;
        assert_eq!(super::core_state(&e, &two) >> 13, 1);
        // internal and ignore-lock modifiers (none on the engines): Mod2 an
        // ignore-lock one is dropped while locked, Control internal is dropped
        let masked = Controls {
            internal: 0x04,
            ignore_lock: 0x10,
            ..two
        };
        assert_eq!(super::core_state(&e, &masked) & 0xff, 0x01);
        // the effective fields are not read
        e.mods.effective = 0xff;
        e.group.effective = 3;
        assert_eq!(super::core_state(&e, &masked) & 0xff, 0x01);
    }
}

/// On a real X server (`TestXvfb`, skipped where there is none): the agent's
/// grab of the core pointer (`Agent::setup_reverse`) and its sprite tracking,
/// the reverse thread's fixer on a connection whose ClientPointer is the
/// reverse master, and a client's windows. The reverse master moves with
/// XTest, as the reverse thread moves it, and each window's core crossings
/// must be what a one-master server sends: the reverse master's XI2 ones on
/// the same windows (XI2 has no multi-pointer rule), as the client gets them.
#[cfg(test)]
mod server_tests {
    use super::super::Agent;
    use super::super::tests::TestXvfb;
    use super::{
        ANCESTOR, Fixer, INFERIOR, NONLINEAR, NONLINEAR_VIRTUAL, Park, Sprite, sprite_crossing,
        sprite_path,
    };
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xinput::{self, ConnectionExt as _};
    use x11rb::protocol::xkb::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{
        self, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EnterNotifyEvent,
        EventMask, Window, WindowClass,
    };
    use x11rb::protocol::xtest;
    use x11rb::rust_connection::RustConnection;

    const MOTION_NOTIFY: u8 = 6;

    /// One core or XI2 crossing as the client got it: (enter, window,
    /// detail, mode, child, root x, root y, event x, event y, focus,
    /// same_screen), and whether it was sent (send_event).
    type Seen = (Fields, bool);

    /// (enter, window, detail, mode, child, root x, root y, event x, event y,
    /// focus, same_screen)
    type Fields = (bool, Window, u8, u8, Window, i16, i16, i16, i16, bool, bool);

    struct Bed {
        _xvfb: TestXvfb,
        agent: RustConnection,
        rev: RustConnection,
        client: RustConnection,
        root: Window,
        kfocus: Window,
        pointer: u16,
        /// The reverse master keyboard.
        keyboard: u16,
        sprite: &'static Sprite,
        fixer: Fixer,
        /// The agent's park (None: an agent that does not park device 2 again:
        /// the moment until it does).
        park: Option<Park>,
    }

    fn round_trip(c: &RustConnection) {
        c.get_input_focus().unwrap().reply().unwrap();
    }

    impl Bed {
        /// The agent as it runs: it parks device 2 on the root again at every
        /// change of its sprite window.
        fn new() -> Option<Bed> {
            Self::with(true)
        }

        /// An agent that does not park device 2 again (the fixer's case: the
        /// moment between a change of device 2's sprite window and the park).
        fn unparked() -> Option<Bed> {
            Self::with(false)
        }

        fn with(parks: bool) -> Option<Bed> {
            let xvfb = TestXvfb::start()?;
            let agent = xvfb.connect();
            agent
                .xinput_xi_query_version(2, 2)
                .unwrap()
                .reply()
                .unwrap();
            let root = agent.setup().roots[0].root;
            let (devs, kfocus) = Agent::setup_reverse(&agent, root).unwrap();
            let sprite: &'static Sprite = Box::leak(Box::new(Sprite::new()));
            let at = *sprite_path(&agent, root, 2).unwrap().last().unwrap();
            sprite.grabbed(root, at);
            let park = parks.then(|| Park::new(&agent, root, kfocus, Agent::core_grab_mask()));
            // the reverse thread's connection: XTest on the reverse master, and
            // its crossings of the root selected (new_state)
            let rev = xvfb.connect();
            rev.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
            rev.xkb_use_extension(1, 0).unwrap().reply().unwrap();
            rev.xinput_xi_set_client_pointer(x11rb::NONE, devs.pointer)
                .unwrap()
                .check()
                .unwrap();
            rev.xinput_xi_select_events(
                root,
                &[xinput::EventMask {
                    deviceid: devs.pointer,
                    mask: vec![xinput::XIEventMask::ENTER | xinput::XIEventMask::LEAVE],
                }],
            )
            .unwrap()
            .check()
            .unwrap();
            // the reverse pointer starts at the screen centre too: off to a corner
            rev.xinput_xi_warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 0, 0, devs.pointer)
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
            let client = xvfb.connect();
            client
                .xinput_xi_query_version(2, 2)
                .unwrap()
                .reply()
                .unwrap();
            let mut fixer = Fixer::new(
                sprite,
                devs.pointer,
                devs.keyboard,
                root,
                Some(xvfb.connect()),
            );
            fixer.start(&rev);
            Some(Bed {
                _xvfb: xvfb,
                agent,
                rev,
                client,
                root,
                kfocus,
                pointer: devs.pointer,
                keyboard: devs.keyboard,
                sprite,
                fixer,
                park,
            })
        }

        /// Device 2's position, from a connection that maps nothing.
        fn core_pointer(&self) -> (i16, i16) {
            let p = self
                .agent
                .query_pointer(self.root)
                .unwrap()
                .reply()
                .unwrap();
            (p.root_x, p.root_y)
        }

        /// A client window selecting core and the reverse master's XI2 crossings.
        fn window(&self, parent: Window, x: i16, y: i16, w: u16, h: u16) -> Window {
            let c = &self.client;
            let id = c.generate_id().unwrap();
            c.create_window(
                0,
                id,
                parent,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .event_mask(EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW),
            )
            .unwrap();
            c.xinput_xi_select_events(
                id,
                &[xinput::EventMask {
                    deviceid: self.pointer,
                    mask: vec![xinput::XIEventMask::ENTER | xinput::XIEventMask::LEAVE],
                }],
            )
            .unwrap();
            c.map_window(id).unwrap().check().unwrap();
            id
        }

        /// The agent's loop (its grab's events) and the reverse thread's, once.
        fn pump(&mut self) {
            self.agent_turn();
            self.fixer.refresh(&self.rev);
            self.reverse_turn();
        }

        /// The agent's loop: its grab's events, then the park when due.
        fn agent_turn(&mut self) {
            round_trip(&self.agent);
            self.agent_events();
            if let Some(p) = self.park.as_mut() {
                p.run(&self.agent);
                round_trip(&self.agent);
                self.agent_events();
            }
        }

        fn agent_events(&mut self) {
            while let Some(ev) = self.agent.poll_for_event().unwrap() {
                match self.park.as_mut() {
                    Some(p) => {
                        p.event(self.sprite, &ev);
                    }
                    None => {
                        if let Some(c) = sprite_crossing(&ev) {
                            self.sprite.crossed(c);
                        }
                    }
                }
            }
        }

        fn reverse_turn(&mut self) {
            round_trip(&self.rev);
            while let Some((ev, seq)) = self.rev.poll_for_event_with_sequence().unwrap() {
                self.fixer.event(&self.rev, &ev, seq);
            }
            self.fixer.flush(&self.rev);
            round_trip(&self.rev);
        }

        /// The reverse pointer to (x, y), as the reverse thread moves it.
        fn move_to(&mut self, x: i16, y: i16) {
            self.pump();
            self.motion(x, y);
            self.pump();
        }

        /// The XTest motion, as the reverse thread sends it (`fake_motion`).
        fn motion(&mut self, x: i16, y: i16) {
            self.fixer.moving();
            let c = xtest::fake_input(&self.rev, MOTION_NOTIFY, 0, 0, self.root, x, y, 0).unwrap();
            self.fixer.moved_by(c.sequence_number());
            c.check().unwrap();
            self.rev.no_operation().unwrap().check().unwrap();
        }

        /// What the client got: core crossings and the reverse master's XI2 ones.
        fn seen(&self) -> (Vec<Seen>, Vec<Seen>) {
            round_trip(&self.client);
            let (mut core, mut xi2) = (Vec::new(), Vec::new());
            while let Some(ev) = self.client.poll_for_event().unwrap() {
                let sent = ev.sent_event();
                match ev {
                    Event::EnterNotify(e) | Event::LeaveNotify(e) => core.push((
                        (
                            e.response_type & 0x7f == 7,
                            e.event,
                            u8::from(e.detail),
                            u8::from(e.mode),
                            e.child,
                            e.root_x,
                            e.root_y,
                            e.event_x,
                            e.event_y,
                            e.same_screen_focus & 1 != 0,
                            e.same_screen_focus & 2 != 0,
                        ),
                        sent,
                    )),
                    Event::XinputEnter(e) | Event::XinputLeave(e) if e.deviceid == self.pointer => {
                        xi2.push((
                            (
                                e.event_type == 7,
                                e.event,
                                u8::from(e.detail),
                                u8::from(e.mode),
                                e.child,
                                (e.root_x >> 16) as i16,
                                (e.root_y >> 16) as i16,
                                (e.event_x >> 16) as i16,
                                (e.event_y >> 16) as i16,
                                e.focus,
                                e.same_screen,
                            ),
                            false,
                        ))
                    }
                    _ => {}
                }
            }
            (core, xi2)
        }
    }

    fn of(events: &[Seen], w: Window) -> Vec<Seen> {
        events.iter().copied().filter(|e| e.0.1 == w).collect()
    }

    fn kinds(events: &[Seen]) -> Vec<(bool, u8, Window, bool)> {
        events.iter().map(|e| (e.0.0, e.0.2, e.0.4, e.1)).collect()
    }

    /// The ordered core crossings on `windows`: (enter, window, detail,
    /// child, sent).
    fn order(events: &[Seen], windows: &[Window]) -> Vec<(bool, Window, u8, Window, bool)> {
        events
            .iter()
            .filter(|e| windows.contains(&e.0.1))
            .map(|e| (e.0.0, e.0.1, e.0.2, e.0.4, e.1))
            .collect()
    }

    fn strip(v: &[Seen]) -> Vec<Fields> {
        v.iter().map(|e| e.0).collect()
    }

    /// W at device 2's position gets exactly one core EnterNotify and, on the
    /// way out, one LeaveNotify, from the root and from another window, and
    /// they are the X server's own (the agent parks device 2 on the root):
    /// the reverse master's XI2 ones, detail for detail; a window clear of
    /// device 2 (Q) gets its own as ever. The fixer sends only the root's own
    /// (the reverse pointer on the root's background: the rule withholds them
    /// while `PointerWindows[2]` is the root), which no client here selects.
    #[test]
    fn the_window_under_the_core_pointer_gets_the_reverse_pointers_core_crossings() {
        let Some(mut bed) = Bed::new() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 100, cy - 100, 200, 200);
        let q = bed.window(root, 10, 10, 100, 100);
        let o = bed.window(root, 10, 300, 100, 100);
        bed.pump();
        assert_eq!(bed.fixer.chain, vec![root], "device 2 parked on the root");
        bed.seen();
        // from the root (detail Ancestor) into W and back out
        bed.move_to(cx - 150, cy - 150);
        bed.seen();
        bed.move_to(cx, cy);
        bed.move_to(cx - 150, cy - 150);
        let (core, xi2) = bed.seen();
        let (core_w, xi2_w) = (of(&core, w), of(&xi2, w));
        assert_eq!(
            kinds(&core_w),
            vec![(true, ANCESTOR, 0, false), (false, ANCESTOR, 0, false)],
            "W's core crossings from and to the root: {core_w:?}"
        );
        assert_eq!(
            strip(&core_w),
            strip(&xi2_w),
            "W's core crossings are the XI2 ones"
        );
        assert_eq!(
            (core_w[0].0.5, core_w[0].0.6),
            (cx, cy),
            "the pointer's position"
        );
        // the root's own two (Inferior), withheld while device 2 is parked there
        assert_eq!(
            bed.fixer.sent(),
            2,
            "the root's LeaveNotify and EnterNotify"
        );
        // from O (Nonlinear) into W, out to O, then Q, then O
        bed.move_to(60, 350);
        bed.seen();
        // (and the root's LeaveNotify on the way into O)
        assert_eq!(bed.fixer.sent(), 3);
        bed.move_to(cx, cy);
        bed.move_to(60, 350);
        bed.move_to(60, 60);
        bed.move_to(60, 350);
        let (core, xi2) = bed.seen();
        let core_w = of(&core, w);
        assert_eq!(
            kinds(&core_w),
            vec![(true, NONLINEAR, 0, false), (false, NONLINEAR, 0, false)],
            "W's core crossings from and to another window: {core_w:?}"
        );
        assert_eq!(strip(&core_w), strip(&of(&xi2, w)));
        let core_q = of(&core, q);
        assert_eq!(
            kinds(&core_q),
            vec![(true, NONLINEAR, 0, false), (false, NONLINEAR, 0, false)],
            "Q's own, once each: {core_q:?}"
        );
        assert_eq!(strip(&core_q), strip(&of(&xi2, q)));
        assert_eq!(strip(&of(&core, o)), strip(&of(&xi2, o)), "O's own");
        assert_eq!(bed.fixer.sent(), 3, "nothing more sent");
    }

    /// The moment before the agent parks device 2 (an agent that does not):
    /// the rule withholds W's crossings, and the fixer sends them, each
    /// exactly once, as the reverse master's XI2 ones are.
    #[test]
    fn before_the_park_the_fixer_sends_the_withheld_crossings() {
        let Some(mut bed) = Bed::unparked() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 100, cy - 100, 200, 200);
        let q = bed.window(root, 10, 10, 100, 100);
        let o = bed.window(root, 10, 300, 100, 100);
        bed.pump();
        assert_eq!(bed.fixer.chain, vec![root, w], "device 2's sprite window");
        bed.seen();
        bed.move_to(cx - 150, cy - 150);
        bed.seen();
        bed.move_to(cx, cy);
        bed.move_to(cx - 150, cy - 150);
        let (core, xi2) = bed.seen();
        let (core_w, xi2_w) = (of(&core, w), of(&xi2, w));
        assert_eq!(
            kinds(&core_w),
            vec![(true, ANCESTOR, 0, true), (false, ANCESTOR, 0, true)],
            "W's core crossings from and to the root: {core_w:?}"
        );
        assert_eq!(
            strip(&core_w),
            strip(&xi2_w),
            "W's core crossings are the XI2 ones"
        );
        assert_eq!(
            (core_w[0].0.5, core_w[0].0.6),
            (cx, cy),
            "the pointer's position"
        );
        bed.move_to(60, 350);
        bed.seen();
        bed.move_to(cx, cy);
        bed.move_to(60, 350);
        bed.move_to(60, 60);
        bed.move_to(60, 350);
        let (core, xi2) = bed.seen();
        let core_w = of(&core, w);
        assert_eq!(
            kinds(&core_w),
            vec![(true, NONLINEAR, 0, true), (false, NONLINEAR, 0, true)],
            "W's core crossings from and to another window: {core_w:?}"
        );
        assert_eq!(strip(&core_w), strip(&of(&xi2, w)));
        let core_q = of(&core, q);
        assert_eq!(
            kinds(&core_q),
            vec![(true, NONLINEAR, 0, false), (false, NONLINEAR, 0, false)],
            "Q's own, once each: {core_q:?}"
        );
        assert_eq!(strip(&core_q), strip(&of(&xi2, q)));
        assert_eq!(strip(&of(&core, o)), strip(&of(&xi2, o)), "O's own");
        assert!(of(&core, o).iter().all(|e| !e.1), "nothing sent to O");
        assert_eq!(bed.fixer.sent(), 4);
    }

    /// Fix 2 of the review: one client owns W (over device 2) and O; the
    /// reverse pointer goes Q -> W -> O. Its core crossings arrive in R's
    /// order, each once and from the X server: LeaveNotify(Q),
    /// EnterNotify(W), LeaveNotify(W), EnterNotify(O), all Nonlinear. (With
    /// the rule's events sent after the fact, the late LeaveNotify(W) came
    /// after EnterNotify(O).)
    #[test]
    fn the_crossings_around_the_core_pointers_window_come_in_r_s_order() {
        let Some(mut bed) = Bed::new() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 100, cy - 100, 200, 200);
        let o = bed.window(root, 10, 300, 100, 100);
        let q = bed.window(root, 10, 10, 100, 100);
        bed.pump();
        bed.move_to(60, 60);
        bed.seen();
        let sent = bed.fixer.sent();
        bed.move_to(cx, cy);
        bed.move_to(60, 350);
        let (core, xi2) = bed.seen();
        assert_eq!(
            order(&core, &[w, o, q]),
            vec![
                (false, q, NONLINEAR, 0, false),
                (true, w, NONLINEAR, 0, false),
                (false, w, NONLINEAR, 0, false),
                (true, o, NONLINEAR, 0, false),
            ],
            "the client's core crossings: {core:?}"
        );
        assert_eq!(strip(&core), strip(&xi2), "the XI2 ones, in the same order");
        assert_eq!(bed.fixer.sent(), sent, "the fixer sent nothing");
    }

    /// The same through a window tree (the review's K/L variant and the
    /// verifier's C3): device 2 in K, a child of W, beside L. O -> L -> K ->
    /// L -> O: W's virtual crossings come in their place between the
    /// children's, and on a move between the siblings K's LeaveNotify comes
    /// before L's EnterNotify (classic Tk's ButtonLeave clears the button it
    /// left: a late one, after the sibling's Enter, made the click on the
    /// sibling do nothing).
    #[test]
    fn the_crossings_in_the_core_pointers_tree_come_in_r_s_order() {
        let Some(mut bed) = Bed::new() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 150, cy - 150, 300, 300);
        // K over device 2 (W-relative 150,150), L beside it
        let k = bed.window(w, 100, 100, 100, 100);
        let l = bed.window(w, 10, 10, 50, 50);
        let o = bed.window(root, 10, 10, 100, 100);
        bed.pump();
        assert_eq!(sprite_path(&bed.agent, root, 2).unwrap(), vec![root, w, k]);
        bed.move_to(60, 60);
        bed.seen();
        let sent = bed.fixer.sent();
        let in_l = (cx - 150 + 20, cy - 150 + 20);
        bed.move_to(in_l.0, in_l.1);
        bed.move_to(cx, cy);
        bed.move_to(in_l.0, in_l.1);
        bed.move_to(cx, cy);
        bed.move_to(60, 60);
        let (core, xi2) = bed.seen();
        assert_eq!(
            order(&core, &[w, k, l, o]),
            vec![
                // O -> L
                (false, o, NONLINEAR, 0, false),
                (true, w, NONLINEAR_VIRTUAL, l, false),
                (true, l, NONLINEAR, 0, false),
                // L -> K
                (false, l, NONLINEAR, 0, false),
                (true, k, NONLINEAR, 0, false),
                // K -> L
                (false, k, NONLINEAR, 0, false),
                (true, l, NONLINEAR, 0, false),
                // L -> K
                (false, l, NONLINEAR, 0, false),
                (true, k, NONLINEAR, 0, false),
                // K -> O
                (false, k, NONLINEAR, 0, false),
                (false, w, NONLINEAR_VIRTUAL, k, false),
                (true, o, NONLINEAR, 0, false),
            ],
            "the client's core crossings: {core:?}"
        );
        // XI2 names no child (DeviceEnterLeaveEvent drops it): the core one does
        let mut xi2 = strip(&xi2);
        for (e, c) in xi2.iter_mut().zip(&core) {
            e.4 = c.0.4;
        }
        assert_eq!(strip(&core), xi2, "the XI2 ones, in the same order");
        assert_eq!(bed.fixer.sent(), sent, "the fixer sent nothing");
    }

    /// Device 2 in K, a child of W, before the agent parks it: W's virtual
    /// crossings (NonlinearVirtual, naming the child on the way) are the
    /// one-master ones, through K and through another child L; K's own are
    /// too. Entering W itself, dix's changed EnterNotify (detail Inferior,
    /// case 2B) stays beside the one sent (Nonlinear).
    #[test]
    fn an_ancestor_of_the_core_pointers_window_gets_its_virtual_crossings() {
        let Some(mut bed) = Bed::unparked() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 150, cy - 150, 300, 300);
        // K over device 2 (W-relative 150,150), L elsewhere in W
        let k = bed.window(w, 100, 100, 100, 100);
        let l = bed.window(w, 10, 10, 50, 50);
        let o = bed.window(root, 10, 10, 100, 100);
        bed.pump();
        assert_eq!(
            bed.fixer.chain,
            vec![root, w, k],
            "device 2's sprite window"
        );
        bed.move_to(60, 60);
        bed.seen();
        // O -> K -> O
        bed.move_to(cx, cy);
        bed.move_to(60, 60);
        let (core, xi2) = bed.seen();
        let core_w = of(&core, w);
        assert_eq!(
            kinds(&core_w),
            vec![
                (true, NONLINEAR_VIRTUAL, k, true),
                (false, NONLINEAR_VIRTUAL, k, true)
            ],
            "W's virtual crossings through K: {core_w:?}"
        );
        let mut xi2_w = strip(&of(&xi2, w));
        // XI2 names no child (DeviceEnterLeaveEvent drops it): the core one does
        for e in &mut xi2_w {
            e.4 = k;
        }
        assert_eq!(strip(&core_w), xi2_w);
        assert_eq!(
            kinds(&of(&core, k)),
            vec![(true, NONLINEAR, 0, true), (false, NONLINEAR, 0, true)]
        );
        // O -> L -> O: the virtual LeaveNotify names L, where the pointer was
        bed.move_to(cx - 150 + 20, cy - 150 + 20);
        bed.move_to(60, 60);
        let (core, _) = bed.seen();
        assert_eq!(
            kinds(&of(&core, w)),
            vec![
                (true, NONLINEAR_VIRTUAL, l, true),
                (false, NONLINEAR_VIRTUAL, l, true)
            ],
            "W's virtual crossings through L"
        );
        assert_eq!(
            kinds(&of(&core, l)),
            vec![(true, NONLINEAR, 0, false), (false, NONLINEAR, 0, false)],
            "L's own"
        );
        // O -> W itself -> O: dix sends Inferior (2B), the fixer the Nonlinear
        bed.move_to(cx - 150 + 250, cy - 150 + 20);
        bed.move_to(60, 60);
        let (core, _) = bed.seen();
        assert_eq!(
            kinds(&of(&core, w)),
            vec![
                (true, INFERIOR, 0, false),
                (true, NONLINEAR, 0, true),
                (false, INFERIOR, 0, false),
                (false, NONLINEAR, 0, true)
            ],
            "W entered and left itself"
        );
        let _ = o;
    }

    /// Parked, the same tree gets the one-master events from the X server
    /// alone: W entered and left itself gets Nonlinear only (no 2B Inferior).
    #[test]
    fn parked_an_ancestor_of_the_core_pointers_window_gets_only_its_own_crossings() {
        let Some(mut bed) = Bed::new() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 150, cy - 150, 300, 300);
        let _k = bed.window(w, 100, 100, 100, 100);
        let _l = bed.window(w, 10, 10, 50, 50);
        let _o = bed.window(root, 10, 10, 100, 100);
        bed.pump();
        bed.move_to(60, 60);
        bed.seen();
        bed.move_to(cx - 150 + 250, cy - 150 + 20);
        bed.move_to(60, 60);
        let (core, xi2) = bed.seen();
        assert_eq!(
            kinds(&of(&core, w)),
            vec![(true, NONLINEAR, 0, false), (false, NONLINEAR, 0, false)],
            "W entered and left itself: {core:?}"
        );
        assert_eq!(strip(&of(&core, w)), strip(&of(&xi2, w)));
    }

    /// While a client grabs the reverse master the X server gives crossing
    /// events to the grab only: nothing is sent then (before the park).
    #[test]
    fn nothing_is_sent_while_the_reverse_pointer_is_grabbed() {
        let Some(mut bed) = Bed::unparked() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 100, cy - 100, 200, 200);
        let g = bed.window(root, 10, 10, 100, 100);
        bed.pump();
        assert_eq!(bed.fixer.chain, vec![root, w]);
        bed.move_to(60, 60);
        // the client's ClientPointer is the reverse master: its grab takes it
        bed.client
            .xinput_xi_set_client_pointer(x11rb::NONE, bed.pointer)
            .unwrap()
            .check()
            .unwrap();
        let status = bed
            .client
            .grab_pointer(
                false,
                g,
                EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(status, x11rb::protocol::xproto::GrabStatus::SUCCESS);
        bed.seen();
        bed.move_to(cx, cy);
        bed.move_to(60, 60);
        let (core, _) = bed.seen();
        assert!(
            core.iter().all(|e| !e.1),
            "events were sent under the grab: {core:?}"
        );
        assert_eq!(bed.fixer.sent(), 0);
    }

    /// The agent parked device 2 before the crossing, but the fixer still
    /// had the moment before as device 2's state: the X server sent W's
    /// EnterNotify itself, the oracle got it, and nothing is sent twice.
    #[test]
    fn a_park_the_fixer_has_not_heard_of_sends_nothing_twice() {
        let Some(mut bed) = Bed::unparked() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 100, cy - 100, 200, 200);
        let o = bed.window(root, 10, 300, 100, 100);
        bed.pump();
        assert_eq!(bed.fixer.chain, vec![root, w]);
        bed.move_to(60, 350);
        bed.seen();
        // the agent's two grabs, which no one reports to the fixer
        for at in [bed.kfocus, root] {
            let status = Agent::grab_core_on(&bed.agent, at, x11rb::NONE, Agent::core_grab_mask())
                .unwrap()
                .reply()
                .unwrap()
                .status;
            assert_eq!(status, x11rb::protocol::xproto::GrabStatus::SUCCESS);
        }
        round_trip(&bed.agent);
        while bed.agent.poll_for_event().unwrap().is_some() {}
        bed.motion(cx, cy);
        bed.reverse_turn();
        let (core, _) = bed.seen();
        assert_eq!(
            order(&core, &[w, o]),
            vec![
                (false, o, NONLINEAR, 0, false),
                (true, w, NONLINEAR, 0, false)
            ],
            "W's EnterNotify once, the X server's: {core:?}"
        );
        assert_eq!(bed.fixer.sent(), 0);
        assert_eq!(bed.fixer.vetoed(), 1, "the oracle had it");
    }

    /// A client's synchronous keyboard grab freezes device 2 (its paired
    /// pointer): the park's grabs fail (GrabFrozen) while it lasts, the fixer
    /// sends what the rule withholds meanwhile, and once the client lets go
    /// the park's next try succeeds.
    #[test]
    fn a_frozen_core_pointer_is_parked_once_it_thaws() {
        let Some(mut bed) = Bed::new() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let o = bed.window(root, 10, 300, 100, 100);
        bed.pump();
        bed.move_to(60, 350);
        // the client's ClientPointer is device 2: its keyboard the core one
        let status = bed
            .client
            .grab_keyboard(
                false,
                o,
                x11rb::CURRENT_TIME,
                x11rb::protocol::xproto::GrabMode::SYNC,
                x11rb::protocol::xproto::GrabMode::ASYNC,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(status, x11rb::protocol::xproto::GrabStatus::SUCCESS);
        let w = bed.window(root, cx - 100, cy - 100, 200, 200);
        bed.pump();
        assert_eq!(
            bed.fixer.chain,
            vec![root, w],
            "not parked: device 2 is frozen"
        );
        assert_eq!(
            bed.park.as_ref().and_then(Park::failing),
            Some(x11rb::protocol::xproto::GrabStatus::FROZEN)
        );
        bed.seen();
        bed.move_to(cx, cy);
        bed.move_to(60, 350);
        let (core, _) = bed.seen();
        assert_eq!(
            kinds(&of(&core, w)),
            vec![(true, NONLINEAR, 0, true), (false, NONLINEAR, 0, true)],
            "the fixer's while frozen: {core:?}"
        );
        bed.client
            .ungrab_keyboard(x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        std::thread::sleep(super::PARK_RETRY + std::time::Duration::from_millis(20));
        bed.pump();
        assert_eq!(bed.fixer.chain, vec![root], "parked once it thawed");
        assert_eq!(bed.park.as_ref().and_then(Park::failing), None);
        bed.move_to(cx, cy);
        bed.move_to(60, 350);
        let (core, _) = bed.seen();
        assert_eq!(
            kinds(&of(&core, w)),
            vec![(true, NONLINEAR, 0, false), (false, NONLINEAR, 0, false)],
            "the X server's once parked: {core:?}"
        );
    }

    /// A window mapped under both pointers by one request (a dialog over the
    /// screen centre that opens under the desktop pointer): the X server moves
    /// device 2's sprite first, so the rule withholds the reverse master's
    /// EnterNotify on the new window, which nothing selected yet. From
    /// another top-level T (Nonlinear) that holds device 2's sprite before
    /// (T on the chain) or not (T a top-level only), with the agent's report
    /// read before the reverse thread's events or after them, the agent
    /// parking device 2 again at once or not; and from the root (Ancestor).
    #[test]
    fn a_window_mapped_under_both_pointers_gets_its_enter() {
        for parks in [true, false] {
            // T over the whole screen (device 2 in it), or above the centre only
            for (tw, th) in [(640u16, 480u16), (640, 235)] {
                for agent_first in [true, false] {
                    let Some(mut bed) = Bed::with(parks) else {
                        return;
                    };
                    let (cx, cy) = bed.core_pointer();
                    let root = bed.root;
                    let t = bed.window(root, 0, 0, tw, th);
                    bed.pump();
                    let before = if th == 480 && !parks {
                        vec![root, t]
                    } else {
                        vec![root]
                    };
                    assert_eq!(bed.fixer.chain, before);
                    bed.move_to(cx + 10, cy - 10);
                    bed.seen();
                    let d = bed.window(root, cx - 100, cy - 100, 200, 200);
                    if agent_first {
                        bed.pump();
                    } else {
                        // the reverse thread reads its crossing before the agent's report
                        bed.reverse_turn();
                        bed.agent_turn();
                        bed.fixer.refresh(&bed.rev);
                        bed.reverse_turn();
                    }
                    let case = format!("T {tw}x{th}, agent first {agent_first}, parks {parks}");
                    let after = if parks { vec![root] } else { vec![root, d] };
                    assert_eq!(bed.fixer.chain, after, "{case}");
                    let (core, xi2) = bed.seen();
                    assert_eq!(
                        kinds(&of(&core, d)),
                        vec![(true, NONLINEAR, 0, true)],
                        "D's EnterNotify at its map ({case}): {core:?}"
                    );
                    assert_eq!(strip(&of(&core, d)), strip(&of(&xi2, d)), "{case}");
                    assert_eq!(
                        kinds(&of(&core, t)),
                        vec![(false, NONLINEAR, 0, false)],
                        "T's LeaveNotify is the X server's ({case})"
                    );
                }
            }
            // from the root
            let Some(mut bed) = Bed::with(parks) else {
                return;
            };
            let (cx, cy) = bed.core_pointer();
            let root = bed.root;
            bed.move_to(cx + 10, cy + 10);
            bed.seen();
            let d = bed.window(root, cx - 100, cy - 100, 200, 200);
            bed.pump();
            let after = if parks { vec![root] } else { vec![root, d] };
            assert_eq!(bed.fixer.chain, after);
            let (core, _) = bed.seen();
            assert_eq!(
                kinds(&of(&core, d)),
                vec![(true, ANCESTOR, 0, true)],
                "D's EnterNotify from the root (parks {parks}): {core:?}"
            );
        }
    }

    /// `-reverseinput` alone (a desktop-side proxy moves the reverse master;
    /// no fixer runs): parked, the X server sends W's crossings itself.
    #[test]
    fn parked_the_x_server_sends_the_crossings_without_a_fixer() {
        let Some(mut bed) = Bed::new() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        bed.fixer = Fixer::off(root);
        let w = bed.window(root, cx - 100, cy - 100, 200, 200);
        let o = bed.window(root, 10, 300, 100, 100);
        bed.pump();
        bed.move_to(60, 350);
        bed.seen();
        bed.move_to(cx, cy);
        bed.move_to(60, 350);
        let (core, xi2) = bed.seen();
        assert_eq!(
            order(&core, &[w, o]),
            vec![
                (false, o, NONLINEAR, 0, false),
                (true, w, NONLINEAR, 0, false),
                (false, w, NONLINEAR, 0, false),
                (true, o, NONLINEAR, 0, false),
            ],
            "{core:?}"
        );
        assert_eq!(strip(&core), strip(&xi2));
    }

    /// Parked, a client grabbing the reverse master (owner events, a menu's
    /// grab) gets the crossings of its windows from the X server as on a
    /// one-master server, the virtual ones of the core pointer's window's
    /// ancestors too (before the park the rule withheld those, and nothing
    /// can be sent to a grab).
    #[test]
    fn parked_a_grabbing_client_gets_the_virtual_crossings() {
        let Some(mut bed) = Bed::new() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 150, cy - 150, 300, 300);
        let k = bed.window(w, 100, 100, 100, 100);
        let l = bed.window(w, 10, 10, 50, 50);
        let o = bed.window(root, 10, 10, 100, 100);
        bed.pump();
        assert_eq!(sprite_path(&bed.agent, root, 2).unwrap(), vec![root, w, k]);
        bed.move_to(60, 60);
        bed.client
            .xinput_xi_set_client_pointer(x11rb::NONE, bed.pointer)
            .unwrap()
            .check()
            .unwrap();
        let status = bed
            .client
            .grab_pointer(
                true,
                o,
                EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                x11rb::protocol::xproto::GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(status, x11rb::protocol::xproto::GrabStatus::SUCCESS);
        bed.seen();
        bed.move_to(cx - 150 + 20, cy - 150 + 20);
        bed.move_to(60, 60);
        let (core, _) = bed.seen();
        assert_eq!(
            order(&core, &[w, l, o]),
            vec![
                (false, o, NONLINEAR, 0, false),
                (true, w, NONLINEAR_VIRTUAL, l, false),
                (true, l, NONLINEAR, 0, false),
                (false, l, NONLINEAR, 0, false),
                (false, w, NONLINEAR_VIRTUAL, l, false),
                (true, o, NONLINEAR, 0, false),
            ],
            "under the grab: {core:?}"
        );
    }

    /// The oracle takes the X server's own crossings, not SendEvent's: the
    /// fixer's own events reach it too, and one of them must never pass for
    /// the X server's (a later crossing at the same time and place would not
    /// be sent).
    #[test]
    fn the_oracle_takes_no_sent_events() {
        let Some(mut bed) = Bed::unparked() else {
            return;
        };
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 100, cy - 100, 200, 200);
        let _q = bed.window(root, 10, 10, 100, 100);
        bed.pump();
        assert_eq!(bed.fixer.chain, vec![root, w], "the oracle selects W's");
        // the X server's own: the root's LeaveNotify (Inferior) on the way
        // from its background into Q
        bed.move_to(60, 60);
        let real = bed
            .fixer
            .delivered
            .iter()
            .find(|d| d.window == root && !d.enter && d.detail == INFERIOR)
            .copied();
        assert!(
            real.is_some(),
            "the root's LeaveNotify: {:?}",
            bed.fixer.delivered
        );
        // a client's SendEvent of an EnterNotify on W, of that time and place
        let ev = EnterNotifyEvent {
            response_type: xproto::ENTER_NOTIFY_EVENT,
            detail: NONLINEAR.into(),
            sequence: 0,
            time: real.map_or(0, |d| d.time),
            root,
            event: w,
            child: x11rb::NONE,
            root_x: 60,
            root_y: 60,
            event_x: 10,
            event_y: 10,
            state: 0u16.into(),
            mode: 0u8.into(),
            same_screen_focus: 2,
        };
        bed.client
            .send_event(false, w, EventMask::ENTER_WINDOW, ev)
            .unwrap()
            .check()
            .unwrap();
        bed.reverse_turn();
        let delivered = &bed.fixer.delivered;
        assert!(
            delivered.iter().all(|d| d.window != w),
            "a sent event taken: {delivered:?}"
        );
    }

    /// A window reparented to the root is a top-level the fixer hears the
    /// crossings of (`came_from`), and one reparented away is not.
    #[test]
    fn a_window_reparented_to_the_root_is_a_top_level() {
        let Some(mut bed) = Bed::new() else {
            return;
        };
        let root = bed.root;
        let w = bed.window(root, 10, 10, 200, 200);
        let c = bed.window(w, 10, 10, 50, 50);
        bed.pump();
        assert!(bed.fixer.toplevels.contains(&w) && !bed.fixer.toplevels.contains(&c));
        bed.client
            .reparent_window(c, root, 300, 300)
            .unwrap()
            .check()
            .unwrap();
        bed.pump();
        assert!(bed.fixer.toplevels.contains(&c), "reparented to the root");
        bed.client
            .reparent_window(c, w, 10, 10)
            .unwrap()
            .check()
            .unwrap();
        bed.pump();
        assert!(!bed.fixer.toplevels.contains(&c), "reparented away");
    }

    /// The state of the core crossings the client got (enter, window, sent, state) and of the reverse master's
    /// XI2 ones as `core_state` makes them with the keyboard's controls `c` (enter, window, state).
    #[allow(clippy::type_complexity)]
    fn states(
        bed: &Bed,
        c: &super::Controls,
    ) -> (Vec<(bool, Window, bool, u16)>, Vec<(bool, Window, u16)>) {
        round_trip(&bed.client);
        let (mut core, mut xi2) = (Vec::new(), Vec::new());
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            let sent = ev.sent_event();
            match ev {
                Event::EnterNotify(e) | Event::LeaveNotify(e) => core.push((
                    e.response_type & 0x7f == 7,
                    e.event,
                    sent,
                    u16::from(e.state),
                )),
                Event::XinputEnter(e) | Event::XinputLeave(e) if e.deviceid == bed.pointer => {
                    xi2.push((e.event_type == 7, e.event, super::core_state(&e, c)))
                }
                _ => {}
            }
        }
        (core, xi2)
    }

    /// fb2 fix 2: the bridge's EnterNotify and LeaveNotify on W (under device 2, before the park) carry the
    /// reverse keyboard's locked modifier and layout group, as the X server's own on Q (clear of device 2) do: an
    /// XI2 crossing has the base, latched and locked ones only (its effective ones are 0), so the core state is
    /// worked out as the X server's `XkbComputeDerivedState` does.
    #[test]
    fn the_sent_crossings_carry_the_reverse_keyboards_modifiers_and_group() {
        use super::super::reverse::keymap::{load_by_name, tests::components};
        let Some(mut bed) = Bed::unparked() else {
            return;
        };
        // GNOME's [us, de]: one keymap of two groups, as the bridge loads the desktop's onto the reverse keyboard
        load_by_name(
            &bed.rev,
            bed.keyboard,
            &components("pc+us+de:2+inet(evdev)"),
        )
        .unwrap();
        let controls = bed
            .rev
            .xkb_get_controls(bed.keyboard)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(controls.num_groups, 2, "two groups");
        // Num Lock (Mod2) and the second layout locked, as kbdstate puts the desktop's on it
        bed.rev
            .xkb_latch_lock_state(
                bed.keyboard,
                xproto::ModMask::M2,
                xproto::ModMask::M2,
                true,
                xkb::Group::M2,
                xproto::ModMask::from(0u16),
                false,
                0,
            )
            .unwrap()
            .check()
            .unwrap();
        // (the fixer reads the controls again: the bridge's keymap load says so)
        bed.fixer.keyboard_changed();
        // the client uses XKB, as every Xlib client does (XOpenDisplay's XkbUseExtension): for one that does not,
        // the X server puts its own keyboard's compat_grab_mods into the crossings it sends it (XkbFilterEvents)
        bed.client.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        let (cx, cy) = bed.core_pointer();
        let root = bed.root;
        let w = bed.window(root, cx - 100, cy - 100, 200, 200);
        let q = bed.window(root, 10, 10, 100, 100);
        bed.pump();
        assert_eq!(bed.fixer.chain, vec![root, w], "device 2's sprite window");
        bed.move_to(60, 60);
        let c = super::Controls::of(&controls);
        states(&bed, &c);
        bed.move_to(cx, cy);
        bed.move_to(60, 60);
        let (core, xi2) = states(&bed, &c);
        let want = 0x10 | (1 << 13);
        let on = |w: Window| -> Vec<(bool, bool, u16)> {
            core.iter()
                .filter(|e| e.1 == w)
                .map(|e| (e.0, e.2, e.3))
                .collect()
        };
        assert_eq!(
            on(q),
            vec![(false, false, want), (true, false, want)],
            "Q's own, from the X server"
        );
        assert_eq!(
            on(w),
            vec![(true, true, want), (false, true, want)],
            "W's, the bridge's, with Q's state"
        );
        let xi2_w: Vec<(bool, u16)> = xi2
            .iter()
            .filter(|e| e.1 == w)
            .map(|e| (e.0, e.2))
            .collect();
        assert_eq!(
            xi2_w,
            vec![(true, want), (false, want)],
            "core_state of the XI2 ones"
        );
    }

    /// fb2 fix 3: the reverse pointer is in a top-level when the fixer starts (an agent restart reuses the
    /// reverse master where it is; a window over the screen centre at the start), device 2 parked: a motion to
    /// another top-level has no withheld crossing to wait for, so a click after it pays no round trip.
    #[test]
    fn a_fixer_started_with_the_reverse_pointer_in_a_top_level_settles_nothing() {
        let Some(mut bed) = Bed::new() else {
            return;
        };
        let root = bed.root;
        let t1 = bed.window(root, 10, 10, 100, 100);
        let _t2 = bed.window(root, 10, 300, 100, 100);
        bed.rev
            .xinput_xi_warp_pointer(
                x11rb::NONE,
                root,
                0,
                0,
                0,
                0,
                60 << 16,
                60 << 16,
                bed.pointer,
            )
            .unwrap()
            .check()
            .unwrap();
        bed.pump();
        // a new reverse thread: its fixer starts with the reverse pointer in T1 (nothing of before is read)
        round_trip(&bed.rev);
        while bed.rev.poll_for_event().unwrap().is_some() {}
        let at = bed
            .rev
            .xinput_xi_query_pointer(root, bed.pointer)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(at.child, t1, "the reverse pointer in T1");
        bed.fixer = Fixer::new(
            bed.sprite,
            bed.pointer,
            bed.keyboard,
            root,
            Some(bed._xvfb.connect()),
        );
        bed.fixer.start(&bed.rev);
        bed.pump();
        assert_eq!(bed.fixer.chain, vec![root], "device 2 parked");
        bed.motion(60, 350);
        assert!(
            !bed.fixer.unsettled(),
            "T1 -> T2 parked: no crossing withheld, no settle before a click"
        );
        bed.pump();
        assert_eq!(bed.fixer.sent(), 0);
    }
}

/// What display clients see of device 2's cursor when the agent parks
/// `PointerWindows[2]` on the root ([`Park`]), against the grab on the root
/// alone (round 1) and against a grab kept on the window off the screen:
/// XFixes from a client whose ClientPointer is device 2, on Xvfb and Xvnc,
/// and on Xvnc a viewer's cursor (TigerVNC sends every device's cursor to
/// its viewers, vncHooks.c `vncHooksSetCursor`).
#[cfg(test)]
mod park_cursor_tests {
    use super::super::Agent;
    use super::super::rfb::viewer::{CursorViewer, Shape};
    use super::super::tests::TestXvfb;
    use super::{Park, Sprite, sprite_path};
    use crate::config::EngineType;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xfixes::{self, ConnectionExt as _};
    use x11rb::protocol::xinput::ConnectionExt as _;
    use x11rb::protocol::xproto::{
        ConnectionExt as _, CreateWindowAux, EventMask, GrabStatus, Window, WindowClass,
    };
    use x11rb::protocol::xtest;
    use x11rb::rust_connection::RustConnection;

    const MOTION_NOTIFY: u8 = 6;

    /// An XFixes cursor image: size, hotspot, pixels.
    type Image = (u16, u16, u16, u16, Vec<u32>);

    struct Bed {
        _xs: TestXvfb,
        agent: RustConnection,
        /// A display client: device 2 is its ClientPointer.
        disp: RustConnection,
        /// The reverse thread's connection (ClientPointer the reverse master).
        rev: RustConnection,
        viewer: Option<CursorViewer>,
        root: Window,
        kfocus: Window,
        park: Park,
        sprite: &'static Sprite,
        notifies: usize,
    }

    fn round_trip(c: &RustConnection) {
        c.get_input_focus().unwrap().reply().unwrap();
    }

    impl Bed {
        fn new(engine: EngineType) -> Option<Bed> {
            let xs = TestXvfb::start_engine(engine)?;
            let agent = xs.connect();
            agent
                .xinput_xi_query_version(2, 2)
                .unwrap()
                .reply()
                .unwrap();
            let root = agent.setup().roots[0].root;
            let (devs, kfocus) = Agent::setup_reverse(&agent, root).unwrap();
            let sprite: &'static Sprite = Box::leak(Box::new(Sprite::new()));
            let at = *sprite_path(&agent, root, 2).unwrap().last().unwrap();
            sprite.grabbed(root, at);
            let park = Park::new(&agent, root, kfocus, Agent::core_grab_mask());
            let disp = xs.connect();
            disp.xfixes_query_version(5, 0).unwrap().reply().unwrap();
            disp.xfixes_select_cursor_input(root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)
                .unwrap()
                .check()
                .unwrap();
            let rev = xs.connect();
            rev.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
            rev.xinput_xi_set_client_pointer(x11rb::NONE, devs.pointer)
                .unwrap()
                .check()
                .unwrap();
            let viewer = xs
                .rfb_socket()
                .map(|p| CursorViewer::connect(&p).expect("Xvnc's RFB socket"));
            Some(Bed {
                _xs: xs,
                agent,
                disp,
                rev,
                viewer,
                root,
                kfocus,
                park,
                sprite,
                notifies: 0,
            })
        }

        /// The agent's events (its grab's), through the park; without `run`.
        fn agent_events(&mut self) {
            round_trip(&self.agent);
            while let Some(ev) = self.agent.poll_for_event().unwrap() {
                self.park.event(self.sprite, &ev);
            }
        }

        /// Device 2 to (x, y) as a display client moves it: Xvnc's viewer,
        /// else XTest from the display client.
        fn move_core(&mut self, x: i16, y: i16) {
            match self.viewer.as_mut() {
                Some(v) => v.point(x as u16, y as u16).unwrap(),
                None => {
                    xtest::fake_input(&self.disp, MOTION_NOTIFY, 0, 0, self.root, x, y, 0)
                        .unwrap()
                        .check()
                        .unwrap();
                }
            }
            self.settle();
        }

        /// Lets the X server and the viewer catch up.
        fn settle(&mut self) {
            for _ in 0..3 {
                round_trip(&self.disp);
                if let Some(v) = self.viewer.as_mut() {
                    v.pump(60).unwrap();
                }
            }
            self.agent_events();
            while let Some(ev) = self.disp.poll_for_event().unwrap() {
                if matches!(ev, Event::XfixesCursorNotify(_)) {
                    self.notifies += 1;
                }
            }
        }

        /// Device 2's cursor as XFixes gives it to the display client.
        fn image(&self) -> Image {
            let r = self
                .disp
                .xfixes_get_cursor_image()
                .unwrap()
                .reply()
                .unwrap();
            (r.width, r.height, r.xhot, r.yhot, r.cursor_image)
        }

        fn shapes(&self) -> usize {
            self.viewer.as_ref().map_or(0, |v| v.shapes.len())
        }

        fn shapes_since(&self, n: usize) -> Vec<Shape> {
            self.viewer
                .as_ref()
                .map_or(Vec::new(), |v| v.shapes[n..].to_vec())
        }

        fn last_shape(&self) -> Option<Shape> {
            self.viewer.as_ref().and_then(|v| v.shapes.last().cloned())
        }

        fn grab(&self, w: Window, cursor: u32) -> GrabStatus {
            Agent::grab_core_on(&self.agent, w, cursor, Agent::core_grab_mask())
                .unwrap()
                .reply()
                .unwrap()
                .status
        }

        /// Whether the reverse master's motion into W at (x, y) gives W a core
        /// EnterNotify from the X server (from the root's background first).
        fn reverse_enters(&mut self, w: Window, x: i16, y: i16) -> bool {
            for (px, py) in [(2, 2), (x, y)] {
                xtest::fake_input(&self.rev, MOTION_NOTIFY, 0, 0, self.root, px, py, 0)
                    .unwrap()
                    .check()
                    .unwrap();
            }
            round_trip(&self.rev);
            round_trip(&self.disp);
            let mut entered = false;
            while let Some(ev) = self.disp.poll_for_event().unwrap() {
                if let Event::EnterNotify(e) = &ev
                    && e.event == w
                    && e.response_type & 0x80 == 0
                {
                    entered = true;
                }
                if matches!(ev, Event::XfixesCursorNotify(_)) {
                    self.notifies += 1;
                }
            }
            // (the reverse master's own cursors reach the viewer too)
            self.settle();
            entered
        }
    }

    fn summary(i: &Image) -> String {
        format!("{}x{} hot {},{}", i.0, i.1, i.2, i.3)
    }

    fn measure(engine: EngineType) {
        let Some(mut bed) = Bed::new(engine) else {
            return;
        };
        let (cx, cy) = {
            let s = &bed.disp.setup().roots[0];
            (
                (s.width_in_pixels / 2) as i16,
                (s.height_in_pixels / 2) as i16,
            )
        };
        // W around the screen centre with a cursor of its own (the cursor
        // font's xterm); the root keeps the X server's
        let font = bed.disp.generate_id().unwrap();
        bed.disp.open_font(font, b"cursor").unwrap();
        let glyph = bed.disp.generate_id().unwrap();
        bed.disp
            .create_glyph_cursor(glyph, font, font, 152, 153, 0, 0, 0, 0xffff, 0xffff, 0xffff)
            .unwrap();
        let w = bed.disp.generate_id().unwrap();
        bed.disp
            .create_window(
                0,
                w,
                bed.root,
                cx - 100,
                cy - 100,
                200,
                200,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .cursor(glyph)
                    .event_mask(EventMask::ENTER_WINDOW),
            )
            .unwrap();
        bed.disp.map_window(w).unwrap().check().unwrap();
        bed.settle();
        // device 2 on the root's background, then in W, under the grab on
        // the root (round 1)
        bed.move_core(5, 5);
        let on_root = bed.image();
        let root_shape = bed.last_shape();
        bed.move_core(cx, cy);
        let in_w = bed.image();
        let w_shape = bed.last_shape();
        assert_ne!(on_root, in_w, "W's cursor is not the root's");
        assert!(
            !bed.reverse_enters(w, cx + 10, cy + 10),
            "round 1: the X server withholds the reverse master's EnterNotify from W"
        );

        // (i) the park, with the copy of device 2's cursor
        let (n0, s0) = (bed.notifies, bed.shapes());
        bed.park.run(&bed.agent);
        bed.settle();
        let parked = bed.image();
        let during: Vec<Shape> = bed.shapes_since(s0);
        let parked_notifies = bed.notifies - n0;
        assert_eq!(parked, in_w, "device 2's cursor after the park");
        if let Some(root_shape) = &root_shape {
            assert!(
                during.iter().all(|s| Some(s) == w_shape.as_ref()),
                "the viewer saw only W's cursor through the park ({} shapes, root's {}): {during:?}",
                during.len(),
                during.iter().filter(|s| *s == root_shape).count()
            );
        }
        assert!(
            bed.reverse_enters(w, cx + 20, cy + 20),
            "parked: the X server sends the reverse master's EnterNotify on W itself"
        );

        // (ii) the same two grabs without the copy
        bed.move_core(5, 5);
        bed.move_core(cx, cy);
        let s1 = bed.shapes();
        let n1 = bed.notifies;
        assert_eq!(bed.grab(bed.kfocus, x11rb::NONE), GrabStatus::SUCCESS);
        assert_eq!(bed.grab(bed.root, x11rb::NONE), GrabStatus::SUCCESS);
        bed.settle();
        let bare = bed.image();
        let bare_during = bed.shapes_since(s1);
        let bare_notifies = bed.notifies - n1;
        let bare_root = bare_during
            .iter()
            .filter(|s| Some(*s) == root_shape.as_ref())
            .count();

        // (iii) the grab kept on the window off the screen (no way back to the root)
        bed.move_core(5, 5);
        bed.move_core(cx, cy);
        assert_eq!(bed.grab(bed.kfocus, x11rb::NONE), GrabStatus::SUCCESS);
        bed.settle();
        let kept = bed.image();
        bed.move_core(cx + 30, cy - 30);
        let kept_moved = bed.image();
        let kept_shape = bed.last_shape();
        assert_eq!(
            kept, on_root,
            "a grab on a window that is no ancestor of the sprite's gives device 2 the root's cursor (PostNewCursor)"
        );
        assert_eq!(kept_moved, on_root);
        assert_eq!(bed.grab(bed.root, x11rb::NONE), GrabStatus::SUCCESS);
        eprintln!(
            "park cursor {engine:?}: root's {} / W's {}; (i) park with the copy: device 2's {} (W's: {}), \
             {parked_notifies} XFixes notifies, viewer {} shapes, all W's; (ii) without the copy: device 2's {} \
             (W's: {}), {bare_notifies} notifies, viewer {} shapes, {bare_root} of them the root's; (iii) the grab \
             kept off the screen: device 2's {} (the root's: {}), viewer's last the root's: {}",
            summary(&on_root),
            summary(&in_w),
            summary(&parked),
            parked == in_w,
            during.len(),
            summary(&bare),
            bare == in_w,
            bare_during.len(),
            summary(&kept),
            kept == on_root,
            kept_shape.is_some() && kept_shape == root_shape,
        );
    }

    #[test]
    fn parking_the_core_pointer_keeps_its_cursor_on_xvfb() {
        measure(EngineType::Xvfb);
    }

    #[test]
    fn parking_the_core_pointer_keeps_its_cursor_on_xvnc() {
        measure(EngineType::Xvnc);
    }
}
