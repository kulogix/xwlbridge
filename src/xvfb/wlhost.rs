//! The private Wayland compositor that `-engine xwayland` runs a rootful
//! Xwayland on. Only that one Xwayland ever connects to it — through one end of
//! a socket pair handed over as `WAYLAND_SOCKET`; there is no listening socket —
//! so it never touches the user's session: no outputs, no D-Bus, no GPU,
//! nothing shown anywhere.
//!
//! It starts with what a rootful Xwayland requires: `wl_compositor`, `wl_shm`
//! and `xdg_wm_base`. Without a seat Xwayland keeps its own core devices and
//! the keymap it is given over XKB; without linux-dmabuf it renders in
//! software into shared memory; without a data device it leaves the clipboard
//! to the agent. Buffers are released as soon as they are committed (their
//! contents are never read: the X server's own root window is the picture),
//! and frame callbacks are answered at a 60 Hz cadence, as a headless output's
//! vblank would, so Present-synced X clients keep their frame rate (Xwayland
//! falls back to a 1 s timer while a frame callback is outstanding).
//!
//! It can also offer Xwayland a Wayland seat, on request ([`Seat::create_seat`]:
//! `-showwindows` makes it, pointer only, before Xwayland starts, and the
//! reverse thread puts its devices on the reverse master and then sends it
//! every pointer event of the shown windows, `reverse/seatroute.rs`; keys
//! stay on XTest): only then are
//! `wl_seat` v8 (pointer and touch, never a keyboard: Xwayland keeps its XKB
//! keymap and keys stay on XTest), `zwp_pointer_gestures_v1` v3 and
//! `zwp_relative_pointer_manager_v1` v1 created, and Xwayland makes its
//! xwayland-pointer, xwayland-relative-pointer, xwayland-pointer-gestures and
//! xwayland-touch devices. The seat sends what mutter 50.1 sends a client
//! (the v5-7 axis_discrete path, which Xwayland never takes, is best effort):
//! pointer events only to a pointer that has had the current focus's enter,
//! gated by each object's version, with libwayland's rounding to wl_fixed.
//!
//! It also owns the toplevel: the X screen's size is whatever size it last
//! configured, which is how the engine follows the desktop's size.

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use wayland_backend::protocol::{Argument, Interface, Message};
use wayland_backend::server::{
    Backend, ClientData, ClientId, DisconnectReason, GlobalHandler, GlobalId, Handle, ObjectData,
    ObjectId,
};
use wayland_client::protocol::__interfaces::{
    WL_COMPOSITOR_INTERFACE, WL_SEAT_INTERFACE, WL_SHM_INTERFACE,
};
use wayland_protocols::wp::pointer_gestures::zv1::client::__interfaces::ZWP_POINTER_GESTURES_V1_INTERFACE;
use wayland_protocols::wp::relative_pointer::zv1::client::__interfaces::ZWP_RELATIVE_POINTER_MANAGER_V1_INTERFACE;
use wayland_protocols::xdg::shell::client::__interfaces::XDG_WM_BASE_INTERFACE;

/// How long after a commit its frame callbacks are answered (60 Hz).
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

/// The frame-callback interval: [`FRAME_INTERVAL`], or for measurements
/// `XWLBRIDGE_XWAYLAND_FRAME_MS` (0 = never answer them).
fn frame_interval() -> Option<Duration> {
    match std::env::var("XWLBRIDGE_XWAYLAND_FRAME_MS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
    {
        Some(ms) if ms <= 0.0 => None,
        Some(ms) => Some(Duration::from_secs_f64(ms / 1000.0)),
        None => Some(FRAME_INTERVAL),
    }
}

/// `xdg_toplevel.state.activated`: without it Xwayland thinks it lost focus.
const XDG_TOPLEVEL_STATE_ACTIVATED: u32 = 4;

/// `wl_seat.capability` pointer | touch: all the seat ever offers. Never
/// keyboard (2): Xwayland keeps its own XKB keymap and keys stay on XTest.
const SEAT_CAPS: u32 = 1 | 4;

/// A double as libwayland's `wl_fixed_from_double` (1.24, the R host's) makes
/// it a wl_fixed: `round(d * 256.0)`, half away from zero, as mutter sends
/// every fixed (positions, deltas, axis values, pinch scale and rotation).
fn fixed(v: f64) -> i32 {
    (v * 256.0).round() as i32
}

/// Counters, for logs and tests. A cursor surface's commits and frame
/// callbacks are not the X screen's: `commits` and `frames` leave them out.
#[derive(Default)]
pub struct Stats {
    pub commits: AtomicU64,
    pub frames: AtomicU64,
    pub configures: AtomicU64,
    pub cursor_frames: AtomicU64,
}

/// An input event the engine asks the compositor's seat to send to Xwayland:
/// each is one wl_pointer/wl_touch/gesture/relative-pointer event as a v8
/// client gets it from mutter; older objects get what mutter sends them.
///
/// TODO(tablet): tablet tool and pad events (zwp_tablet_manager_v2, which
/// makes Xwayland's xwayland-tablet stylus/eraser/cursor and
/// xwayland-tablet-pad on the first zwp_tablet_v2.done) are not here yet: a
/// later task adds the global and its commands.
// The pointer router drives it (reverse/seatroute.rs); gestures and touch
// only the tests do so far.
#[cfg_attr(not(test), allow(dead_code))]
enum InputCmd {
    CreateSeat {
        caps: u32,
        reply: mpsc::Sender<Option<u32>>,
    },
    /// Answered once every command queued before it has been handled.
    Sync {
        reply: mpsc::Sender<()>,
    },
    /// The seat's capabilities change (see [`Seat::set_caps`]).
    SetCaps {
        caps: u32,
    },
    /// Whether the seat's devices are wired (see [`Seat::set_wired`]).
    Wired(bool),
    /// Answered once Xwayland has read everything sent before it (see
    /// [`Seat::barrier`]).
    Barrier {
        reply: mpsc::Sender<bool>,
    },
    /// The next motion is sent even to where the last one went (see
    /// [`Seat::forget_motion`]).
    ForgetMotion,
    /// Tests only: the compositor's thread sleeps before it handles the
    /// commands queued after this one (see [`Seat::stall`]).
    #[cfg(test)]
    Stall(Duration),
    Enter {
        x: f64,
        y: f64,
    },
    Leave,
    /// See [`Seat::lend`].
    Lend {
        x: f64,
        y: f64,
    },
    TakeBack,
    Motion {
        t: u32,
        x: f64,
        y: f64,
    },
    Relative {
        utime: u64,
        dx: f64,
        dy: f64,
        dxu: f64,
        dyu: f64,
    },
    Button {
        t: u32,
        code: u32,
        pressed: bool,
    },
    AxisSource {
        source: u32,
    },
    Axis {
        t: u32,
        axis: u32,
        value: f64,
    },
    AxisValue120 {
        axis: u32,
        v120: i32,
    },
    AxisStop {
        t: u32,
        axis: u32,
    },
    Frame,
    SwipeBegin {
        t: u32,
        fingers: u32,
    },
    SwipeUpdate {
        t: u32,
        dx: f64,
        dy: f64,
    },
    SwipeEnd {
        t: u32,
        cancelled: bool,
    },
    PinchBegin {
        t: u32,
        fingers: u32,
    },
    PinchUpdate {
        t: u32,
        dx: f64,
        dy: f64,
        scale: f64,
        rotation: f64,
    },
    PinchEnd {
        t: u32,
        cancelled: bool,
    },
    TouchDown {
        t: u32,
        id: i32,
        x: f64,
        y: f64,
    },
    TouchMotion {
        t: u32,
        id: i32,
        x: f64,
        y: f64,
    },
    TouchUp {
        t: u32,
        id: i32,
    },
    TouchFrame,
    TouchCancel,
}

/// Whether an Xwayland of this `release_number` looks at an enter for the
/// window at the pointer's old place first (`pointer_handle_enter`'s
/// `CheckMotion(NULL)`, until 24.1.10): that one would hear of it, so the X
/// pointer is warped to the new place before the enter, while it is still on
/// the root window. By the version, as nothing tells it before the first
/// enter that goes wrong; one that has the repair all the same gives a client
/// with a pointer grab one motion more.
pub fn enter_looks_back(release: u32) -> bool {
    release < 12_401_010
}

/// A `wl_pointer` the client made, and what is kept for it.
struct Pointer {
    id: ObjectId,
    version: u32,
    /// The serial of the enter it was sent (`None`: none yet). Pointer events
    /// go only to a pointer whose enter is the current focus's: Xwayland acts
    /// on a button even with no focus window.
    entered: Option<u32>,
    /// Per axis (vertical, horizontal), for a v5-7 pointer's axis_discrete:
    /// mutter's value120 accumulator and the last nonzero value120.
    discrete: [(i32, i32); 2],
}

/// The pointer focus (the X screen's toplevel), as mutter keeps it.
struct Focus {
    /// The serial of its enter.
    serial: u32,
    /// The pointer's last position on the toplevel, for enters sent later.
    x: f64,
    y: f64,
    /// Where the last motion sent was (mutter's last_rel_x/y): a motion to
    /// the same place is not sent again. Reset by each enter.
    sent: Option<(f64, f64)>,
}

/// The seat's bound objects, its focus and its serial, kept while the
/// globals exist.
struct SeatState {
    seat_global: GlobalId,
    caps: u32,
    /// The seat's serial (mutter's wl_display serial; configures have their
    /// own counter, as mutter's window configurations do).
    serial: u32,
    focus: Option<Focus>,
    /// Who has the pointer on the X screen: the desktop's pointer, on a
    /// shown window ([`Seat::enter`]), and the bridge's own XTest clicks for
    /// their length ([`Seat::lend`]). It leaves with the last.
    entered: bool,
    lent: bool,
    /// The last event of the X pointer may be another device's than
    /// Xwayland's relative pointer: a motion without a relative one came
    /// (xwayland-pointer's), or the pointer was lent (XTest's). See
    /// [`InputCmd::Leave`]'s handling.
    other_last: bool,
    pointers: Vec<Pointer>,
    touches: Vec<ObjectId>,
    /// gesture or relative pointer -> the wl_pointer it was made for
    swipes: Vec<(ObjectId, ObjectId)>,
    pinches: Vec<(ObjectId, ObjectId)>,
    relative_pointers: Vec<(ObjectId, ObjectId)>,
    /// Every bound wl_seat (a capability change goes to each, as mutter's
    /// set_capabilities broadcasts it).
    seats: Vec<ObjectId>,
    /// The seat's input is held, not sent ([`Seat::set_wired`]): Xwayland's
    /// devices for it are not (or no longer) on the reverse master, so what
    /// they would report could reach the agent's grab of the core pointer.
    held: bool,
    /// The input commands held, in order (at most [`HOLD_CAP`] while any
    /// motion can be dropped).
    queue: VecDeque<InputCmd>,
    /// Whether this hold has dropped a motion (logged once per hold).
    overflowed: bool,
}

/// How many input commands a hold keeps: past that the oldest motion goes.
const HOLD_CAP: usize = 1024;

/// The memory bound of a hold that has no motion left to drop (only
/// enters, buttons, scrolls, gestures and touches): then the oldest command
/// goes, whatever it is. Not reached by a hold of the few milliseconds the
/// wiring takes.
const HOLD_HARD: usize = 8 * HOLD_CAP;

impl SeatState {
    /// Queues `cmd` while the seat is held. Over [`HOLD_CAP`] the oldest
    /// absolute or relative motion goes, with its frame when it was alone in
    /// it, but never the newest absolute motion (where the pointer is when
    /// the hold ends); never an enter, button, axis, gesture or touch
    /// command, whose loss would leave Xwayland with a held button, an open
    /// gesture or touch, or no focus.
    fn hold(&mut self, cmd: InputCmd) {
        self.queue.push_back(cmd);
        if self.queue.len() <= HOLD_CAP {
            return;
        }
        // never the newest absolute motion: it is the pointer's position
        // when the hold ends (G6 verifier, addition 2)
        let newest = self
            .queue
            .iter()
            .rposition(|c| matches!(c, InputCmd::Motion { .. }));
        let motion = self.queue.iter().enumerate().position(|(i, c)| match c {
            InputCmd::Motion { .. } => Some(i) != newest,
            InputCmd::Relative { .. } => true,
            _ => false,
        });
        let what = match motion {
            Some(i) => {
                self.queue.remove(i);
                let frame_starts = i == 0 || matches!(self.queue.get(i - 1), Some(InputCmd::Frame));
                if frame_starts && matches!(self.queue.get(i), Some(InputCmd::Frame)) {
                    self.queue.remove(i);
                }
                "the oldest motion"
            }
            None if self.queue.len() > HOLD_HARD => {
                self.queue.pop_front();
                "the oldest command (no motion left)"
            }
            None => return,
        };
        if !self.overflowed {
            self.overflowed = true;
            crate::vlog!(
                "xwayland: the seat's held input is over {HOLD_CAP} commands: dropping {what} (once logged)"
            );
        }
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }

    /// The pointers that have had the current focus's enter.
    fn entered(&self) -> impl Iterator<Item = &Pointer> {
        let serial = self.focus.as_ref().map(|f| f.serial);
        self.pointers
            .iter()
            .filter(move |p| serial.is_some() && p.entered == serial)
    }

    /// Whether `pointer` has had the current focus's enter.
    fn is_entered(&self, pointer: &ObjectId) -> bool {
        self.entered().any(|p| p.id == *pointer)
    }

    /// Sends the focus's enter, and from v5 a frame, to every pointer that
    /// has not had it: what mutter sends a pointer made while its client has
    /// the focus, and every pointer when the focus surface appears.
    fn replay_enter(&mut self, handle: &Handle, surface: &ObjectId) {
        let Some(f) = &self.focus else {
            return;
        };
        for p in self
            .pointers
            .iter_mut()
            .filter(|p| p.entered != Some(f.serial))
        {
            send_enter(handle, &p.id, f.serial, surface, f.x, f.y);
            if p.version >= 5 {
                let _ = handle.send_event(event(&p.id, "frame", vec![]));
            }
            p.entered = Some(f.serial);
        }
    }
}

fn send_enter(
    handle: &Handle,
    pointer: &ObjectId,
    serial: u32,
    surface: &ObjectId,
    x: f64,
    y: f64,
) {
    let _ = handle.send_event(event(
        pointer,
        "enter",
        vec![
            Argument::Uint(serial),
            Argument::Object(surface.clone()),
            Argument::Fixed(fixed(x)),
            Argument::Fixed(fixed(y)),
        ],
    ));
}

/// mutter's value120 accumulator for a pre-v8 client's axis_discrete
/// (backends/native/meta-seat-impl.c, notify_discrete_scroll): reset when the
/// direction turns, one step of the sign of `acc / 120` (or of `v120` when
/// that is 0) once |acc| reaches 60, which takes `step * 120` off. Never a
/// zero step.
///
/// Best effort, not R: mutter also drops a wheel-sourced smooth event for a
/// pre-v8 client and sends each step as axis_source(wheel), axis_discrete,
/// axis(+-10) and frame; Xwayland always binds wl_seat at 8, so no pre-v8
/// pointer is ever made here and that is not reproduced.
fn discrete_step(acc: &mut (i32, i32), v120: i32) -> Option<i32> {
    if v120 == 0 {
        return None;
    }
    let (sum, last) = acc;
    if *last == 0 || (v120 < 0) != (*last < 0) {
        *sum = 0;
    }
    *last = v120;
    *sum = sum.saturating_add(v120);
    if sum.unsigned_abs() < 60 {
        return None;
    }
    let mut step = *sum / 120;
    if step == 0 {
        step = v120.signum();
    }
    *sum -= step * 120;
    Some(step.signum())
}

/// What the engine asks of the compositor's thread.
struct Ctl {
    /// A size to configure the toplevel with, not yet sent.
    want: Mutex<Option<(u16, u16)>>,
    /// The size the client last acknowledged (0x0 before the first).
    acked: Mutex<(u16, u16)>,
    stop: AtomicBool,
    /// Whether Xwayland is (still) connected.
    connected: Arc<AtomicBool>,
    wake: OwnedFd,
    stats: Stats,
    /// The wl_seat global's registry name, once `CreateSeat` made it.
    seat_name: Mutex<Option<u32>>,
    /// Tests: the compositor's thread (0: not running yet).
    #[cfg(test)]
    tid: std::sync::atomic::AtomicI32,
}

impl Ctl {
    fn poke(&self) {
        let one: u64 = 1;
        unsafe { libc::write(self.wake.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }
}

/// A handle to the compositor's seat, reached like [`Resizer`].
///
/// The seat's globals are created lazily by [`Seat::create_seat`]: a
/// forward-only xwayland engine keeps the compositor's original three globals
/// and no seat at all. Commands are queued in order and sent by the
/// compositor's thread.
// The pointer router drives it (reverse/seatroute.rs); its gesture and touch
// commands only the tests do so far.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone)]
pub struct Seat {
    tx: mpsc::Sender<InputCmd>,
    ctl: Arc<Ctl>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl Seat {
    fn send(&self, cmd: InputCmd) {
        let _ = self.tx.send(cmd);
        self.ctl.poke();
    }

    /// Creates the seat's globals (`wl_seat` v8, `zwp_pointer_gestures_v1` v3,
    /// `zwp_relative_pointer_manager_v1` v1) and returns the registry name of
    /// the `wl_seat` global (the `N` of Xwayland's `xwayland-pointer:N`), or
    /// `None` if the compositor has stopped. `caps` are `wl_seat`
    /// capabilities, of which only pointer and touch are offered. A second
    /// call returns the same name.
    pub fn create_seat(&self, caps: u32) -> Option<u32> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(InputCmd::CreateSeat {
                caps,
                reply: reply_tx,
            })
            .ok()?;
        self.ctl.poke();
        reply_rx.recv_timeout(Duration::from_secs(2)).ok().flatten()
    }

    /// The registry name of the seat's `wl_seat` global, once
    /// [`Seat::create_seat`] has made it (a plain read).
    pub fn name(&self) -> Option<u32> {
        *self.ctl.seat_name.lock().unwrap()
    }

    /// Whether Xwayland's devices for this seat are where the bridge wants
    /// them (on the reverse master). While they are not, the seat's input is
    /// held in order (the oldest motions go past 1024 commands) and goes out
    /// once they are; the seat starts unheld. Returns at once.
    pub fn set_wired(&self, wired: bool) {
        self.send(InputCmd::Wired(wired));
    }

    /// Changes the seat's capabilities (pointer 1, touch 4; others are not
    /// offered), as mutter does when the host seat's devices change: nothing
    /// if they are the same, else every bound wl_seat gets them, and the
    /// seat's input is held until [`Seat::set_wired`] says Xwayland's new or
    /// re-enabled devices are wired again. Returns at once.
    pub fn set_caps(&self, caps: u32) {
        self.send(InputCmd::SetCaps { caps });
    }

    /// Waits (`timeout` at most) until Xwayland has read every command
    /// queued before this one: the compositor pings it (xdg_wm_base.ping)
    /// after them and answers on its pong. Xwayland reads its Wayland events
    /// in order and queues their input as it reads them, and the X server
    /// works queued input before it reads a client's next request
    /// (dix/dispatch.c, Dispatch), so an X request sent after this returns
    /// true is handled after that input, and an X reply to it comes after
    /// the X events the input made. False at once while the seat is held
    /// (what it holds has not gone out), and when the compositor has
    /// stopped, Xwayland has no xdg_wm_base, or the time ran out.
    pub fn barrier(&self, timeout: Duration) -> bool {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(InputCmd::Barrier { reply: reply_tx }).is_err() {
            return false;
        }
        self.ctl.poke();
        reply_rx.recv_timeout(timeout).unwrap_or(false)
    }

    /// The pointer may have moved by other means than this seat (XTest
    /// moved the master its devices are on): the next motion is sent even
    /// if it goes where the last one went. Sends nothing itself.
    pub fn forget_motion(&self) {
        self.send(InputCmd::ForgetMotion);
    }

    /// Tests only: the compositor's thread sleeps for `d` before it handles
    /// (and writes to Xwayland) the commands queued after this one, so that
    /// a test can have X requests reach Xwayland before seat input the
    /// bridge sent earlier, which is the race [`Seat::barrier`] closes. A
    /// barrier queued meanwhile waits for it (keep `d` below the barrier's
    /// wait).
    #[cfg(test)]
    pub fn stall(&self, d: Duration) {
        self.send(InputCmd::Stall(d));
    }

    /// Tests only: the id of the compositor's thread.
    #[cfg(test)]
    pub fn thread_id(&self) -> i32 {
        self.ctl.tid.load(Ordering::Acquire)
    }

    /// Waits (2 s at most) until the compositor has handled every command
    /// queued before this one, so that what they sent is ahead of the
    /// answer to anything the client asks after it. False if the compositor
    /// has stopped.
    pub fn sync(&self) -> bool {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(InputCmd::Sync { reply: reply_tx }).is_err() {
            return false;
        }
        self.ctl.poke();
        reply_rx.recv_timeout(Duration::from_secs(2)).is_ok()
    }

    /// The pointer is on the X screen at (`x`, `y`): every pointer gets an
    /// enter (follow it with [`Seat::frame`]); with no toplevel yet, they get
    /// it, and a frame, when the toplevel is first configured, and a pointer
    /// made later gets it at once. Until then pointer events are dropped.
    /// While the pointer is on the X screen already, nothing: mutter's
    /// set_focus to the focus surface returns at once (the focus keeps its
    /// serial and position), and a second wl_pointer.enter would make
    /// Xwayland release every button its device holds and warp it.
    pub fn enter(&self, x: f64, y: f64) {
        self.send(InputCmd::Enter { x, y });
    }

    /// The pointer left the X screen: every pointer that has it entered gets
    /// a leave (and from v5 its frame). Until the next [`Seat::enter`] pointer
    /// events are dropped.
    pub fn leave(&self) {
        self.send(InputCmd::Leave);
    }

    /// For XTest input of the bridge's own on the reverse pointer (a click on
    /// an X status icon) at (`x`, `y`): while the desktop's pointer is off
    /// the X screen Xwayland has the X pointer on the root window whatever
    /// moves it, and no such click would reach a window. Until the guard goes
    /// the pointer is on the X screen, there if it was not on it already.
    /// Waits until Xwayland has read that.
    pub fn lend(&self, x: f64, y: f64) -> Lent<'_> {
        self.send(InputCmd::Lend { x, y });
        self.barrier(LEND_WAIT);
        Lent(self)
    }

    /// The pointer moved to (`x`, `y`); not sent when that is where the last
    /// motion was, as mutter does (send [`Seat::frame`] all the same).
    pub fn motion(&self, t: u32, x: f64, y: f64) {
        self.send(InputCmd::Motion { t, x, y });
    }

    pub fn relative(&self, utime: u64, dx: f64, dy: f64, dxu: f64, dyu: f64) {
        self.send(InputCmd::Relative {
            utime,
            dx,
            dy,
            dxu,
            dyu,
        });
    }

    pub fn button(&self, t: u32, code: u32, pressed: bool) {
        self.send(InputCmd::Button { t, code, pressed });
    }

    pub fn axis_source(&self, source: u32) {
        self.send(InputCmd::AxisSource { source });
    }

    pub fn axis(&self, t: u32, axis: u32, value: f64) {
        self.send(InputCmd::Axis { t, axis, value });
    }

    pub fn axis_value120(&self, axis: u32, v120: i32) {
        self.send(InputCmd::AxisValue120 { axis, v120 });
    }

    pub fn axis_stop(&self, t: u32, axis: u32) {
        self.send(InputCmd::AxisStop { t, axis });
    }

    pub fn frame(&self) {
        self.send(InputCmd::Frame);
    }

    pub fn swipe_begin(&self, t: u32, fingers: u32) {
        self.send(InputCmd::SwipeBegin { t, fingers });
    }

    pub fn swipe_update(&self, t: u32, dx: f64, dy: f64) {
        self.send(InputCmd::SwipeUpdate { t, dx, dy });
    }

    pub fn swipe_end(&self, t: u32, cancelled: bool) {
        self.send(InputCmd::SwipeEnd { t, cancelled });
    }

    pub fn pinch_begin(&self, t: u32, fingers: u32) {
        self.send(InputCmd::PinchBegin { t, fingers });
    }

    pub fn pinch_update(&self, t: u32, dx: f64, dy: f64, scale: f64, rotation: f64) {
        self.send(InputCmd::PinchUpdate {
            t,
            dx,
            dy,
            scale,
            rotation,
        });
    }

    pub fn pinch_end(&self, t: u32, cancelled: bool) {
        self.send(InputCmd::PinchEnd { t, cancelled });
    }

    pub fn touch_down(&self, t: u32, id: i32, x: f64, y: f64) {
        self.send(InputCmd::TouchDown { t, id, x, y });
    }

    pub fn touch_motion(&self, t: u32, id: i32, x: f64, y: f64) {
        self.send(InputCmd::TouchMotion { t, id, x, y });
    }

    pub fn touch_up(&self, t: u32, id: i32) {
        self.send(InputCmd::TouchUp { t, id });
    }

    pub fn touch_frame(&self) {
        self.send(InputCmd::TouchFrame);
    }

    pub fn touch_cancel(&self) {
        self.send(InputCmd::TouchCancel);
    }
}

/// How long [`Seat::lend`] and its end wait for Xwayland at most.
const LEND_WAIT: Duration = Duration::from_millis(250);

/// The pointer is on the X screen for the bridge's own XTest input
/// ([`Seat::lend`]); dropped, it leaves it again unless the desktop's pointer
/// is there.
pub struct Lent<'a>(&'a Seat);

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        self.0.send(InputCmd::TakeBack);
        self.0.barrier(LEND_WAIT);
    }
}

/// The compositor, running on its own thread until dropped.
pub struct Host {
    ctl: Arc<Ctl>,
    thread: Option<JoinHandle<()>>,
    seat_tx: mpsc::Sender<InputCmd>,
}

/// Something that asks the compositor for a new screen size.
#[derive(Clone)]
pub struct Resizer(Arc<Ctl>);

impl Resizer {
    /// Configures the toplevel (and so Xwayland's root window) at `w`x`h`.
    /// Asynchronous: the X screen changes once Xwayland has handled it.
    pub fn resize(&self, w: u16, h: u16) {
        *self.0.want.lock().unwrap() = Some((w, h));
        self.0.poke();
    }

    /// The size Xwayland last acknowledged.
    pub fn acked(&self) -> (u16, u16) {
        *self.0.acked.lock().unwrap()
    }

    /// Whether Xwayland is still connected.
    pub fn connected(&self) -> bool {
        self.0.connected.load(Ordering::Acquire)
    }

    /// The X screen's commits, its answered frame callbacks, and configures.
    pub fn stats(&self) -> (u64, u64, u64) {
        let s = &self.0.stats;
        (
            s.commits.load(Ordering::Relaxed),
            s.frames.load(Ordering::Relaxed),
            s.configures.load(Ordering::Relaxed),
        )
    }

    /// The cursor surface's answered frame callbacks.
    pub fn cursor_frames(&self) -> u64 {
        self.0.stats.cursor_frames.load(Ordering::Relaxed)
    }
}

impl Host {
    /// Starts the compositor for one client, whose end of the connection is
    /// returned (close-on-exec; the caller passes it to Xwayland as
    /// `WAYLAND_SOCKET`). The toplevel is first configured at `w`x`h`.
    pub fn start(w: u16, h: u16) -> io::Result<(Host, OwnedFd)> {
        let (ours, theirs) = UnixStream::pair()?;
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let connected = Arc::new(AtomicBool::new(true));
        let ctl = Arc::new(Ctl {
            want: Mutex::new(None),
            acked: Mutex::new((0, 0)),
            stop: AtomicBool::new(false),
            connected: connected.clone(),
            wake: unsafe { OwnedFd::from_raw_fd(raw) },
            stats: Stats::default(),
            seat_name: Mutex::new(None),
            #[cfg(test)]
            tid: Default::default(),
        });
        let mut backend: Backend<State> =
            Backend::new().map_err(|e| io::Error::other(format!("wayland server: {e:?}")))?;
        let mut handle = backend.handle();
        let global: Arc<dyn GlobalHandler<State>> = Arc::new(Global);
        handle.create_global::<State>(&WL_COMPOSITOR_INTERFACE, 4, global.clone());
        handle.create_global::<State>(&WL_SHM_INTERFACE, 1, global.clone());
        handle.create_global::<State>(&XDG_WM_BASE_INTERFACE, 1, global);
        handle.insert_client(ours, Arc::new(Client(connected)))?;
        let (seat_tx, seat_rx) = mpsc::channel();
        let mut state = State {
            ctl: ctl.clone(),
            frame_interval: frame_interval(),
            size: (w, h),
            serial: 0,
            surfaces: HashMap::new(),
            xdg_surfaces: HashMap::new(),
            toplevels: HashMap::new(),
            serials: Vec::new(),
            frames: Vec::new(),
            seat: None,
            rx: seat_rx,
            wm_bases: Vec::new(),
            pings: Vec::new(),
            ping_serial: 0,
        };
        let thread_ctl = ctl.clone();
        let thread = std::thread::Builder::new()
            .name("xwayland-host".into())
            .spawn(move || {
                #[cfg(test)]
                // SAFETY: no arguments, only this thread's id
                thread_ctl
                    .tid
                    .store(unsafe { libc::gettid() }, Ordering::Release);
                if let Err(e) = run(&mut backend, &mut state, &thread_ctl) {
                    crate::warning!("xwayland: compositor stopped: {e}");
                }
                thread_ctl.connected.store(false, Ordering::Release);
            })?;
        let theirs: OwnedFd = theirs.into();
        Ok((
            Host {
                ctl,
                thread: Some(thread),
                seat_tx,
            },
            theirs,
        ))
    }

    pub fn resizer(&self) -> Resizer {
        Resizer(self.ctl.clone())
    }

    /// The compositor's seat (none until [`Seat::create_seat`]).
    pub fn seat(&self) -> Seat {
        Seat {
            tx: self.seat_tx.clone(),
            ctl: self.ctl.clone(),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.ctl.stop.store(true, Ordering::Release);
        self.ctl.poke();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(backend: &mut Backend<State>, state: &mut State, ctl: &Ctl) -> io::Result<()> {
    loop {
        if ctl.stop.load(Ordering::Acquire) || !ctl.connected.load(Ordering::Acquire) {
            return Ok(());
        }
        let handle = backend.handle();
        if let Some((w, h)) = ctl.want.lock().unwrap().take() {
            state.size = (w, h);
            state.configure_all(&handle);
        }
        state.fire_frames(&handle, Instant::now());
        backend.flush(None)?;
        let timeout = state
            .frames
            .iter()
            .map(|(due, _, _)| due.saturating_duration_since(Instant::now()))
            .min()
            .map(|d| d.as_millis().clamp(1, 1000) as i32)
            .unwrap_or(1000);
        let mut pfds = [
            libc::pollfd {
                fd: backend.poll_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: ctl.wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if pfds[1].revents != 0 {
            let mut v: u64 = 0;
            unsafe { libc::read(ctl.wake.as_fd().as_raw_fd(), (&mut v as *mut u64).cast(), 8) };
        }
        state.handle_commands(&handle);
        backend.flush(None)?;
        if pfds[0].revents != 0 {
            backend.dispatch_all_clients(state)?;
        }
    }
}

#[derive(Default)]
struct Surface {
    /// Attached since the last commit: `Some(None)` = detached.
    pending_buffer: Option<Option<ObjectId>>,
    /// Frame callbacks requested since the last commit.
    pending_frames: Vec<ObjectId>,
    /// The xdg_surface/xdg_toplevel it is, once it has that role.
    toplevel: Option<(ObjectId, ObjectId)>,
    /// Whether the first configure went out (sent on the first commit).
    configured: bool,
    /// Set by `wl_pointer.set_cursor`: a cursor surface's commits and frame
    /// callbacks are not the X screen's, and do not count in its [`Stats`].
    cursor: bool,
}

/// The compositor's state, handed to every request handler.
struct State {
    ctl: Arc<Ctl>,
    /// After how long frame callbacks are answered (`None`: never).
    frame_interval: Option<Duration>,
    size: (u16, u16),
    serial: u32,
    surfaces: HashMap<ObjectId, Surface>,
    /// xdg_surface -> its wl_surface
    xdg_surfaces: HashMap<ObjectId, ObjectId>,
    /// xdg_toplevel -> its xdg_surface
    toplevels: HashMap<ObjectId, ObjectId>,
    /// configure serials sent, with their size (to know what an ack means)
    serials: Vec<(u32, (u16, u16))>,
    /// frame callbacks to answer, when, and whether a cursor surface's
    frames: Vec<(Instant, ObjectId, bool)>,
    /// The seat, once `CreateSeat` has made its globals.
    seat: Option<SeatState>,
    /// The engine's input commands, drained by the run loop.
    rx: mpsc::Receiver<InputCmd>,
    /// The bound xdg_wm_bases (Xwayland's one), which [`Seat::barrier`]
    /// pings.
    wm_bases: Vec<ObjectId>,
    /// The barriers' pings not answered yet: serial, and who waits.
    pings: Vec<(u32, mpsc::Sender<bool>)>,
    ping_serial: u32,
}

impl State {
    /// Sends the current size to every toplevel.
    fn configure_all(&mut self, handle: &Handle) {
        let targets: Vec<(ObjectId, ObjectId)> = self
            .surfaces
            .values()
            .filter(|s| s.configured)
            .filter_map(|s| s.toplevel.clone())
            .collect();
        for (xdg_surface, toplevel) in targets {
            self.configure(handle, &xdg_surface, &toplevel);
        }
    }

    fn configure(&mut self, handle: &Handle, xdg_surface: &ObjectId, toplevel: &ObjectId) {
        let (w, h) = self.size;
        let states: Vec<u8> = XDG_TOPLEVEL_STATE_ACTIVATED.to_ne_bytes().to_vec();
        let _ = handle.send_event(event(
            toplevel,
            "configure",
            vec![
                Argument::Int(i32::from(w)),
                Argument::Int(i32::from(h)),
                Argument::Array(Box::new(states)),
            ],
        ));
        self.serial = self.serial.wrapping_add(1);
        self.serials.push((self.serial, self.size));
        if self.serials.len() > 64 {
            self.serials.remove(0);
        }
        let _ = handle.send_event(event(
            xdg_surface,
            "configure",
            vec![Argument::Uint(self.serial)],
        ));
        self.ctl.stats.configures.fetch_add(1, Ordering::Relaxed);
        crate::vlog!(
            "xwayland: configured the X screen at {w}x{h} (serial {})",
            self.serial
        );
    }

    fn fire_frames(&mut self, handle: &Handle, now: Instant) {
        if self.frames.is_empty() {
            return;
        }
        let time = monotonic_ms();
        let mut i = 0;
        while i < self.frames.len() {
            if self.frames[i].0 <= now {
                let (_, cb, cursor) = self.frames.swap_remove(i);
                // done is a destructor event: the backend forgets the object
                let _ = handle.send_event(event(&cb, "done", vec![Argument::Uint(time)]));
                let stats = &self.ctl.stats;
                let counter = if cursor {
                    &stats.cursor_frames
                } else {
                    &stats.frames
                };
                counter.fetch_add(1, Ordering::Relaxed);
            } else {
                i += 1;
            }
        }
    }

    fn commit(&mut self, handle: &Handle, surface: &ObjectId) {
        let Some(s) = self.surfaces.get_mut(surface) else {
            return;
        };
        if !s.cursor {
            self.ctl.stats.commits.fetch_add(1, Ordering::Relaxed);
        }
        // the picture is never read: hand the buffer back at once
        if let Some(Some(buffer)) = s.pending_buffer.take() {
            let _ = handle.send_event(event(&buffer, "release", vec![]));
        }
        // A cursor surface's too, on the same clock: Xwayland asks for one on
        // every cursor change and defers the next change while it is pending.
        if let Some(interval) = self.frame_interval {
            let due = Instant::now() + interval;
            for cb in s.pending_frames.drain(..) {
                self.frames.push((due, cb, s.cursor));
            }
        } else {
            // never answered (the client keeps the objects until it drops them)
            s.pending_frames.clear();
        }
        if !s.configured
            && let Some((xdg_surface, toplevel)) = s.toplevel.clone()
        {
            s.configured = true;
            self.configure(handle, &xdg_surface, &toplevel);
            // the pointer focus waited for the toplevel: enter it now, as
            // mutter does when the focus surface appears under the pointer
            if let Some(seat) = self.seat.as_mut() {
                if let Some(f) = seat.focus.as_mut() {
                    f.sent = None;
                }
                seat.replay_enter(handle, surface);
            }
        }
    }

    /// The toplevel's surface, the one touch events target.
    fn toplevel_surface(&self) -> Option<ObjectId> {
        self.surfaces
            .iter()
            .find(|(_, s)| s.toplevel.is_some())
            .map(|(id, _)| id.clone())
    }

    /// The configured toplevel's surface: the pointer focus surface, once
    /// [`InputCmd::Enter`] has put the pointer there.
    fn focus_surface(&self) -> Option<ObjectId> {
        self.surfaces
            .iter()
            .find(|(_, s)| s.toplevel.is_some() && s.configured)
            .map(|(id, _)| id.clone())
    }

    fn handle_commands(&mut self, handle: &Handle) {
        // what a hold released: sent first, ahead of the commands after it
        let mut released = VecDeque::new();
        while let Some(cmd) = released.pop_front().or_else(|| self.rx.try_recv().ok()) {
            let cmd = match cmd {
                InputCmd::CreateSeat { caps, reply } => {
                    let _ = reply.send(Some(self.create_seat(handle, caps)));
                    continue;
                }
                InputCmd::Sync { reply } => {
                    // what the commands before it sent is queued ahead of
                    // anything the client asks from now on
                    let _ = reply.send(());
                    continue;
                }
                InputCmd::SetCaps { caps } => {
                    self.set_caps(handle, caps);
                    continue;
                }
                InputCmd::Wired(wired) => {
                    released.extend(self.set_wired(wired));
                    continue;
                }
                InputCmd::Barrier { reply } => {
                    self.barrier(handle, reply);
                    continue;
                }
                #[cfg(test)]
                InputCmd::Stall(d) => {
                    std::thread::sleep(d);
                    continue;
                }
                cmd => cmd,
            };
            let focus_surface = self.focus_surface();
            let toplevel_surface = self.toplevel_surface();
            let Some(seat) = self.seat.as_mut() else {
                continue;
            };
            if seat.held {
                seat.hold(cmd);
                continue;
            }
            match cmd {
                InputCmd::CreateSeat { .. }
                | InputCmd::Sync { .. }
                | InputCmd::SetCaps { .. }
                | InputCmd::Wired(_)
                | InputCmd::Barrier { .. } => {}
                #[cfg(test)]
                InputCmd::Stall(_) => {}
                InputCmd::ForgetMotion => {
                    if let Some(f) = seat.focus.as_mut() {
                        f.sent = None;
                    }
                }
                // mutter's set_focus to the surface that has the focus
                // returns at once (meta-wayland-pointer.c): no enter, the
                // focus's serial kept; there is one surface here, so a focus
                // is always that one
                InputCmd::Enter { x, y } if seat.focus.is_some() => {
                    // (one that was only lent is on the screen, elsewhere)
                    if !std::mem::replace(&mut seat.entered, true) {
                        released.push_front(InputCmd::Frame);
                        released.push_front(InputCmd::Motion { t: 0, x, y });
                    }
                }
                InputCmd::Lend { .. } if seat.focus.is_some() => seat.lent = true,
                InputCmd::Enter { x, y } | InputCmd::Lend { x, y } => {
                    match cmd {
                        InputCmd::Enter { .. } => seat.entered = true,
                        _ => seat.lent = true,
                    }
                    let serial = seat.next_serial();
                    seat.focus = Some(Focus {
                        serial,
                        x,
                        y,
                        sent: None,
                    });
                    // with no toplevel yet, the enter goes out on its first configure
                    let Some(surface) = focus_surface else {
                        continue;
                    };
                    for p in &mut seat.pointers {
                        send_enter(handle, &p.id, serial, &surface, x, y);
                        p.entered = Some(serial);
                    }
                    if seat.lent {
                        released.push_front(InputCmd::Frame);
                    }
                }
                InputCmd::Leave | InputCmd::TakeBack => {
                    match cmd {
                        InputCmd::Leave => seat.entered = false,
                        _ => (seat.lent, seat.other_last) = (false, true),
                    }
                    if seat.focus.is_none() || seat.entered || seat.lent {
                        continue;
                    }
                    // Xwayland takes the X pointer off its windows only when
                    // the master's last event is its relative pointer's
                    // (`sprite_check_lost_focus`; 24.1.10 alone does without):
                    // else one that moves nothing goes first
                    if std::mem::take(&mut seat.other_last) && !seat.relative_pointers.is_empty() {
                        released.push_front(InputCmd::Leave);
                        released.push_front(InputCmd::Frame);
                        released.push_front(InputCmd::Relative {
                            utime: u64::from(monotonic_ms()) * 1000,
                            dx: 0.0,
                            dy: 0.0,
                            dxu: 0.0,
                            dyu: 0.0,
                        });
                        continue;
                    }
                    // mutter's broadcast_leave: one serial for them all, and
                    // a frame
                    let serial = seat.next_serial();
                    if let Some(surface) = focus_surface {
                        for p in seat.entered() {
                            let _ = handle.send_event(event(
                                &p.id,
                                "leave",
                                vec![Argument::Uint(serial), Argument::Object(surface.clone())],
                            ));
                        }
                        for p in seat.entered().filter(|p| p.version >= 5) {
                            let _ = handle.send_event(event(&p.id, "frame", vec![]));
                        }
                    }
                    seat.focus = None;
                    for p in &mut seat.pointers {
                        p.entered = None;
                    }
                }
                InputCmd::Motion { t, x, y } => {
                    let Some(focus) = seat.focus.as_mut() else {
                        continue;
                    };
                    (focus.x, focus.y) = (x, y);
                    let serial = Some(focus.serial);
                    let mut targets = seat.pointers.iter().filter(|p| p.entered == serial);
                    // mutter's send_motion: nothing without a focus client,
                    // nothing where the last motion already was
                    if focus.sent == Some((x, y)) || targets.clone().next().is_none() {
                        continue;
                    }
                    focus.sent = Some((x, y));
                    seat.other_last = true;
                    for p in &mut targets {
                        let _ = handle.send_event(event(
                            &p.id,
                            "motion",
                            vec![
                                Argument::Uint(t),
                                Argument::Fixed(fixed(x)),
                                Argument::Fixed(fixed(y)),
                            ],
                        ));
                    }
                }
                InputCmd::Relative {
                    utime,
                    dx,
                    dy,
                    dxu,
                    dyu,
                } => {
                    seat.other_last = false;
                    for (id, _) in seat
                        .relative_pointers
                        .iter()
                        .filter(|(_, p)| seat.is_entered(p))
                    {
                        let _ = handle.send_event(event(
                            id,
                            "relative_motion",
                            vec![
                                Argument::Uint((utime >> 32) as u32),
                                Argument::Uint(utime as u32),
                                Argument::Fixed(fixed(dx)),
                                Argument::Fixed(fixed(dy)),
                                Argument::Fixed(fixed(dxu)),
                                Argument::Fixed(fixed(dyu)),
                            ],
                        ));
                    }
                }
                InputCmd::Button { t, code, pressed } => {
                    if seat.entered().next().is_none() {
                        continue;
                    }
                    let serial = seat.next_serial();
                    for p in seat.entered() {
                        let _ = handle.send_event(event(
                            &p.id,
                            "button",
                            vec![
                                Argument::Uint(serial),
                                Argument::Uint(t),
                                Argument::Uint(code),
                                Argument::Uint(u32::from(pressed)),
                            ],
                        ));
                    }
                }
                InputCmd::AxisSource { source } => {
                    for p in seat.entered().filter(|p| p.version >= 5) {
                        let _ = handle.send_event(event(
                            &p.id,
                            "axis_source",
                            vec![Argument::Uint(source)],
                        ));
                    }
                }
                InputCmd::Axis { t, axis, value } => {
                    for p in seat.entered() {
                        let _ = handle.send_event(event(
                            &p.id,
                            "axis",
                            vec![
                                Argument::Uint(t),
                                Argument::Uint(axis),
                                Argument::Fixed(fixed(value)),
                            ],
                        ));
                    }
                }
                InputCmd::AxisValue120 { axis, v120 } => {
                    let serial = seat.focus.as_ref().map(|f| f.serial);
                    for p in seat
                        .pointers
                        .iter_mut()
                        .filter(|p| serial.is_some() && p.entered == serial)
                    {
                        if p.version >= 8 {
                            let _ = handle.send_event(event(
                                &p.id,
                                "axis_value120",
                                vec![Argument::Uint(axis), Argument::Int(v120)],
                            ));
                        } else if p.version >= 5
                            && let Some(acc) = p.discrete.get_mut(axis as usize)
                            && let Some(step) = discrete_step(acc, v120)
                        {
                            let _ = handle.send_event(event(
                                &p.id,
                                "axis_discrete",
                                vec![Argument::Uint(axis), Argument::Int(step)],
                            ));
                        }
                    }
                }
                InputCmd::AxisStop { t, axis } => {
                    for p in seat.entered().filter(|p| p.version >= 5) {
                        let _ = handle.send_event(event(
                            &p.id,
                            "axis_stop",
                            vec![Argument::Uint(t), Argument::Uint(axis)],
                        ));
                    }
                }
                InputCmd::Frame => {
                    for p in seat.entered().filter(|p| p.version >= 5) {
                        let _ = handle.send_event(event(&p.id, "frame", vec![]));
                    }
                }
                InputCmd::SwipeBegin { t, fingers } => {
                    let Some(surface) = focus_surface else {
                        continue;
                    };
                    if seat.entered().next().is_none() {
                        continue;
                    }
                    let serial = seat.next_serial();
                    for (id, _) in seat.swipes.iter().filter(|(_, p)| seat.is_entered(p)) {
                        let _ = handle.send_event(event(
                            id,
                            "begin",
                            vec![
                                Argument::Uint(serial),
                                Argument::Uint(t),
                                Argument::Object(surface.clone()),
                                Argument::Uint(fingers),
                            ],
                        ));
                    }
                }
                InputCmd::SwipeUpdate { t, dx, dy } => {
                    for (id, _) in seat.swipes.iter().filter(|(_, p)| seat.is_entered(p)) {
                        let _ = handle.send_event(event(
                            id,
                            "update",
                            vec![
                                Argument::Uint(t),
                                Argument::Fixed(fixed(dx)),
                                Argument::Fixed(fixed(dy)),
                            ],
                        ));
                    }
                }
                InputCmd::SwipeEnd { t, cancelled } => {
                    if seat.entered().next().is_none() {
                        continue;
                    }
                    let serial = seat.next_serial();
                    for (id, _) in seat.swipes.iter().filter(|(_, p)| seat.is_entered(p)) {
                        let _ = handle.send_event(event(
                            id,
                            "end",
                            vec![
                                Argument::Uint(serial),
                                Argument::Uint(t),
                                Argument::Int(i32::from(cancelled)),
                            ],
                        ));
                    }
                }
                InputCmd::PinchBegin { t, fingers } => {
                    let Some(surface) = focus_surface else {
                        continue;
                    };
                    if seat.entered().next().is_none() {
                        continue;
                    }
                    let serial = seat.next_serial();
                    for (id, _) in seat.pinches.iter().filter(|(_, p)| seat.is_entered(p)) {
                        let _ = handle.send_event(event(
                            id,
                            "begin",
                            vec![
                                Argument::Uint(serial),
                                Argument::Uint(t),
                                Argument::Object(surface.clone()),
                                Argument::Uint(fingers),
                            ],
                        ));
                    }
                }
                InputCmd::PinchUpdate {
                    t,
                    dx,
                    dy,
                    scale,
                    rotation,
                } => {
                    for (id, _) in seat.pinches.iter().filter(|(_, p)| seat.is_entered(p)) {
                        let _ = handle.send_event(event(
                            id,
                            "update",
                            vec![
                                Argument::Uint(t),
                                Argument::Fixed(fixed(dx)),
                                Argument::Fixed(fixed(dy)),
                                Argument::Fixed(fixed(scale)),
                                Argument::Fixed(fixed(rotation)),
                            ],
                        ));
                    }
                }
                InputCmd::PinchEnd { t, cancelled } => {
                    if seat.entered().next().is_none() {
                        continue;
                    }
                    let serial = seat.next_serial();
                    for (id, _) in seat.pinches.iter().filter(|(_, p)| seat.is_entered(p)) {
                        let _ = handle.send_event(event(
                            id,
                            "end",
                            vec![
                                Argument::Uint(serial),
                                Argument::Uint(t),
                                Argument::Int(i32::from(cancelled)),
                            ],
                        ));
                    }
                }
                // touch has no focus of its own here: it goes to the toplevel
                InputCmd::TouchDown {
                    t,
                    id: touch_id,
                    x,
                    y,
                } => {
                    let Some(surface) = toplevel_surface else {
                        continue;
                    };
                    let serial = seat.next_serial();
                    for id in &seat.touches {
                        let _ = handle.send_event(event(
                            id,
                            "down",
                            vec![
                                Argument::Uint(serial),
                                Argument::Uint(t),
                                Argument::Object(surface.clone()),
                                Argument::Int(touch_id),
                                Argument::Fixed(fixed(x)),
                                Argument::Fixed(fixed(y)),
                            ],
                        ));
                    }
                }
                InputCmd::TouchMotion {
                    t,
                    id: touch_id,
                    x,
                    y,
                } => {
                    for id in &seat.touches {
                        let _ = handle.send_event(event(
                            id,
                            "motion",
                            vec![
                                Argument::Uint(t),
                                Argument::Int(touch_id),
                                Argument::Fixed(fixed(x)),
                                Argument::Fixed(fixed(y)),
                            ],
                        ));
                    }
                }
                InputCmd::TouchUp { t, id: touch_id } => {
                    let serial = seat.next_serial();
                    for id in &seat.touches {
                        let _ = handle.send_event(event(
                            id,
                            "up",
                            vec![
                                Argument::Uint(serial),
                                Argument::Uint(t),
                                Argument::Int(touch_id),
                            ],
                        ));
                    }
                }
                InputCmd::TouchFrame => {
                    for id in &seat.touches {
                        let _ = handle.send_event(event(id, "frame", vec![]));
                    }
                }
                InputCmd::TouchCancel => {
                    for id in &seat.touches {
                        let _ = handle.send_event(event(id, "cancel", vec![]));
                    }
                }
            }
        }
    }

    /// The seat's devices are on the reverse master (`wired`), or not: until
    /// they are, the seat's input is held ([`SeatState::hold`]); once they
    /// are, what was held is returned, to go out in order through the normal
    /// path.
    fn set_wired(&mut self, wired: bool) -> VecDeque<InputCmd> {
        let Some(seat) = self.seat.as_mut() else {
            return VecDeque::new();
        };
        if !wired {
            seat.held = true;
            return VecDeque::new();
        }
        seat.held = false;
        seat.overflowed = false;
        let queue = std::mem::take(&mut seat.queue);
        if !queue.is_empty() {
            crate::vlog!(
                "xwayland: the seat's devices are wired: {} held input command(s) sent",
                queue.len()
            );
        }
        queue
    }

    /// [`Seat::barrier`]: a ping after what was sent so far, answered by
    /// Xwayland's pong; false at once when nothing can answer it or the
    /// seat holds its input.
    fn barrier(&mut self, handle: &Handle, reply: mpsc::Sender<bool>) {
        let held = self.seat.as_ref().is_some_and(|s| s.held);
        let Some(wm_base) = self.wm_bases.first().filter(|_| !held) else {
            let _ = reply.send(false);
            return;
        };
        self.ping_serial = self.ping_serial.wrapping_add(1);
        let serial = self.ping_serial;
        let _ = handle.send_event(event(wm_base, "ping", vec![Argument::Uint(serial)]));
        self.pings.push((serial, reply));
    }

    /// mutter's meta_wayland_seat_set_capabilities: nothing when the
    /// capabilities are the same, else every bound wl_seat gets the new
    /// ones. Xwayland then adds, removes or re-enables the seat's devices,
    /// which it puts back on the core pointer, so the seat's input is held
    /// until they are wired again.
    fn set_caps(&mut self, handle: &Handle, caps: u32) {
        let Some(seat) = self.seat.as_mut() else {
            return;
        };
        if caps & !SEAT_CAPS != 0 {
            crate::vlog!(
                "xwayland: the seat offers pointer and touch only, not capabilities {:#x}",
                caps & !SEAT_CAPS
            );
        }
        let caps = caps & SEAT_CAPS;
        if caps == seat.caps {
            return;
        }
        seat.caps = caps;
        for id in &seat.seats {
            let _ = handle.send_event(event(id, "capabilities", vec![Argument::Uint(caps)]));
        }
        seat.held = true;
    }

    /// Makes the seat's globals (once) and returns the wl_seat's registry name.
    fn create_seat(&mut self, handle: &Handle, caps: u32) -> u32 {
        if let Some(seat) = &self.seat {
            return global_name(&seat.seat_global);
        }
        if caps & !SEAT_CAPS != 0 {
            crate::vlog!(
                "xwayland: the seat offers pointer and touch only, not capabilities {:#x}",
                caps & !SEAT_CAPS
            );
        }
        let global: Arc<dyn GlobalHandler<State>> = Arc::new(Global);
        let seat_global = handle.create_global::<State>(&WL_SEAT_INTERFACE, 8, global.clone());
        handle.create_global::<State>(&ZWP_POINTER_GESTURES_V1_INTERFACE, 3, global.clone());
        handle.create_global::<State>(&ZWP_RELATIVE_POINTER_MANAGER_V1_INTERFACE, 1, global);
        let name = global_name(&seat_global);
        self.seat = Some(SeatState {
            seat_global,
            caps: caps & SEAT_CAPS,
            serial: 0,
            focus: None,
            entered: false,
            lent: false,
            other_last: true,
            pointers: Vec::new(),
            touches: Vec::new(),
            swipes: Vec::new(),
            pinches: Vec::new(),
            relative_pointers: Vec::new(),
            seats: Vec::new(),
            held: false,
            queue: VecDeque::new(),
            overflowed: false,
        });
        *self.ctl.seat_name.lock().unwrap() = Some(name);
        name
    }
}

fn monotonic_ms() -> u32 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000) as u32
}

/// The registry name the backend assigned to a global: its internal id.
///
/// `Handle::global_name` is behind wayland-backend's `libwayland_server_1_22`
/// feature, which this crate does not enable; the id is the same value.
fn global_name(id: &GlobalId) -> u32 {
    let debug = format!("{id:?}");
    debug
        .split("id: ")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// An event message by name (the opcode is its index in the interface).
fn event(
    id: &ObjectId,
    name: &str,
    args: Vec<Argument<ObjectId, std::os::fd::RawFd>>,
) -> Message<ObjectId, std::os::fd::RawFd> {
    let iface: &Interface = id.interface();
    let opcode = iface
        .events
        .iter()
        .position(|e| e.name == name)
        .unwrap_or_else(|| panic!("{} has no event {name}", iface.name)) as u16;
    Message {
        sender_id: id.clone(),
        opcode,
        args: args.into_iter().collect(),
    }
}

struct Client(Arc<AtomicBool>);

impl ClientData for Client {
    fn disconnected(&self, _client_id: ClientId, reason: DisconnectReason) {
        crate::vlog!("xwayland: Xwayland left its compositor ({reason:?})");
        self.0.store(false, Ordering::Release);
    }
}

struct Global;

impl GlobalHandler<State> for Global {
    fn bind(
        self: Arc<Self>,
        handle: &Handle,
        data: &mut State,
        _client_id: ClientId,
        _global_id: GlobalId,
        object_id: ObjectId,
    ) -> Arc<dyn ObjectData<State>> {
        if object_id.interface().name == XDG_WM_BASE_INTERFACE.name {
            data.wm_bases.push(object_id.clone());
        }
        if object_id.interface().name == WL_SHM_INTERFACE.name {
            // the two formats every wl_shm has
            for format in [0u32, 1] {
                let _ =
                    handle.send_event(event(&object_id, "format", vec![Argument::Uint(format)]));
            }
        }
        if object_id.interface().name == WL_SEAT_INTERFACE.name
            && let Some(seat) = &mut data.seat
        {
            seat.seats.push(object_id.clone());
            // mutter's order (meta-wayland-seat.c bind): name, then capabilities
            let version = handle
                .object_info(object_id.clone())
                .map(|i| i.version)
                .unwrap_or(1);
            if version >= 2 {
                let name = CString::new("xwlbridge").unwrap();
                let _ = handle.send_event(event(
                    &object_id,
                    "name",
                    vec![Argument::Str(Some(Box::new(name)))],
                ));
            }
            let _ = handle.send_event(event(
                &object_id,
                "capabilities",
                vec![Argument::Uint(seat.caps)],
            ));
        }
        Arc::new(Obj)
    }
}

/// Every object: requests are told apart by interface and request name.
struct Obj;

impl ObjectData<State> for Obj {
    fn request(
        self: Arc<Self>,
        handle: &Handle,
        state: &mut State,
        _client_id: ClientId,
        msg: Message<ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData<State>>> {
        let id = msg.sender_id.clone();
        let iface = id.interface();
        let desc = iface.requests.get(msg.opcode as usize)?;
        let new_id = || {
            msg.args.iter().find_map(|a| match a {
                Argument::NewId(n) => Some(n.clone()),
                _ => None,
            })
        };
        let object = |i: usize| match msg.args.get(i) {
            Some(Argument::Object(o)) if !o.is_null() => Some(o.clone()),
            _ => None,
        };
        match (iface.name, desc.name) {
            ("wl_compositor", "create_surface") => {
                if let Some(s) = new_id() {
                    state.surfaces.insert(s, Surface::default());
                }
            }
            ("wl_surface", "attach") => {
                if let Some(s) = state.surfaces.get_mut(&id) {
                    s.pending_buffer = Some(object(0));
                }
            }
            ("wl_surface", "frame") => {
                if let (Some(cb), Some(s)) = (new_id(), state.surfaces.get_mut(&id)) {
                    s.pending_frames.push(cb);
                }
            }
            ("wl_surface", "commit") => state.commit(handle, &id),
            // a barrier's ping answered: Xwayland has read what came before it
            ("xdg_wm_base", "pong") => {
                if let Some(Argument::Uint(serial)) = msg.args.first()
                    && let Some(i) = state.pings.iter().position(|(s, _)| s == serial)
                {
                    let (_, reply) = state.pings.swap_remove(i);
                    let _ = reply.send(true);
                }
            }
            ("xdg_wm_base", "get_xdg_surface") => {
                if let (Some(xs), Some(surface)) = (new_id(), object(1)) {
                    state.xdg_surfaces.insert(xs, surface);
                }
            }
            ("xdg_surface", "get_toplevel") => {
                if let (Some(top), Some(surface)) = (new_id(), state.xdg_surfaces.get(&id).cloned())
                {
                    state.toplevels.insert(top.clone(), id.clone());
                    if let Some(s) = state.surfaces.get_mut(&surface) {
                        s.toplevel = Some((id.clone(), top));
                    }
                }
            }
            ("xdg_surface", "ack_configure") => {
                if let Some(Argument::Uint(serial)) = msg.args.first()
                    && let Some(&(_, size)) = state.serials.iter().find(|(s, _)| s == serial)
                {
                    *state.ctl.acked.lock().unwrap() = size;
                }
            }
            ("xdg_toplevel", "set_title") => {
                if let Some(Argument::Str(Some(t))) = msg.args.first() {
                    crate::vlog!("xwayland: toplevel title {:?}", t.to_string_lossy());
                }
            }
            ("wl_seat", "get_pointer") => {
                let surface = state.focus_surface();
                if let (Some(p), Some(seat)) = (new_id(), state.seat.as_mut()) {
                    let version = handle.object_info(id.clone()).map_or(1, |i| i.version);
                    seat.pointers.push(Pointer {
                        id: p,
                        version,
                        entered: None,
                        discrete: [(0, 0); 2],
                    });
                    // mutter: a pointer made while its client has the focus
                    // gets the focus's enter at once, and from v5 a frame
                    if let Some(surface) = surface {
                        seat.replay_enter(handle, &surface);
                    }
                }
            }
            ("wl_seat", "get_touch") => {
                if let (Some(t), Some(seat)) = (new_id(), state.seat.as_mut()) {
                    seat.touches.push(t);
                }
            }
            ("wl_seat", "release") => {}
            ("wl_pointer", "set_cursor") => {
                // Xwayland's cursor surface; never one with the toplevel's
                // role (mutter would post a role error; Xwayland never asks)
                if let Some(s) = object(1)
                    && let Some(surf) = state.surfaces.get_mut(&s)
                    && surf.toplevel.is_none()
                {
                    surf.cursor = true;
                }
            }
            ("wl_pointer", "release") => {}
            ("zwp_pointer_gestures_v1", "get_swipe_gesture") => {
                if let (Some(g), Some(pointer), Some(seat)) =
                    (new_id(), object(1), state.seat.as_mut())
                {
                    seat.swipes.push((g, pointer));
                }
            }
            ("zwp_pointer_gestures_v1", "get_pinch_gesture") => {
                if let (Some(g), Some(pointer), Some(seat)) =
                    (new_id(), object(1), state.seat.as_mut())
                {
                    seat.pinches.push((g, pointer));
                }
            }
            // a v3 request (Xwayland binds v1): taken, and never sent anything
            ("zwp_pointer_gestures_v1", "get_hold_gesture") => {}
            ("zwp_pointer_gesture_swipe_v1", "destroy") => {}
            ("zwp_pointer_gesture_pinch_v1", "destroy") => {}
            ("zwp_pointer_gesture_hold_v1", "destroy") => {}
            ("zwp_relative_pointer_manager_v1", "get_relative_pointer") => {
                if let (Some(r), Some(pointer), Some(seat)) =
                    (new_id(), object(1), state.seat.as_mut())
                {
                    seat.relative_pointers.push((r, pointer));
                }
            }
            ("zwp_relative_pointer_v1", "destroy") => {}
            // everything else (shm pools and buffers, regions, damage, titles,
            // size hints, pongs) needs no answer
            _ => {}
        }
        // every request that creates an object gets one of ours
        new_id().map(|_| Arc::new(Obj) as Arc<dyn ObjectData<State>>)
    }

    fn destroyed(
        self: Arc<Self>,
        _handle: &Handle,
        state: &mut State,
        _client_id: ClientId,
        object_id: ObjectId,
    ) {
        match object_id.interface().name {
            "wl_surface" => {
                state.surfaces.remove(&object_id);
            }
            "xdg_surface" => {
                state.xdg_surfaces.remove(&object_id);
                for s in state.surfaces.values_mut() {
                    if s.toplevel.as_ref().is_some_and(|(xs, _)| *xs == object_id) {
                        s.toplevel = None;
                        s.configured = false;
                    }
                }
            }
            "xdg_toplevel" => {
                state.toplevels.remove(&object_id);
                for s in state.surfaces.values_mut() {
                    if s.toplevel.as_ref().is_some_and(|(_, t)| *t == object_id) {
                        s.toplevel = None;
                        s.configured = false;
                    }
                }
            }
            "wl_callback" => state.frames.retain(|(_, cb, _)| *cb != object_id),
            "xdg_wm_base" => state.wm_bases.retain(|id| *id != object_id),
            "wl_seat" => {
                if let Some(seat) = &mut state.seat {
                    seat.seats.retain(|id| *id != object_id);
                }
            }
            "wl_pointer" => {
                if let Some(seat) = &mut state.seat {
                    seat.pointers.retain(|p| p.id != object_id);
                }
            }
            "wl_touch" => {
                if let Some(seat) = &mut state.seat {
                    seat.touches.retain(|id| *id != object_id);
                }
            }
            "zwp_pointer_gesture_swipe_v1" => {
                if let Some(seat) = &mut state.seat {
                    seat.swipes.retain(|(id, _)| *id != object_id);
                }
            }
            "zwp_pointer_gesture_pinch_v1" => {
                if let Some(seat) = &mut state.seat {
                    seat.pinches.retain(|(id, _)| *id != object_id);
                }
            }
            "zwp_relative_pointer_v1" => {
                if let Some(seat) = &mut state.seat {
                    seat.relative_pointers.retain(|(id, _)| *id != object_id);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    //! The compositor driven by a real Wayland client (wayland-client), doing
    //! what a rootful Xwayland does: bind, make a toplevel, wait for its
    //! configure, attach a shm buffer with a frame callback, be resized; and
    //! its seat, wire-exact, and seen by a real Xwayland.
    use super::{Host, InputCmd, Seat};
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};
    use wayland_client::protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface, wl_touch,
    };
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
    use wayland_protocols::wp::pointer_gestures::zv1::client::{
        zwp_pointer_gesture_pinch_v1, zwp_pointer_gesture_swipe_v1, zwp_pointer_gestures_v1,
    };
    use wayland_protocols::wp::relative_pointer::zv1::client::{
        zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
    };
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

    /// A pointer event, as the client sees it.
    #[derive(Debug, PartialEq)]
    enum PointerEvent {
        Enter(f64, f64),
        Leave,
        Motion(u32, f64, f64),
        Button(u32, u32, u32, u32),
        AxisSource(u32),
        Axis(u32, u32, f64),
        Frame,
        AxisValue120(u32, i32),
        AxisDiscrete(u32, i32),
        AxisStop(u32, u32),
    }

    /// A touch event, as the client sees it.
    #[derive(Debug, PartialEq)]
    enum TouchEvent {
        Down(i32, f64, f64),
        Motion(i32, f64, f64),
        Up(i32),
        Frame,
        Cancel,
    }

    /// A swipe gesture event, as the client sees it.
    #[derive(Debug, PartialEq)]
    enum SwipeEvent {
        Begin(u32),
        Update(f64, f64),
        End(bool),
    }

    /// A pinch gesture event, as the client sees it.
    #[derive(Debug, PartialEq)]
    enum PinchEvent {
        Begin(u32),
        Update(f64, f64, f64, f64),
        End(bool),
    }

    #[derive(Default)]
    struct T {
        globals: Vec<String>,
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        wm: Option<xdg_wm_base::XdgWmBase>,
        formats: Vec<u32>,
        toplevel_sizes: Vec<(i32, i32, Vec<u8>)>,
        serials: Vec<u32>,
        released: u32,
        frame_done: Option<Instant>,
        /// The version to bind wl_seat at.
        seat_version: u32,
        seat: Option<wl_seat::WlSeat>,
        seat_registry_name: Option<u32>,
        /// wl_seat's events, by name, in order.
        seat_events: Vec<&'static str>,
        seat_name: String,
        capabilities: u32,
        pointer_events: Vec<PointerEvent>,
        /// The surface of the last wl_pointer.enter.
        entered_surface: Option<wl_surface::WlSurface>,
        /// Every seat event that carries a serial, with it, in order.
        serial_events: Vec<(&'static str, u32)>,
        touch_events: Vec<TouchEvent>,
        gestures: Option<zwp_pointer_gestures_v1::ZwpPointerGesturesV1>,
        swipe_events: Vec<SwipeEvent>,
        pinch_events: Vec<PinchEvent>,
        relative_manager: Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
        /// (utime_hi, utime_lo, dx, dy, dx_unaccel, dy_unaccel)
        relative_events: Vec<(u32, u32, f64, f64, f64, f64)>,
        /// xdg_wm_base pings, not answered unless a test does.
        pings: Vec<u32>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for T {
        fn event(
            t: &mut Self,
            reg: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" => t.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                    "wl_shm" => t.shm = Some(reg.bind(name, 1, qh, ())),
                    "xdg_wm_base" => t.wm = Some(reg.bind(name, 1, qh, ())),
                    "wl_seat" => {
                        let v = version.min(t.seat_version.max(1));
                        t.seat = Some(reg.bind(name, v, qh, ()));
                        t.seat_registry_name = Some(name);
                    }
                    "zwp_pointer_gestures_v1" => {
                        // as Xwayland binds it
                        t.gestures = Some(reg.bind(name, 1, qh, ()));
                    }
                    "zwp_relative_pointer_manager_v1" => {
                        t.relative_manager = Some(reg.bind(name, 1, qh, ()));
                    }
                    _ => {}
                }
                t.globals.push(interface);
            }
        }
    }
    impl Dispatch<wl_shm::WlShm, ()> for T {
        fn event(
            t: &mut Self,
            _: &wl_shm::WlShm,
            e: wl_shm::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_shm::Event::Format { format } = e {
                t.formats.push(u32::from(format));
            }
        }
    }
    impl Dispatch<wl_buffer::WlBuffer, ()> for T {
        fn event(
            t: &mut Self,
            _: &wl_buffer::WlBuffer,
            e: wl_buffer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_buffer::Event::Release = e {
                t.released += 1;
            }
        }
    }
    impl Dispatch<wl_callback::WlCallback, ()> for T {
        fn event(
            t: &mut Self,
            _: &wl_callback::WlCallback,
            e: wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_callback::Event::Done { .. } = e {
                t.frame_done = Some(Instant::now());
            }
        }
    }
    impl Dispatch<xdg_surface::XdgSurface, ()> for T {
        fn event(
            t: &mut Self,
            s: &xdg_surface::XdgSurface,
            e: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = e {
                s.ack_configure(serial);
                t.serials.push(serial);
            }
        }
    }
    impl Dispatch<xdg_toplevel::XdgToplevel, ()> for T {
        fn event(
            t: &mut Self,
            _: &xdg_toplevel::XdgToplevel,
            e: xdg_toplevel::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } = e
            {
                t.toplevel_sizes.push((width, height, states));
            }
        }
    }
    impl Dispatch<wl_seat::WlSeat, ()> for T {
        fn event(
            t: &mut Self,
            _: &wl_seat::WlSeat,
            e: wl_seat::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match e {
                wl_seat::Event::Capabilities { capabilities } => {
                    t.seat_events.push("capabilities");
                    t.capabilities = match capabilities {
                        wayland_client::WEnum::Value(c) => c.bits(),
                        wayland_client::WEnum::Unknown(v) => v,
                    };
                }
                wl_seat::Event::Name { name } => {
                    t.seat_events.push("name");
                    t.seat_name = name;
                }
                _ => {}
            }
        }
    }
    /// An enum argument as its value.
    fn value<E: Into<u32>>(e: wayland_client::WEnum<E>) -> u32 {
        match e {
            wayland_client::WEnum::Value(v) => v.into(),
            wayland_client::WEnum::Unknown(v) => v,
        }
    }
    impl Dispatch<wl_pointer::WlPointer, ()> for T {
        fn event(
            t: &mut Self,
            _: &wl_pointer::WlPointer,
            e: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let ev = match e {
                wl_pointer::Event::Enter {
                    serial,
                    surface,
                    surface_x,
                    surface_y,
                } => {
                    t.serial_events.push(("enter", serial));
                    t.entered_surface = Some(surface);
                    PointerEvent::Enter(surface_x, surface_y)
                }
                wl_pointer::Event::Leave { serial, .. } => {
                    t.serial_events.push(("leave", serial));
                    PointerEvent::Leave
                }
                wl_pointer::Event::Motion {
                    time,
                    surface_x,
                    surface_y,
                } => PointerEvent::Motion(time, surface_x, surface_y),
                wl_pointer::Event::Button {
                    serial,
                    time,
                    button,
                    state,
                } => {
                    t.serial_events.push(("button", serial));
                    PointerEvent::Button(serial, time, button, value(state))
                }
                wl_pointer::Event::Axis {
                    time,
                    axis,
                    value: v,
                } => PointerEvent::Axis(time, value(axis), v),
                wl_pointer::Event::Frame => PointerEvent::Frame,
                wl_pointer::Event::AxisSource { axis_source } => {
                    PointerEvent::AxisSource(value(axis_source))
                }
                wl_pointer::Event::AxisStop { time, axis } => {
                    PointerEvent::AxisStop(time, value(axis))
                }
                wl_pointer::Event::AxisDiscrete { axis, discrete } => {
                    PointerEvent::AxisDiscrete(value(axis), discrete)
                }
                wl_pointer::Event::AxisValue120 { axis, value120 } => {
                    PointerEvent::AxisValue120(value(axis), value120)
                }
                e => panic!("unexpected {e:?}"),
            };
            t.pointer_events.push(ev);
        }
    }
    impl Dispatch<wl_touch::WlTouch, ()> for T {
        fn event(
            t: &mut Self,
            _: &wl_touch::WlTouch,
            e: wl_touch::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match e {
                wl_touch::Event::Down {
                    serial, id, x, y, ..
                } => {
                    t.serial_events.push(("touch down", serial));
                    t.touch_events.push(TouchEvent::Down(id, x, y));
                }
                wl_touch::Event::Motion { id, x, y, .. } => {
                    t.touch_events.push(TouchEvent::Motion(id, x, y));
                }
                wl_touch::Event::Up { serial, id, .. } => {
                    t.serial_events.push(("touch up", serial));
                    t.touch_events.push(TouchEvent::Up(id));
                }
                wl_touch::Event::Frame => t.touch_events.push(TouchEvent::Frame),
                wl_touch::Event::Cancel => t.touch_events.push(TouchEvent::Cancel),
                e => panic!("unexpected {e:?}"),
            }
        }
    }
    impl Dispatch<zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1, ()> for T {
        fn event(
            t: &mut Self,
            _: &zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1,
            e: zwp_pointer_gesture_swipe_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match e {
                zwp_pointer_gesture_swipe_v1::Event::Begin {
                    serial, fingers, ..
                } => {
                    t.serial_events.push(("swipe begin", serial));
                    t.swipe_events.push(SwipeEvent::Begin(fingers));
                }
                zwp_pointer_gesture_swipe_v1::Event::Update { dx, dy, .. } => {
                    t.swipe_events.push(SwipeEvent::Update(dx, dy));
                }
                zwp_pointer_gesture_swipe_v1::Event::End {
                    serial, cancelled, ..
                } => {
                    t.serial_events.push(("swipe end", serial));
                    t.swipe_events.push(SwipeEvent::End(cancelled != 0));
                }
                e => panic!("unexpected {e:?}"),
            }
        }
    }
    impl Dispatch<zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1, ()> for T {
        fn event(
            t: &mut Self,
            _: &zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1,
            e: zwp_pointer_gesture_pinch_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match e {
                zwp_pointer_gesture_pinch_v1::Event::Begin {
                    serial, fingers, ..
                } => {
                    t.serial_events.push(("pinch begin", serial));
                    t.pinch_events.push(PinchEvent::Begin(fingers));
                }
                zwp_pointer_gesture_pinch_v1::Event::Update {
                    dx,
                    dy,
                    scale,
                    rotation,
                    ..
                } => {
                    t.pinch_events
                        .push(PinchEvent::Update(dx, dy, scale, rotation));
                }
                zwp_pointer_gesture_pinch_v1::Event::End {
                    serial, cancelled, ..
                } => {
                    t.serial_events.push(("pinch end", serial));
                    t.pinch_events.push(PinchEvent::End(cancelled != 0));
                }
                e => panic!("unexpected {e:?}"),
            }
        }
    }
    impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for T {
        fn event(
            t: &mut Self,
            _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
            e: zwp_relative_pointer_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zwp_relative_pointer_v1::Event::RelativeMotion {
                utime_hi,
                utime_lo,
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
            } = e
            {
                t.relative_events
                    .push((utime_hi, utime_lo, dx, dy, dx_unaccel, dy_unaccel));
            }
        }
    }
    delegate_noop!(T: ignore wl_compositor::WlCompositor);
    delegate_noop!(T: ignore wl_surface::WlSurface);
    delegate_noop!(T: ignore wl_shm_pool::WlShmPool);
    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for T {
        fn event(
            t: &mut Self,
            _: &xdg_wm_base::XdgWmBase,
            e: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = e {
                t.pings.push(serial);
            }
        }
    }
    delegate_noop!(T: ignore zwp_pointer_gestures_v1::ZwpPointerGesturesV1);
    delegate_noop!(T: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);

    /// A client of a new compositor whose seat was made first, as the
    /// router will make it, binding wl_seat at `seat_version`: the
    /// globals bound and the seat's name and capabilities in.
    struct Seated {
        host: Host,
        seat: super::Seat,
        queue: EventQueue<T>,
        qh: QueueHandle<T>,
        t: T,
        conn: Connection,
    }

    // a client of our own compositor (Xwayland's side): no mutter there
    #[allow(clippy::disallowed_methods)]
    impl Seated {
        fn new(seat_version: u32) -> Seated {
            Self::with(seat_version, |_| {})
        }

        /// Also runs `before` on the seat before the client connects.
        fn with(seat_version: u32, before: impl FnOnce(&super::Seat)) -> Seated {
            let (host, fd) = Host::start(800, 600).unwrap();
            let seat = host.seat();
            seat.create_seat(5).expect("the seat is created");
            before(&seat);
            assert!(seat.sync(), "the compositor runs");
            let conn = Connection::from_socket(UnixStream::from(fd)).unwrap();
            let queue = conn.new_event_queue::<T>();
            let qh = queue.handle();
            let mut s = Seated {
                host,
                seat,
                queue,
                qh,
                t: T {
                    seat_version,
                    ..Default::default()
                },
                conn,
            };
            s.conn.display().get_registry(&s.qh, ());
            // the binds go out after the first one's sync: the second sees
            // their answers
            s.roundtrip();
            s.roundtrip();
            assert_eq!(s.t.capabilities, 5, "the seat is bound");
            s
        }

        /// The seat's queued commands handled (what they send goes out
        /// before the sync's answer), then a roundtrip.
        fn roundtrip(&mut self) {
            assert!(self.seat.sync(), "the compositor runs");
            self.queue.roundtrip(&mut self.t).unwrap();
        }

        /// A new wl_surface.
        fn surface(&self) -> wl_surface::WlSurface {
            self.t
                .compositor
                .as_ref()
                .unwrap()
                .create_surface(&self.qh, ())
        }

        /// The X screen's toplevel, committed and configured.
        fn toplevel(&mut self) -> (wl_surface::WlSurface, xdg_toplevel::XdgToplevel) {
            let surface = self.surface();
            let xs = self
                .t
                .wm
                .as_ref()
                .unwrap()
                .get_xdg_surface(&surface, &self.qh, ());
            let top = xs.get_toplevel(&self.qh, ());
            surface.commit();
            self.roundtrip();
            assert_eq!(self.t.toplevel_sizes.len(), 1, "configured");
            (surface, top)
        }

        fn pointer(&mut self) -> wl_pointer::WlPointer {
            self.t.seat.as_ref().unwrap().get_pointer(&self.qh, ())
        }

        /// A wl_shm buffer of `w`x`h`.
        fn buffer(&self, w: i32, h: i32) -> wl_buffer::WlBuffer {
            let len = w * h * 4;
            let mfd = unsafe { libc::memfd_create(c"wlhost-test".as_ptr(), libc::MFD_CLOEXEC) };
            assert!(mfd >= 0);
            let mfd = unsafe { OwnedFd::from_raw_fd(mfd) };
            assert_eq!(
                unsafe { libc::ftruncate(std::os::fd::AsRawFd::as_raw_fd(&mfd), i64::from(len)) },
                0
            );
            let pool = self
                .t
                .shm
                .as_ref()
                .unwrap()
                .create_pool(mfd.as_fd(), len, &self.qh, ());
            pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &self.qh, ())
        }

        /// Roundtrips until `t.frame_done` (2 s at most).
        fn wait_frame_done(&mut self) {
            let start = Instant::now();
            while self.t.frame_done.is_none() && start.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(2));
                self.roundtrip();
            }
        }
    }

    /// `n`/256: a wl_fixed as a double, exactly.
    fn f(n: i32) -> f64 {
        f64::from(n) / 256.0
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // Xwayland's side of our own compositor: no mutter there
    fn a_rootful_xwayland_session() {
        let (host, fd) = Host::start(800, 600).unwrap();
        let resizer = host.resizer();
        let conn = Connection::from_socket(UnixStream::from(fd)).unwrap();
        let mut queue = conn.new_event_queue::<T>();
        let qh = queue.handle();
        let mut t = T::default();
        conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut t).unwrap();
        // what a rootful Xwayland needs, and nothing that reaches anything else
        let mut g = t.globals.clone();
        g.sort();
        assert_eq!(g, ["wl_compositor", "wl_shm", "xdg_wm_base"]);
        queue.roundtrip(&mut t).unwrap();
        assert_eq!(t.formats, [0, 1], "argb8888 and xrgb8888");

        // the toplevel is configured at the size asked for, activated, on its first commit
        let surface = t.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xs = t.wm.as_ref().unwrap().get_xdg_surface(&surface, &qh, ());
        let _top = xs.get_toplevel(&qh, ());
        surface.commit();
        queue.roundtrip(&mut t).unwrap();
        assert_eq!(t.toplevel_sizes.len(), 1);
        assert_eq!((t.toplevel_sizes[0].0, t.toplevel_sizes[0].1), (800, 600));
        assert_eq!(t.toplevel_sizes[0].2, 4u32.to_ne_bytes(), "activated");
        queue.roundtrip(&mut t).unwrap();
        assert_eq!(resizer.acked(), (800, 600));

        // a committed buffer comes back at once; its frame callback ~16 ms later
        let len = 800 * 600 * 4;
        let mfd = unsafe { libc::memfd_create(c"wlhost-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(mfd >= 0);
        let mfd = unsafe { OwnedFd::from_raw_fd(mfd) };
        assert_eq!(
            unsafe { libc::ftruncate(std::os::fd::AsRawFd::as_raw_fd(&mfd), len as i64) },
            0
        );
        let pool = t
            .shm
            .as_ref()
            .unwrap()
            .create_pool(mfd.as_fd(), len, &qh, ());
        let buffer = pool.create_buffer(0, 800, 600, 3200, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 800, 600);
        surface.frame(&qh, ());
        let committed = Instant::now();
        surface.commit();
        queue.roundtrip(&mut t).unwrap();
        assert_eq!(t.released, 1, "released on commit");
        while t.frame_done.is_none() && committed.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(2));
            queue.roundtrip(&mut t).unwrap();
        }
        let waited = t.frame_done.expect("frame callback answered") - committed;
        assert!(
            waited >= Duration::from_millis(15) && waited < Duration::from_millis(500),
            "{waited:?}"
        );

        // a resize is a new configure, at the new size
        resizer.resize(1024, 768);
        let start = Instant::now();
        while t.toplevel_sizes.len() < 2 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(2));
            queue.roundtrip(&mut t).unwrap();
        }
        assert_eq!((t.toplevel_sizes[1].0, t.toplevel_sizes[1].1), (1024, 768));
        queue.roundtrip(&mut t).unwrap();
        assert_eq!(resizer.acked(), (1024, 768));
        let (commits, frames, configures) = resizer.stats();
        assert_eq!((commits, frames, configures), (2, 1, 2));

        // the client going away is noticed
        assert!(resizer.connected());
        drop(queue);
        drop(conn);
        let start = Instant::now();
        while resizer.connected() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!resizer.connected());
        drop(host);
    }

    /// A request longer than 4096 bytes ends the client's connection on a
    /// compositor with libwayland's limit (this one is wayland-backend's
    /// server, with its default 4096-byte buffer; GNOME Shell's is
    /// run_titles.sh): a 4096-byte Latin-1 X title sent whole did that to every
    /// shown window. Through the bridge's sender the same title is a request of
    /// exactly 4096 bytes, and the connection lives.
    #[test]
    #[allow(clippy::disallowed_methods)] // the unguarded request is what is measured
    fn a_title_longer_than_one_request_ends_the_connection_unless_it_is_cut() {
        let (host, fd) = Host::start(800, 600).unwrap();
        let resizer = host.resizer();
        let conn = Connection::from_socket(UnixStream::from(fd)).unwrap();
        let mut queue = conn.new_event_queue::<T>();
        let qh = queue.handle();
        let mut t = T::default();
        conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut t).unwrap();
        let surface = t.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xs = t.wm.as_ref().unwrap().get_xdg_surface(&surface, &qh, ());
        let top = xs.get_toplevel(&qh, ());
        let title = "\u{e9}".repeat(4096);
        super::super::reverse::send_title(&top, &title);
        queue
            .roundtrip(&mut t)
            .expect("a request of 4096 bytes is taken");
        assert!(resizer.connected());
        // the same title whole: 8208 bytes
        top.set_title(title);
        assert!(
            queue.roundtrip(&mut t).is_err(),
            "the compositor closes the connection"
        );
        let start = Instant::now();
        while resizer.connected() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!resizer.connected());
        drop(host);
    }

    /// (a) The seat's globals are created lazily: the forward-only engine
    /// keeps the three globals it had (a_rootful_xwayland_session), and
    /// `CreateSeat` adds the seat's three, once. The wl_seat's registry name
    /// is the one returned; it is "xwlbridge", sent before the capabilities
    /// as mutter does, and they are pointer and touch only, never a keyboard.
    #[test]
    fn a_seat_is_lazy() {
        let (host, fd) = Host::start(800, 600).unwrap();
        let conn = Connection::from_socket(UnixStream::from(fd)).unwrap();
        let mut queue = conn.new_event_queue::<T>();
        let qh = queue.handle();
        let mut t = T {
            seat_version: 8,
            ..Default::default()
        };
        conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut t).unwrap();
        let mut g = t.globals.clone();
        g.sort();
        assert_eq!(g, ["wl_compositor", "wl_shm", "xdg_wm_base"]);
        // pointer | keyboard | touch
        let name = host
            .seat()
            .create_seat(1 | 2 | 4)
            .expect("the seat is created");
        assert_eq!(host.seat().create_seat(5), Some(name), "made once");
        queue.roundtrip(&mut t).unwrap();
        // the seat's name and capabilities answer the bind sent after the
        // first roundtrip's sync
        queue.roundtrip(&mut t).unwrap();
        let mut g = t.globals.clone();
        g.sort();
        assert_eq!(
            g,
            [
                "wl_compositor",
                "wl_seat",
                "wl_shm",
                "xdg_wm_base",
                "zwp_pointer_gestures_v1",
                "zwp_relative_pointer_manager_v1"
            ]
        );
        assert_eq!(t.seat_registry_name, Some(name));
        assert_eq!(t.seat_events, ["name", "capabilities"]);
        assert_eq!(t.seat_name, "xwlbridge");
        assert_eq!(t.capabilities, 5, "pointer and touch, no keyboard");
        drop(host);
    }

    /// The scroll frames of test (b): a finger scroll, a value120 step, its
    /// stop.
    fn scroll(seat: &super::Seat) {
        seat.axis_source(1);
        seat.axis(0, 0, 10.0);
        seat.frame();
        seat.axis_value120(0, 60);
        seat.axis(0, 0, 5.0);
        seat.frame();
        seat.axis_stop(0, 0);
    }

    /// A pointer with the toplevel's enter at (1, 2), its events cleared.
    fn entered(s: &mut Seated) -> wl_pointer::WlPointer {
        s.toplevel();
        let pointer = s.pointer();
        s.roundtrip();
        s.seat.enter(1.0, 2.0);
        s.seat.frame();
        s.roundtrip();
        let mut want = vec![PointerEvent::Enter(1.0, 2.0)];
        if pointer.version() >= 5 {
            want.push(PointerEvent::Frame);
        }
        assert_eq!(s.t.pointer_events, want);
        s.t.pointer_events.clear();
        pointer
    }

    /// (b) A v8 pointer gets the scroll frames exactly as scripted.
    #[test]
    fn a_pointer_axis_events_are_versioned() {
        let mut s = Seated::new(8);
        let _pointer = entered(&mut s);
        scroll(&s.seat);
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [
                PointerEvent::AxisSource(1),
                PointerEvent::Axis(0, 0, 10.0),
                PointerEvent::Frame,
                PointerEvent::AxisValue120(0, 60),
                PointerEvent::Axis(0, 0, 5.0),
                PointerEvent::Frame,
                PointerEvent::AxisStop(0, 0),
            ]
        );
    }

    /// (b) A v5 pointer gets axis_discrete instead of axis_value120, from
    /// mutter's value120 accumulator: a step of the sign of the scroll once
    /// half a detent has built up, reset when the direction turns, one step
    /// at a time, never a zero step; per axis.
    #[test]
    fn a_v5_pointer_gets_axis_discrete() {
        let mut s = Seated::new(5);
        let _pointer = entered(&mut s);
        for (v120, step) in [
            (30, None),
            (30, Some(1)),
            (60, None),
            (-30, None),
            (-30, Some(-1)),
            (240, Some(1)),
            (120, Some(1)),
        ] {
            s.seat.axis_value120(0, v120);
            s.roundtrip();
            let want: Vec<PointerEvent> = step
                .map(|d| PointerEvent::AxisDiscrete(0, d))
                .into_iter()
                .collect();
            assert_eq!(s.t.pointer_events, want, "after value120 {v120}");
            s.t.pointer_events.clear();
        }
        // test (b)'s frames: value120 60 reaches half a detent
        scroll(&s.seat);
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [
                PointerEvent::AxisSource(1),
                PointerEvent::Axis(0, 0, 10.0),
                PointerEvent::Frame,
                PointerEvent::AxisDiscrete(0, 1),
                PointerEvent::Axis(0, 0, 5.0),
                PointerEvent::Frame,
                PointerEvent::AxisStop(0, 0),
            ]
        );
        s.t.pointer_events.clear();
        // the horizontal axis has its own: vertical is at -60 now
        s.seat.axis_value120(1, 60);
        s.roundtrip();
        assert_eq!(s.t.pointer_events, [PointerEvent::AxisDiscrete(1, 1)]);
    }

    /// A v4 pointer (no axis_source, axis_discrete, axis_stop or frame yet)
    /// gets, of test (b)'s frames after its enter, only the two axis events;
    /// and a v4 pointer made while focused gets its enter with no frame.
    #[test]
    fn a_v4_pointer_gets_only_what_v4_has() {
        let mut s = Seated::new(4);
        let _pointer = entered(&mut s);
        scroll(&s.seat);
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [
                PointerEvent::Axis(0, 0, 10.0),
                PointerEvent::Axis(0, 0, 5.0),
            ]
        );
        s.t.pointer_events.clear();
        let _second = s.pointer();
        s.roundtrip();
        assert_eq!(s.t.pointer_events, [PointerEvent::Enter(1.0, 2.0)]);
    }

    /// Enter, motion and axis values as libwayland's wl_fixed_from_double
    /// makes them (rounded half away from zero), not truncated.
    #[test]
    fn a_pointer_value_is_rounded_to_wl_fixed() {
        let mut s = Seated::new(8);
        s.toplevel();
        let _pointer = s.pointer();
        s.roundtrip();
        s.seat.enter(0.1, 2.0 / 3.0);
        s.seat.motion(1, 1.0 / 512.0, -0.1);
        s.seat.axis(2, 0, -2.0 / 3.0);
        s.seat.axis(3, 1, -1.0 / 512.0);
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [
                PointerEvent::Enter(f(26), f(171)),
                PointerEvent::Motion(1, f(1), f(-26)),
                PointerEvent::Axis(2, 0, f(-171)),
                PointerEvent::Axis(3, 1, f(-1)),
            ]
        );
    }

    /// (c) Swipe and pinch begin/update/end, the values as libwayland rounds
    /// them to wl_fixed (pinch scale absolute, rotation a delta).
    #[test]
    fn a_swipe_and_pinch_are_wl_fixed_exact() {
        let mut s = Seated::new(8);
        let pointer = entered(&mut s);
        let gestures = s.t.gestures.clone().unwrap();
        let _swipe = gestures.get_swipe_gesture(&pointer, &s.qh, ());
        let _pinch = gestures.get_pinch_gesture(&pointer, &s.qh, ());
        s.roundtrip();
        s.seat.swipe_begin(1, 3);
        s.seat.swipe_update(2, 12.5, -3.25);
        s.seat.swipe_update(3, 0.1, -0.1);
        s.seat.swipe_update(4, 2.0 / 3.0, -2.0 / 3.0);
        s.seat.swipe_end(5, false);
        s.seat.pinch_begin(6, 2);
        s.seat.pinch_update(7, 1.5, 2.5, 3.0, 45.0);
        s.seat
            .pinch_update(8, 1.0 / 512.0, -1.0 / 512.0, 0.1, -2.0 / 3.0);
        s.seat.pinch_end(9, true);
        s.roundtrip();
        assert_eq!(
            s.t.swipe_events,
            [
                SwipeEvent::Begin(3),
                SwipeEvent::Update(12.5, -3.25),
                SwipeEvent::Update(f(26), f(-26)),
                SwipeEvent::Update(f(171), f(-171)),
                SwipeEvent::End(false),
            ]
        );
        assert_eq!(
            s.t.pinch_events,
            [
                PinchEvent::Begin(2),
                PinchEvent::Update(1.5, 2.5, 3.0, 45.0),
                PinchEvent::Update(f(1), f(-1), f(26), f(-171)),
                PinchEvent::End(true),
            ]
        );
    }

    /// (d) Touch down/motion/up/frame/cancel ids and positions (rounded to
    /// wl_fixed as libwayland does).
    #[test]
    fn a_touch_sequence_is_routed() {
        let mut s = Seated::new(8);
        s.toplevel();
        let _touch = s.t.seat.as_ref().unwrap().get_touch(&s.qh, ());
        s.roundtrip();
        s.seat.touch_down(1, 0, 10.0, 20.0);
        s.seat.touch_motion(2, 0, 0.1, 2.0 / 3.0);
        s.seat.touch_frame();
        s.seat.touch_up(3, 0);
        s.seat.touch_frame();
        s.seat.touch_down(4, 1, -1.0 / 512.0, -0.1);
        s.seat.touch_cancel();
        s.roundtrip();
        assert_eq!(
            s.t.touch_events,
            [
                TouchEvent::Down(0, 10.0, 20.0),
                TouchEvent::Motion(0, f(26), f(171)),
                TouchEvent::Frame,
                TouchEvent::Up(0),
                TouchEvent::Frame,
                TouchEvent::Down(1, f(-1), f(-26)),
                TouchEvent::Cancel,
            ]
        );
    }

    /// (e) Xwayland's cursor surface, committed with a buffer and a frame
    /// callback: the callback is answered on the frame clock (Xwayland defers
    /// every later cursor change while one is pending) and the buffer
    /// released, while the X screen's commit, frame and configure counters
    /// do not move. set_cursor on the toplevel's own surface is ignored.
    #[test]
    fn a_cursor_surface_does_not_disturb_the_toplevel() {
        let mut s = Seated::new(8);
        let pointer = entered(&mut s);
        let surface = s.t.entered_surface.clone().unwrap();
        let serial = s.t.serial_events[0].1;
        let resizer = s.host.resizer();
        let before = resizer.stats();
        let cursor = s.surface();
        pointer.set_cursor(serial, Some(&cursor), 0, 0);
        cursor.attach(Some(&s.buffer(24, 24)), 0, 0);
        cursor.damage_buffer(0, 0, 24, 24);
        cursor.frame(&s.qh, ());
        cursor.commit();
        s.wait_frame_done();
        assert!(
            s.t.frame_done.is_some(),
            "the cursor's frame callback is answered"
        );
        assert_eq!(s.t.released, 1, "the cursor's buffer is released");
        assert_eq!(resizer.stats(), before, "the X screen's counters");
        assert_eq!(resizer.cursor_frames(), 1);
        // the toplevel's own surface is never taken for a cursor
        s.t.frame_done = None;
        pointer.set_cursor(serial, Some(&surface), 0, 0);
        surface.frame(&s.qh, ());
        surface.commit();
        s.wait_frame_done();
        assert!(s.t.frame_done.is_some());
        let (commits, frames, configures) = before;
        assert_eq!(resizer.stats(), (commits + 1, frames + 1, configures));
        assert_eq!(resizer.cursor_frames(), 1);
    }

    /// Item 3 (i): an enter sent before Xwayland even binds the seat. A
    /// pointer made once the toplevel is configured gets it at once, with a
    /// frame, the focus's serial and position, on the toplevel; motion and a
    /// button follow, the button with a later serial.
    #[test]
    fn a_pointer_made_after_the_enter_gets_it_at_once() {
        let mut s = Seated::with(8, |seat| seat.enter(100.5, 200.25));
        let (surface, _top) = s.toplevel();
        let _pointer = s.pointer();
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [PointerEvent::Enter(100.5, 200.25), PointerEvent::Frame]
        );
        assert_eq!(s.t.entered_surface.as_ref(), Some(&surface));
        let enter = match s.t.serial_events[..] {
            [("enter", n)] => n,
            ref other => panic!("{other:?}"),
        };
        s.t.pointer_events.clear();
        s.seat.motion(5, 101.0, 201.0);
        s.seat.frame();
        s.seat.button(6, 0x110, true);
        s.seat.frame();
        s.roundtrip();
        let button = s.t.serial_events[1].1;
        assert!(button > enter, "{:?}", s.t.serial_events);
        assert_eq!(
            s.t.pointer_events,
            [
                PointerEvent::Motion(5, 101.0, 201.0),
                PointerEvent::Frame,
                PointerEvent::Button(button, 6, 0x110, 1),
                PointerEvent::Frame,
            ]
        );
    }

    /// Item 3 (ii): before any enter no pointer event goes anywhere: not to a
    /// bound pointer, its relative pointer or its swipe. After the enter the
    /// same commands do.
    #[test]
    fn a_pointer_event_waits_for_an_enter() {
        let mut s = Seated::new(8);
        s.toplevel();
        let pointer = s.pointer();
        let relative = s.t.relative_manager.clone().unwrap();
        let _relative = relative.get_relative_pointer(&pointer, &s.qh, ());
        let gestures = s.t.gestures.clone().unwrap();
        let _swipe = gestures.get_swipe_gesture(&pointer, &s.qh, ());
        s.roundtrip();
        let commands = |seat: &super::Seat| {
            seat.motion(1, 5.0, 6.0);
            seat.button(2, 0x110, true);
            seat.axis(3, 0, 10.0);
            seat.frame();
            seat.relative(4, 1.0, 1.0, 1.0, 1.0);
            seat.swipe_begin(5, 3);
        };
        commands(&s.seat);
        s.roundtrip();
        assert!(s.t.pointer_events.is_empty(), "{:?}", s.t.pointer_events);
        assert!(s.t.relative_events.is_empty(), "{:?}", s.t.relative_events);
        assert!(s.t.swipe_events.is_empty(), "{:?}", s.t.swipe_events);
        assert!(s.t.serial_events.is_empty(), "{:?}", s.t.serial_events);
        s.seat.enter(5.0, 6.0);
        commands(&s.seat);
        s.roundtrip();
        let button = s.t.serial_events[1].1;
        assert_eq!(
            s.t.pointer_events,
            [
                PointerEvent::Enter(5.0, 6.0),
                PointerEvent::Motion(1, 5.0, 6.0),
                PointerEvent::Button(button, 2, 0x110, 1),
                PointerEvent::Axis(3, 0, 10.0),
                PointerEvent::Frame,
            ]
        );
        assert_eq!(s.t.relative_events, [(0, 4, 1.0, 1.0, 1.0, 1.0)]);
        assert_eq!(s.t.swipe_events, [SwipeEvent::Begin(3)]);
    }

    /// C3 (iii), the order a rootful Xwayland uses: its pointer exists before
    /// its root window's toplevel. An enter, a motion and a button then reach
    /// nothing; the toplevel's first configure brings the enter, at the
    /// pointer's last position (mutter enters at the current position), and
    /// a frame; the next motion arrives.
    #[test]
    fn a_pointer_made_before_the_toplevel_is_entered_on_its_first_configure() {
        let mut s = Seated::new(8);
        let _pointer = s.pointer();
        s.roundtrip();
        s.seat.enter(100.5, 200.25);
        s.seat.frame();
        s.seat.motion(5, 110.25, 220.5);
        s.seat.frame();
        s.seat.button(6, 0x110, true);
        s.seat.frame();
        s.roundtrip();
        assert!(s.t.pointer_events.is_empty(), "{:?}", s.t.pointer_events);
        let (surface, _top) = s.toplevel();
        assert_eq!(
            s.t.pointer_events,
            [PointerEvent::Enter(110.25, 220.5), PointerEvent::Frame]
        );
        assert_eq!(s.t.entered_surface.as_ref(), Some(&surface));
        s.t.pointer_events.clear();
        s.seat.motion(7, 111.0, 221.0);
        s.seat.frame();
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [PointerEvent::Motion(7, 111.0, 221.0), PointerEvent::Frame]
        );
    }

    /// M3: a motion to where the last motion went is not sent (mutter's
    /// last_rel_x/y), though its frame is; the first one after an enter is,
    /// and the first one after `forget_motion` (XTest moved the pointer).
    #[test]
    fn a_motion_to_the_same_place_is_not_sent_again() {
        let mut s = Seated::new(8);
        let _pointer = entered(&mut s);
        for (t, x) in [(1, 1.0), (2, 1.0), (3, 11.0)] {
            s.seat.motion(t, x, 2.0);
            s.seat.frame();
        }
        s.seat.forget_motion();
        s.seat.motion(4, 11.0, 2.0);
        s.seat.frame();
        s.seat.motion(5, 11.0, 2.0);
        s.seat.frame();
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [
                PointerEvent::Motion(1, 1.0, 2.0),
                PointerEvent::Frame,
                PointerEvent::Frame,
                PointerEvent::Motion(3, 11.0, 2.0),
                PointerEvent::Frame,
                PointerEvent::Motion(4, 11.0, 2.0),
                PointerEvent::Frame,
                PointerEvent::Frame,
            ]
        );
    }

    /// The bridge's own XTest clicks have the pointer on the X screen for
    /// their length: entered where they ask while the desktop's is off it,
    /// and left after them; nothing while it is on it. A desktop's pointer
    /// that comes in meanwhile moves there and stays.
    #[test]
    fn a_lent_pointer_is_on_the_screen_until_it_is_taken_back() {
        let mut s = Seated::new(8);
        let _pointer = entered(&mut s);
        let seat = s.seat.clone();
        let lend = |s: &mut Seated, f: &dyn Fn(&Seat)| {
            s.t.pointer_events.clear();
            seat.send(InputCmd::Lend { x: 7.0, y: 8.0 });
            f(&seat);
            seat.send(InputCmd::TakeBack);
            s.roundtrip();
            std::mem::take(&mut s.t.pointer_events)
        };
        assert_eq!(lend(&mut s, &|_| ()), [], "on it already");
        s.seat.leave();
        s.roundtrip();
        assert_eq!(
            lend(&mut s, &|_| ()),
            [
                PointerEvent::Enter(7.0, 8.0),
                PointerEvent::Frame,
                PointerEvent::Leave,
                PointerEvent::Frame
            ]
        );
        assert_eq!(
            lend(&mut s, &|seat| seat.enter(30.0, 40.0)),
            [
                PointerEvent::Enter(7.0, 8.0),
                PointerEvent::Frame,
                PointerEvent::Motion(0, 30.0, 40.0),
                PointerEvent::Frame
            ],
            "the desktop's came in"
        );
        assert_eq!(
            lend(&mut s, &Seat::leave),
            [PointerEvent::Leave, PointerEvent::Frame],
            "and left: once, at the end"
        );
    }

    /// Xwayland takes the X pointer off its windows only when its relative
    /// pointer had the last event: a leave after a motion without a relative
    /// one, or after the pointer was lent for XTest's clicks, has a relative
    /// motion that moves nothing in a frame before it; one after a mouse's
    /// motion has none.
    #[test]
    fn a_leave_comes_after_an_event_of_the_relative_pointer() {
        let mut s = Seated::new(8);
        let pointer = entered(&mut s);
        let manager = s.t.relative_manager.clone().unwrap();
        let _relative = manager.get_relative_pointer(&pointer, &s.qh, ());
        s.roundtrip();
        // how many relative motions that move nothing came with it
        let mut left = |f: &dyn Fn(&Seat)| {
            s.t.pointer_events.clear();
            s.t.relative_events.clear();
            f(&s.seat);
            s.roundtrip();
            let n = s.t.pointer_events.len();
            assert_eq!(
                s.t.pointer_events[n - 3..],
                [
                    PointerEvent::Frame,
                    PointerEvent::Leave,
                    PointerEvent::Frame
                ]
            );
            let still =
                |r: &&(u32, u32, f64, f64, f64, f64)| (r.2, r.3, r.4, r.5) == (0.0, 0.0, 0.0, 0.0);
            s.t.relative_events.iter().filter(still).count()
        };
        let absolute = left(&|seat| {
            seat.motion(1, 30.0, 40.0);
            seat.frame();
            seat.leave();
        });
        assert_eq!(absolute, 1, "an absolute device's motion");
        let mouse = left(&|seat| {
            seat.enter(1.0, 2.0);
            seat.motion(2, 31.0, 40.0);
            seat.relative(2000, 1.0, 0.0, 1.0, 0.0);
            seat.frame();
            seat.leave();
        });
        assert_eq!(mouse, 0, "a mouse's");
        let lent = left(&|seat| {
            seat.send(InputCmd::Lend { x: 7.0, y: 8.0 });
            seat.send(InputCmd::TakeBack);
        });
        assert_eq!(lent, 1, "XTest's clicks");
    }

    /// The desktop's pointer left our windows: one leave, with a serial of
    /// its own, and its frame (mutter's), then nothing until the next enter,
    /// also at the place the pointer had; a pointer made meanwhile gets no
    /// enter.
    #[test]
    fn a_leave_ends_the_focus_until_the_next_enter() {
        let mut s = Seated::new(8);
        let _pointer = entered(&mut s);
        s.seat.motion(1, 30.0, 40.0);
        s.seat.frame();
        s.roundtrip();
        s.t.pointer_events.clear();
        s.seat.leave();
        s.seat.leave();
        s.seat.motion(2, 50.0, 60.0);
        s.seat.button(3, 0x110, true);
        s.seat.frame();
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [PointerEvent::Leave, PointerEvent::Frame]
        );
        s.t.pointer_events.clear();
        let _second = s.pointer();
        s.roundtrip();
        assert_eq!(s.t.pointer_events, [], "made while away");
        s.seat.enter(30.0, 40.0);
        s.seat.motion(4, 30.0, 40.0);
        s.seat.frame();
        s.roundtrip();
        let both = |e: PointerEvent| s.t.pointer_events.iter().filter(|p| **p == e).count();
        assert_eq!(both(PointerEvent::Enter(30.0, 40.0)), 2);
        assert_eq!(both(PointerEvent::Motion(4, 30.0, 40.0)), 2);
        assert_eq!(both(PointerEvent::Frame), 2);
        let serials: Vec<u32> = s.t.serial_events.iter().map(|e| e.1).collect();
        assert!(serials.windows(2).all(|w| w[0] <= w[1]), "{serials:?}");
        assert_eq!(
            s.t.serial_events.iter().map(|e| e.0).collect::<Vec<_>>(),
            ["enter", "leave", "enter", "enter"]
        );
    }

    /// G4/G6 requirement: an Enter while the pointer is on the X screen sends
    /// nothing (mutter's set_focus to the focus surface returns at once): no
    /// second wl_pointer.enter, whose handling in Xwayland would release the
    /// buttons its device holds and warp it; the focus keeps its serial (a
    /// held button's release follows its press) and its position (a pointer
    /// made later is entered where the last motion went).
    #[test]
    fn a_second_enter_while_on_the_screen_sends_nothing() {
        let mut s = Seated::new(8);
        let _pointer = entered(&mut s);
        s.seat.button(1, 0x110, true);
        s.seat.frame();
        s.seat.motion(2, 30.0, 40.0);
        s.seat.frame();
        s.seat.enter(5.0, 6.0);
        s.seat.frame();
        s.seat.button(3, 0x110, false);
        s.seat.frame();
        s.roundtrip();
        let names: Vec<&str> = s.t.serial_events.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, ["enter", "button", "button"], "no second enter");
        let press = s.t.serial_events[1].1;
        let release = s.t.serial_events[2].1;
        assert_eq!(
            s.t.pointer_events,
            [
                PointerEvent::Button(press, 1, 0x110, 1),
                PointerEvent::Frame,
                PointerEvent::Motion(2, 30.0, 40.0),
                PointerEvent::Frame,
                PointerEvent::Frame,
                PointerEvent::Button(release, 3, 0x110, 0),
                PointerEvent::Frame,
            ]
        );
        // a pointer made now is entered at the last motion's position, with
        // the first enter's serial
        s.t.pointer_events.clear();
        let _late = s.pointer();
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [PointerEvent::Enter(30.0, 40.0), PointerEvent::Frame]
        );
        assert_eq!(s.t.serial_events[3], ("enter", s.t.serial_events[0].1));
    }

    /// G7's barrier: an xdg_wm_base ping after the commands queued before
    /// it, answered when the client pongs it (Xwayland's pong means it has
    /// read the events before the ping); false while unanswered, at once
    /// while the seat is held.
    #[test]
    fn a_barrier_returns_once_the_client_has_read_what_came_before_it() {
        let mut s = Seated::new(8);
        let _pointer = entered(&mut s);
        let seat = s.seat.clone();
        let waiter = std::thread::spawn(move || {
            seat.motion(9, 50.0, 60.0);
            seat.frame();
            seat.barrier(Duration::from_secs(5))
        });
        // the ping comes after the motion it follows
        let start = Instant::now();
        while s.t.pings.is_empty() && start.elapsed() < Duration::from_secs(5) {
            s.queue.roundtrip(&mut s.t).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(s.t.pings.len(), 1, "one ping");
        assert_eq!(
            s.t.pointer_events,
            [PointerEvent::Motion(9, 50.0, 60.0), PointerEvent::Frame],
            "what came before the ping"
        );
        assert!(!waiter.is_finished(), "waiting for the pong");
        s.t.wm.as_ref().unwrap().pong(s.t.pings[0]);
        s.queue.roundtrip(&mut s.t).unwrap();
        assert!(waiter.join().unwrap(), "answered by the pong");
        // unanswered: false after the wait
        assert!(!s.seat.barrier(Duration::from_millis(50)));
        // held: false at once, and no ping
        s.queue.roundtrip(&mut s.t).unwrap();
        let pings = s.t.pings.len();
        s.seat.set_wired(false);
        let start = Instant::now();
        assert!(!s.seat.barrier(Duration::from_secs(5)));
        assert!(start.elapsed() < Duration::from_secs(1), "at once");
        s.queue.roundtrip(&mut s.t).unwrap();
        assert_eq!(s.t.pings.len(), pings, "no ping while held");
    }

    /// G6 verifier, addition 2: a hold over 1024 commands that are not
    /// motions (here button presses and releases) keeps the newest motion,
    /// the pointer's position when the hold ends.
    #[test]
    fn a_held_seat_keeps_its_newest_motion() {
        let mut s = Seated::with(8, |seat| seat.set_wired(false));
        s.toplevel();
        let _pointer = s.pointer();
        s.roundtrip();
        s.seat.enter(0.5, 0.5);
        for i in 0..1100u32 {
            s.seat.button(i, 0x110, i % 2 == 0);
        }
        s.seat.motion(7, 70.0, 80.0);
        s.seat.frame();
        s.roundtrip();
        assert!(s.t.pointer_events.is_empty(), "held");
        s.seat.set_wired(true);
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events[s.t.pointer_events.len() - 2..],
            [PointerEvent::Motion(7, 70.0, 80.0), PointerEvent::Frame],
            "the newest motion kept"
        );
        assert_eq!(s.t.pointer_events.len(), 1 + 1100 + 2);
    }

    /// The relative pointer's event: the microsecond time in its high and
    /// low words, the deltas as libwayland rounds them.
    #[test]
    fn a_relative_motion_is_wl_fixed_exact() {
        let mut s = Seated::new(8);
        let pointer = entered(&mut s);
        let relative = s.t.relative_manager.clone().unwrap();
        let _relative = relative.get_relative_pointer(&pointer, &s.qh, ());
        s.roundtrip();
        s.seat.relative(0x1_2345_6789, 1.5, -2.25, 0.1, -0.1);
        s.roundtrip();
        assert_eq!(
            s.t.relative_events,
            [(1, 0x2345_6789, 1.5, -2.25, f(26), f(-26))]
        );
        let (hi, lo, ..) = s.t.relative_events[0];
        assert_eq!((u64::from(hi) << 32) | u64::from(lo), 0x1_2345_6789);
    }

    /// Enter, button press and release, touch down and up, swipe and pinch
    /// begin and end: serials rising strictly in that order, from the seat's
    /// one counter. Configures count on their own, as mutter's window
    /// configurations do (meta-wayland-window-configuration.c).
    #[test]
    fn a_seat_serials_rise_through_one_counter() {
        let mut s = Seated::new(8);
        s.toplevel();
        let pointer = s.pointer();
        let _touch = s.t.seat.as_ref().unwrap().get_touch(&s.qh, ());
        let gestures = s.t.gestures.clone().unwrap();
        let _swipe = gestures.get_swipe_gesture(&pointer, &s.qh, ());
        let _pinch = gestures.get_pinch_gesture(&pointer, &s.qh, ());
        s.roundtrip();
        s.seat.enter(1.0, 1.0);
        s.seat.button(1, 0x110, true);
        s.seat.button(2, 0x110, false);
        s.seat.touch_down(3, 0, 1.0, 1.0);
        s.seat.touch_up(4, 0);
        s.seat.swipe_begin(5, 3);
        s.seat.swipe_end(6, false);
        s.seat.pinch_begin(7, 2);
        s.seat.pinch_end(8, false);
        s.roundtrip();
        let names: Vec<&str> = s.t.serial_events.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "enter",
                "button",
                "button",
                "touch down",
                "touch up",
                "swipe begin",
                "swipe end",
                "pinch begin",
                "pinch end"
            ]
        );
        assert!(
            s.t.serial_events.windows(2).all(|w| w[0].1 < w[1].1),
            "{:?}",
            s.t.serial_events
        );
        // a resize after them: the next configure serial, not the seat's
        s.host.resizer().resize(1024, 768);
        let start = Instant::now();
        while s.t.serials.len() < 2 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(2));
            s.roundtrip();
        }
        assert_eq!(s.t.serials, [1, 2], "the configures' own counter");
    }

    /// G6 (B): a held seat sends nothing, not even an enter; once wired it
    /// sends what it held, in order, through the normal path.
    #[test]
    fn a_held_seat_sends_its_input_once_wired() {
        let mut s = Seated::with(8, |seat| seat.set_wired(false));
        let (surface, _top) = s.toplevel();
        let _pointer = s.pointer();
        s.roundtrip();
        assert!(s.t.pointer_events.is_empty(), "no focus yet");
        s.seat.enter(10.0, 20.0);
        s.seat.frame();
        s.seat.motion(5, 11.0, 21.0);
        s.seat.button(6, 0x110, true);
        s.seat.frame();
        s.roundtrip();
        assert!(
            s.t.pointer_events.is_empty(),
            "held: nothing goes out: {:?}",
            s.t.pointer_events
        );
        assert!(s.t.serial_events.is_empty());
        s.seat.set_wired(true);
        s.roundtrip();
        let (enter, button) = match s.t.serial_events[..] {
            [("enter", e), ("button", b)] => (e, b),
            ref other => panic!("{other:?}"),
        };
        assert!(button > enter);
        assert_eq!(s.t.entered_surface.as_ref(), Some(&surface));
        assert_eq!(
            s.t.pointer_events,
            [
                PointerEvent::Enter(10.0, 20.0),
                PointerEvent::Frame,
                PointerEvent::Motion(5, 11.0, 21.0),
                PointerEvent::Button(button, 6, 0x110, 1),
                PointerEvent::Frame,
            ]
        );
        // wired: what comes now goes out at once
        s.t.pointer_events.clear();
        s.seat.motion(7, 12.0, 22.0);
        s.seat.frame();
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [PointerEvent::Motion(7, 12.0, 22.0), PointerEvent::Frame]
        );
    }

    /// G6 (B): past 1024 held commands the oldest motions go, never the
    /// enter or a frame that is not a dropped motion's own: an enter, a
    /// frame, 1100 motions (each to a new place: a motion to the last one's
    /// is not sent) and a frame keep the enter, the frames and the last
    /// 1021 motions, in order.
    #[test]
    fn a_held_seat_drops_only_its_oldest_motions() {
        let mut s = Seated::with(8, |seat| seat.set_wired(false));
        s.toplevel();
        let _pointer = s.pointer();
        s.roundtrip();
        s.seat.enter(0.5, 0.5);
        s.seat.frame();
        for i in 0..1100u32 {
            s.seat.motion(i, 1.0 + f64::from(i), 2.0);
        }
        s.seat.frame();
        s.roundtrip();
        assert!(s.t.pointer_events.is_empty(), "held");
        s.seat.set_wired(true);
        s.roundtrip();
        let mut want = vec![PointerEvent::Enter(0.5, 0.5), PointerEvent::Frame];
        want.extend((79..1100u32).map(|i| PointerEvent::Motion(i, 1.0 + f64::from(i), 2.0)));
        want.push(PointerEvent::Frame);
        assert_eq!(s.t.pointer_events.len(), want.len());
        assert_eq!(s.t.pointer_events, want);
        // a motion dropped with the frame it was alone in
        let mut s = Seated::with(8, |seat| seat.set_wired(false));
        s.toplevel();
        let _pointer = s.pointer();
        s.roundtrip();
        s.seat.enter(0.5, 0.5);
        s.seat.frame();
        for i in 0..520u32 {
            s.seat.motion(i, 1.0 + f64::from(i), 2.0);
            s.seat.frame();
        }
        s.seat.set_wired(true);
        s.roundtrip();
        // 2 + 1040 commands: the 9 oldest motions go, each with its frame
        let mut want = vec![PointerEvent::Enter(0.5, 0.5), PointerEvent::Frame];
        for i in 9..520u32 {
            want.push(PointerEvent::Motion(i, 1.0 + f64::from(i), 2.0));
            want.push(PointerEvent::Frame);
        }
        assert_eq!(s.t.pointer_events, want);
    }

    /// G6 (C): mutter's set_capabilities: a change goes once to every bound
    /// wl_seat (not to one released) and holds the seat's input until it is
    /// wired again; the same capabilities send nothing.
    #[test]
    fn a_capability_change_goes_to_every_bound_seat() {
        let mut s = Seated::new(8);
        assert_eq!(s.seat.name(), s.t.seat_registry_name, "the wl_seat's name");
        s.toplevel();
        let _pointer = s.pointer();
        s.roundtrip();
        s.t.seat_events.clear();
        s.seat.set_caps(1);
        s.roundtrip();
        assert_eq!(s.t.seat_events, ["capabilities"]);
        assert_eq!(s.t.capabilities, 1);
        s.seat.set_caps(1 | 4);
        s.roundtrip();
        assert_eq!(s.t.seat_events, ["capabilities", "capabilities"]);
        assert_eq!(s.t.capabilities, 5, "1 -> 1|4 sends capabilities 5");
        s.t.seat_events.clear();
        // the same, and a keyboard (never offered): nothing
        s.seat.set_caps(5);
        s.seat.set_caps(5 | 2);
        s.roundtrip();
        assert!(s.t.seat_events.is_empty(), "{:?}", s.t.seat_events);
        // held since the change: an enter waits for the wiring
        s.seat.enter(3.0, 4.0);
        s.seat.frame();
        s.roundtrip();
        assert!(
            s.t.pointer_events.is_empty(),
            "held after a capability change"
        );
        s.seat.set_wired(true);
        s.roundtrip();
        assert_eq!(
            s.t.pointer_events,
            [PointerEvent::Enter(3.0, 4.0), PointerEvent::Frame]
        );
        // a second wl_seat (a second registry binds every global again)
        s.conn.display().get_registry(&s.qh, ());
        s.roundtrip();
        s.roundtrip();
        assert_eq!(s.t.seat_events, ["name", "capabilities"]);
        s.t.seat_events.clear();
        s.seat.set_caps(1);
        s.roundtrip();
        assert_eq!(
            s.t.seat_events,
            ["capabilities", "capabilities"],
            "each bound seat"
        );
        s.t.seat_events.clear();
        // the second one released: only the first gets the next change
        s.t.seat.take().unwrap().release();
        s.seat.set_caps(5);
        s.roundtrip();
        assert_eq!(s.t.seat_events, ["capabilities"]);
        assert_eq!(s.t.capabilities, 5);
    }

    /// (f) A real Xwayland on a compositor whose seat exists when it starts,
    /// asked for pointer, keyboard and touch: XIQueryDevice lists
    /// xwayland-pointer:N, xwayland-relative-pointer:N,
    /// xwayland-pointer-gestures:N (with a gesture class, 20 touches) and
    /// xwayland-touch:N (a direct touch class, 20 touches), N the wl_seat's
    /// registry name, and no xwayland-keyboard:N. Skipped where Xwayland is
    /// not installed (bare CI); an installed one must start.
    #[test]
    fn real_xwayland_lists_the_seat_devices() {
        use x11rb::protocol::xinput::{self, ConnectionExt as _};
        let installed = std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("Xwayland").is_file()));
        if !installed {
            eprintln!("skipped Xwayland: not installed here");
            return;
        }
        let (x, n) = crate::xvfb::tests::TestXvfb::start_xwayland_with_seat(1 | 2 | 4)
            .expect("an installed Xwayland starts");
        let conn = x.connect();
        // gesture classes are listed only to a client of XI 2.4 or later
        // (xiquerydevice.c ShouldListGestureInfo)
        conn.xinput_xi_query_version(2, 4).unwrap().reply().unwrap();
        let name = |d: &xinput::XIDeviceInfo| String::from_utf8_lossy(&d.name).into_owned();
        let wanted = [
            "xwayland-pointer",
            "xwayland-relative-pointer",
            "xwayland-pointer-gestures",
            "xwayland-touch",
        ]
        .map(|prefix| format!("{prefix}:{n}"));
        let start = Instant::now();
        let devices = loop {
            let devices = conn
                .xinput_xi_query_device(0u16)
                .unwrap()
                .reply()
                .unwrap()
                .infos;
            let all = wanted.iter().all(|w| devices.iter().any(|d| name(d) == *w));
            if all || start.elapsed() > Duration::from_secs(10) {
                break devices;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let kind = |c: &xinput::DeviceClass| match &c.data {
            xinput::DeviceClassData::Key(_) => "key".to_string(),
            xinput::DeviceClassData::Button(_) => "button".to_string(),
            xinput::DeviceClassData::Valuator(_) => "valuator".to_string(),
            xinput::DeviceClassData::Scroll(_) => "scroll".to_string(),
            xinput::DeviceClassData::Touch(t) => {
                format!("touch(mode {:?}, {} touches)", t.mode, t.num_touches)
            }
            xinput::DeviceClassData::Gesture(g) => format!("gesture({} touches)", g.num_touches),
            other => format!("{other:?}"),
        };
        for d in &devices {
            let classes: Vec<String> = d.classes.iter().map(kind).collect();
            println!(
                "{} (id {}, {:?}): {classes:?}",
                name(d),
                d.deviceid,
                d.type_
            );
        }
        let find = |w: &str| devices.iter().find(|d| name(d) == w);
        for w in &wanted {
            assert!(find(w).is_some(), "{w} among the devices");
        }
        let gestures = find(&wanted[2]).unwrap();
        assert!(
            gestures.classes.iter().any(|c| matches!(
                &c.data,
                xinput::DeviceClassData::Gesture(g) if g.num_touches == 20
            )),
            "{} has a gesture class of 20 touches",
            wanted[2]
        );
        let touch = find(&wanted[3]).unwrap();
        assert!(
            touch.classes.iter().any(|c| matches!(
                &c.data,
                xinput::DeviceClassData::Touch(t)
                    if t.mode == xinput::TouchMode::DIRECT && t.num_touches == 20
            )),
            "{} has a direct touch class of 20 touches",
            wanted[3]
        );
        let keyboard = format!("xwayland-keyboard:{n}");
        assert!(
            find(&keyboard).is_none(),
            "no {keyboard}: keys stay on XTest"
        );
        drop(x);
    }
}
