//! The desktop's keys for an X client's grab of the core keyboard.
//!
//! A client's GrabKeyboard takes the master keyboard paired with its ClientPointer (`PickKeyboard`,
//! dix/events.c). The bridge gives a client the reverse master when it creates a top-level window that is not
//! override-redirect (`adopt_at_create`), or asks for its keyboard's state as a toolkit does (`latekbd`); a client that
//! grabs before that, or does neither (dmenu, rofi, a launcher with only an override-redirect window), or is a desktop
//! driver (`State::drives_desktop`), grabs the core keyboard (3). The desktop's keys are XTest on the reverse keyboard,
//! so such a grab used to get none of them, and they typed into the X window that had the reverse keyboard. On GNOME's own Xwayland there is one seat keyboard: the
//! grab gets the keys exactly while an Xwayland surface has the desktop's keyboard focus (mutter's keyboard-grab
//! protocol only adds a focus lock for allow-listed clients, which this does not do), which here is exactly while
//! `wl_keyboard` is on one of the bridge's surfaces, the only time this thread has keys at all. So while another client
//! holds device 3 grabbed and the reverse keyboard is not grabbed, every desktop key press goes to the core keyboard
//! instead, through a second X connection of this thread's whose ClientPointer is the core pointer: a core XTest key
//! goes to the XTest keyboard of `PickKeyboard` (Xext/xtest.c), and that client then gets it from device 3 itself, as
//! the X server requires of a client with core grabs.
//!
//! The route is what the X server says, never a guess from the requests:
//! - device 3's focus events of any mode, XI2 ones on the agent's focus window (`kfocus`) and on the root, and core
//!   ones on the root (which come also when the focus is the grab window itself, where XI2 sends none), say that
//!   something may have changed: an active grab moves the focus with mode Grab and its end with Ungrab
//!   (ActivateKeyboardGrab, DeactivateKeyboardGrab). They are read before each press, so a key typed right after the
//!   grab's reply goes to it.
//! - each of them, every RECORD fact that can start or end a keyboard grab (`grabs`), an agent restart, and every
//!   press while the route is the core keyboard are checked with a probe: an XIGrabDevice of device 3 on `kfocus`
//!   with a time later than the X server's answers AlreadyGrabbed while another client holds it, else InvalidTime,
//!   and makes no grab (`ask_core_grab`): no client's own grab can meet it, and it sends no focus events. So the
//!   route cannot stay on the core keyboard after the grab ended, wherever device 3's focus went meanwhile (any
//!   client of the core pointer may move it until the agent takes it back, and the Ungrab then reaches that window,
//!   not ours).
//! - an event stamped before the probe is answered by it: the X server stamps an event with the sequence number of
//!   the last request it read from us. Should a probe make a grab after all (an X server whose clock is not ours),
//!   its own Grab (at the grab request) and Ungrab (at the ungrab right behind it) are known too; with `kfocus`
//!   focused that grab sends no XI2 event at all (DeviceFocusEvents returns at from == to) and only core
//!   Grab/Ungrab events on `kfocus`, which the agent ignores (`Target::own_focus_event`).
//!
//! While it is the route, the core keyboard takes the desktop's state as the reverse keyboards do (`kbdstate`,
//! `repeat`): its locked modifiers, and the desktop's depressed and latched ones latched again before each press (a
//! key the desktop holds since before the switch went to the reverse keyboard and sends no KeyPress here, as on
//! Xwayland's seat keyboard; a latch is used up by the next plain key, so it is set before each one, and Shift held
//! across the grab's start shifts every key). Its layout group stays: the core keyboard's keymap is the active input
//! source alone (`Agent::upload_keymap`). It repeats them with the desktop's RepeatKeys controls: the master's, which
//! repeat what a grab of it gets and which it copies from a keyboard when its events start coming from that one,
//! and those of its XTest keyboard, which the keys go through (the engine's own keyboard keeps its own). When the
//! route goes back the core keyboard's locks and every keyboard's controls are what they were. A release goes where
//! its press went.
//!
//! The agent forwards the core keyboard's injected keys to the desktop unless RECORD pairs them with the bridge's
//! own requests; these are the desktop's own keys, and an echo would come back through the bridge's surface, so
//! [`ROUTED`] tells the agent in-process which ones they are.

use std::collections::VecDeque;
use std::io::IoSlice;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GrabMode, GrabStatus, Window,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;

use super::State;
use super::kbdstate::{self, LatchLock};
use super::repeat::{self, Repeat};
use crate::bridge::input::{KEY_PRESS, KEY_RELEASE};
use crate::xvfb::AnyError;

/// Xorg's virtual core pointer and keyboard.
pub(super) const CORE_POINTER: u16 = 2;
pub(super) const CORE_KEYBOARD: u16 = 3;

/// Focus event modes (core and XI2 have the same values for these).
const GRAB: u8 = 1;
const UNGRAB: u8 = 2;

/// The master keyboard a desktop key goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Device {
    /// The reverse master's: shown windows, and the grabs of their clients.
    Reverse,
    /// The core keyboard, for another client's grab of it.
    Core,
}

/// Where a desktop key press goes: to the core keyboard while another client holds it grabbed and the reverse
/// keyboard is not grabbed (a grab of a shown window's client keeps its keys, as the one grab GNOME's Xwayland can
/// have would), else to the reverse keyboard.
pub(super) fn press_device(core_grabbed: bool, reverse_grabbed: bool) -> Device {
    if core_grabbed && !reverse_grabbed {
        Device::Core
    } else {
        Device::Reverse
    }
}

/// The desktop's keys held down, each with the keyboard its press went to: the release goes there too, whatever
/// the route is by then.
#[derive(Debug, Default)]
pub(super) struct Held(Vec<(u8, Device)>);

impl Held {
    pub fn press(&mut self, kc: u8, to: Device) {
        self.0.retain(|(k, _)| *k != kc);
        self.0.push((kc, to));
    }

    /// The keyboard `kc`'s press went to (None: it is not held).
    pub fn release(&mut self, kc: u8) -> Option<Device> {
        let i = self.0.iter().position(|(k, _)| *k == kc)?;
        Some(self.0.remove(i).1)
    }

    /// Every key held, each with its keyboard, to release.
    pub fn take(&mut self) -> Vec<(u8, Device)> {
        std::mem::take(&mut self.0)
    }

    /// Whether `kc` is held, on either keyboard.
    pub fn contains(&self, kc: u8) -> bool {
        self.0.iter().any(|(k, _)| *k == kc)
    }

    /// The keys held on keyboard `on`, in press order.
    pub fn keys_on(&self, on: Device) -> impl Iterator<Item = u8> + '_ {
        self.0
            .iter()
            .filter(move |(_, d)| *d == on)
            .map(|(k, _)| *k)
    }

    /// The held keys `pick` chooses, each with its keyboard, to release (the others stay held).
    pub fn take_if(&mut self, mut pick: impl FnMut(u8, Device) -> bool) -> Vec<(u8, Device)> {
        let mut out = Vec::new();
        self.0.retain(|&(k, d)| {
            if pick(k, d) {
                out.push((k, d));
                false
            } else {
                true
            }
        });
        out
    }

    /// Whether no key is held.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One key the reverse thread typed on the core keyboard.
#[derive(Clone, Copy, Debug)]
struct RoutedKey {
    kc: u8,
    press: bool,
    at: Instant,
    /// Which switch to the core keyboard it was typed in (the agent logs once per grab).
    grab: u64,
}

/// The desktop's keys the reverse thread typed on the core keyboard and the agent has not seen yet: the agent
/// keeps them on this display (`Agent::forward`). An entry the agent does not claim within `ATTRIB_WAIT` (the X
/// server made no event of it) goes.
pub(in crate::xvfb) struct Routed {
    keys: Mutex<VecDeque<RoutedKey>>,
}

/// Entries kept at most.
const MAX_ROUTED: usize = 256;

impl Routed {
    pub(in crate::xvfb) const fn new() -> Routed {
        Routed {
            keys: Mutex::new(VecDeque::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<RoutedKey>> {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        keys.retain(|k| now.saturating_duration_since(k.at) <= crate::xvfb::ATTRIB_WAIT);
        keys
    }

    /// The reverse thread is about to type `kc` (`press` or release) on the core keyboard, in switch `grab`.
    pub(in crate::xvfb) fn note(&self, kc: u8, press: bool, grab: u64) {
        let mut keys = self.lock();
        if keys.len() >= MAX_ROUTED {
            keys.pop_front();
        }
        keys.push_back(RoutedKey {
            kc,
            press,
            at: Instant::now(),
            grab,
        });
    }

    /// Whether the core keyboard's `kc` (`press` or release) is one the reverse thread typed: its switch, and the
    /// entry is used up.
    pub(in crate::xvfb) fn take(&self, kc: u8, press: bool) -> Option<u64> {
        let mut keys = self.lock();
        let i = keys.iter().position(|k| k.kc == kc && k.press == press)?;
        keys.remove(i).map(|k| k.grab)
    }
}

/// The process's ledger of routed keys (the reverse thread notes, the agent takes).
pub(in crate::xvfb) static ROUTED: Routed = Routed::new();

/// The last probe's requests: its XIGrabDevice, and the XIUngrabDevice that followed a success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Probe {
    grab: u64,
    ungrab: Option<u64>,
}

/// Whether a focus event of `mode` stamped with our request number `seq` says anything the last probe does not:
/// one stamped before the probe's grab request happened before the X server answered it; the probe's own Grab
/// (stamped with its grab request) and Ungrab (with its ungrab) are its own. Anything else is news.
fn news(probe: Option<Probe>, mode: u8, seq: u64) -> bool {
    let Some(p) = probe else {
        return true;
    };
    if seq < p.grab {
        return false;
    }
    match p.ungrab {
        Some(u) => !((mode == GRAB && seq == p.grab) || (mode == UNGRAB && seq == u)),
        None => true,
    }
}

/// The desktop's modifiers (`wl_keyboard.modifiers`), real ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Desktop {
    depressed: u8,
    latched: u8,
    locked: u8,
}

/// The core keyboard's own state, put back when the route leaves it.
#[derive(Clone, Debug, Default)]
struct Saved {
    /// Its locked modifiers.
    locks: u8,
    /// The RepeatKeys controls of the master and of each keyboard attached to it (the master first), if the
    /// desktop's were put on.
    controls: Vec<(u16, Repeat)>,
    /// Its XTest keyboard, which takes the desktop's controls with the master.
    xtest: Option<u16>,
}

impl Saved {
    /// Puts `r` onto the core keyboard and its XTest keyboard: XkbSetControls on a master sets its attached
    /// keyboards too, so the others get their own back at once (the engine's keyboard, a VNC viewer's keys).
    fn put_repeat(&self, x: &RustConnection, r: Repeat) -> Result<(), AnyError> {
        if self.controls.is_empty() {
            return Ok(());
        }
        repeat::set_controls(x, CORE_KEYBOARD, r)?;
        for &(kbd, own) in &self.controls {
            if kbd != CORE_KEYBOARD && Some(kbd) != self.xtest {
                repeat::set_controls(x, kbd, own)?;
            }
        }
        Ok(())
    }

    /// Every keyboard's own controls back, the master's first (which sets the others too).
    fn restore_repeat(&self, x: &RustConnection) {
        for &(kbd, own) in &self.controls {
            if let Err(e) = repeat::set_controls(x, kbd, own) {
                crate::vlog!("-showwindows: can't put keyboard {kbd}'s key repeat back: {e}");
            }
        }
    }
}

/// The core keyboard as a route for the desktop's keys (see the module).
pub(super) struct CoreRoute {
    /// This thread's connection whose ClientPointer is the core pointer (None: not opened; the keys stay on the
    /// reverse keyboard).
    x: Option<RustConnection>,
    root: Window,
    /// The agent's focus window now (`crate::xvfb::agent_focus_window`; the tests' own).
    agent_focus: Box<dyn Fn() -> Option<Window> + Send>,
    /// The focus window whose events are selected.
    kfocus: Option<Window>,
    /// Another client holds the core keyboard grabbed, as the last probe said.
    core_grabbed: bool,
    /// Something may have changed that: probe before the next press, and at the next turn of the loop.
    dirty: bool,
    route: Device,
    probe: Option<Probe>,
    saved: Option<Saved>,
    /// The switches to the core keyboard so far.
    grab: u64,
    desktop: Desktop,
    /// The desktop's latest `wl_keyboard.modifiers` as the reverse keyboards take it.
    last_modifiers: Option<kbdstate::Modifiers>,
    /// The latches last put on the core keyboard.
    latched: u8,
    /// A request failed once (warned; later ones only with -verbose).
    failed: bool,
    /// A probe made a grab once (logged).
    grabbed_once: bool,
}

impl Default for CoreRoute {
    fn default() -> CoreRoute {
        CoreRoute {
            x: None,
            root: 0,
            agent_focus: Box::new(crate::xvfb::agent_focus_window),
            kfocus: None,
            core_grabbed: false,
            dirty: false,
            route: Device::Reverse,
            probe: None,
            saved: None,
            grab: 0,
            desktop: Desktop::default(),
            last_modifiers: None,
            latched: 0,
            failed: false,
            grabbed_once: false,
        }
    }
}

/// XkbLatchLockState on the core keyboard (the master and its attached keyboards): exactly the locked modifiers
/// `locks`, the latched ones `latches` when there, its group left alone.
fn core_state(major: u8, locks: u8, latches: Option<u8>) -> [u8; 16] {
    let mut r = kbdstate::latch_lock_state(
        major,
        CORE_KEYBOARD,
        &LatchLock {
            locks,
            group: 0,
            latches,
        },
    );
    // lockGroup false, groupLock 0
    r[8] = 0;
    r[9] = 0;
    r
}

impl CoreRoute {
    /// Takes `x` (a fresh connection to the engine display) as the route, the root's focus events selected.
    pub fn attach(&mut self, x: RustConnection, root: Window) -> Result<(), AnyError> {
        x.xinput_xi_query_version(2, 2)?.reply()?;
        // its core XTest keys are the core keyboard's, whichever master the X server would pick first
        x.xinput_xi_set_client_pointer(x11rb::NONE, CORE_POINTER)?
            .check()?;
        if !x.xkb_use_extension(1, 0)?.reply()?.supported {
            return Err("the X server has no XKB".into());
        }
        // a grab on the root reports here wherever the focus is; the core events also when the focus is the root
        x.xinput_xi_select_events(root, &[focus_mask()])?.check()?;
        x.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::FOCUS_CHANGE),
        )?
        .check()?;
        self.x = Some(x);
        self.root = root;
        self.kfocus = None;
        // a grab may be active already (this thread starting, an agent restarting)
        self.dirty = true;
        Ok(())
    }

    pub fn attached(&self) -> bool {
        self.x.is_some()
    }

    /// The route's X connection, for the loop's poll (its events wake it).
    pub fn fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd as _;
        self.x.as_ref().map(|x| x.stream().as_raw_fd())
    }

    pub fn route(&self) -> Device {
        self.route
    }

    /// The route's X connection, for the tests to wait for what went on it.
    #[cfg(all(test, feature = "gnome"))]
    pub fn connection(&self) -> Option<&RustConnection> {
        self.x.as_ref()
    }

    /// The tests' agent focus window, instead of the published one.
    #[cfg(test)]
    pub fn set_agent_focus(&mut self, f: Box<dyn Fn() -> Option<Window> + Send>) {
        self.agent_focus = f;
    }

    /// A keyboard grab may have started or ended (a RECORD fact, a grab window gone).
    pub fn changed(&mut self) {
        if self.x.is_some() {
            self.dirty = true;
        }
    }

    /// The desktop's depressed modifiers (`wl_keyboard.modifiers`, real ones; 0 when the keyboard left).
    pub fn desktop_depressed(&mut self, mods: u8) {
        self.desktop.depressed = mods;
    }

    /// The desktop's latest modifiers: its locks go onto the core keyboard at once while it is the route.
    pub fn desktop_modifiers(&mut self, m: kbdstate::Modifiers) {
        self.last_modifiers = Some(m);
        self.desktop.latched = kbdstate::real(m.latched);
        self.desktop.locked = kbdstate::real(m.locked);
        if self.route == Device::Core {
            let locks = self.desktop.locked;
            self.put_state(locks, None);
        }
    }

    pub fn last_modifiers(&self) -> Option<kbdstate::Modifiers> {
        self.last_modifiers
    }

    /// The desktop's repeat changed: onto the core keyboard too while it is the route.
    pub fn desktop_repeat(&mut self, r: Repeat) {
        if let (Some(x), Some(saved)) = (&self.x, &self.saved)
            && let Err(e) = saved.put_repeat(x, r)
        {
            self.failed("the desktop's key repeat", &e);
        }
    }

    /// The agent's focus window now: a new one (an agent restarted) has its focus events selected, and the route is
    /// checked again.
    fn follow_agent(&mut self) {
        let k = (self.agent_focus)();
        if k == self.kfocus {
            return;
        }
        self.kfocus = k;
        self.dirty = true;
        if let (Some(x), Some(w)) = (&self.x, k) {
            let selected = x
                .xinput_xi_select_events(w, &[focus_mask()])
                .map_err(AnyError::from)
                .and_then(|c| c.check().map_err(AnyError::from));
            if let Err(e) = selected {
                crate::vlog!("-showwindows: can't follow the core keyboard's focus on {w:#x}: {e}");
            }
        }
    }

    /// Reads the focus events that came: news marks the route to check.
    fn read_events(&mut self) {
        let Some(x) = &self.x else {
            return;
        };
        loop {
            match x.poll_for_event_with_sequence() {
                Ok(Some((ev, seq))) => {
                    let mode = match &ev {
                        Event::XinputFocusIn(e) | Event::XinputFocusOut(e)
                            if e.deviceid == CORE_KEYBOARD =>
                        {
                            Some(u8::from(e.mode))
                        }
                        Event::FocusIn(e) | Event::FocusOut(e) => Some(u8::from(e.mode)),
                        Event::Error(e) => {
                            crate::vlog!("-showwindows: the core keyboard's route: X error {e:?}");
                            None
                        }
                        _ => None,
                    };
                    if mode.is_some_and(|m| news(self.probe, m, seq)) {
                        self.dirty = true;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    crate::warning!(
                        "-showwindows: lost the core keyboard's route ({e}): an X client's grab of the core \
                         keyboard gets no desktop keys now"
                    );
                    self.x = None;
                    self.core_grabbed = false;
                    break;
                }
            }
        }
    }

    /// Whether another client holds the core keyboard grabbed, asked of the X server (see the module).
    fn probe(&mut self) {
        self.dirty = false;
        let Some(x) = &self.x else {
            return;
        };
        // (the agent's window, as it keeps the core keyboard's focus there: were a grab made after all, it would
        // send no XI2 focus events; while an agent restarts, the root)
        let w = self.kfocus.unwrap_or(self.root);
        let (probe, grabbed) = match ask_core_grab(x, w) {
            Ok((seq, ungrab, GrabStatus::SUCCESS)) => {
                if !std::mem::replace(&mut self.grabbed_once, true) {
                    crate::vlog!(
                        "-showwindows: the core keyboard's probe made a grab (the X server's clock is not \
                         CLOCK_MONOTONIC): it was let go at once"
                    );
                }
                (
                    Some(Probe {
                        grab: seq,
                        ungrab: Some(ungrab),
                    }),
                    false,
                )
            }
            // InvalidTime: free (the time is checked after another client's grab); our ungrab was a no-op and
            // sent no events
            Ok((seq, _, status)) => {
                let grabbed = status == GrabStatus::ALREADY_GRABBED;
                if !grabbed && status != GrabStatus::INVALID_TIME {
                    crate::vlog!("-showwindows: the core keyboard's probe on {w:#x}: {status:?}");
                }
                (
                    Some(Probe {
                        grab: seq,
                        ungrab: None,
                    }),
                    grabbed,
                )
            }
            Err(e) => {
                crate::vlog!("-showwindows: can't ask whether the core keyboard is grabbed: {e}");
                (self.probe, false)
            }
        };
        self.probe = probe;
        self.core_grabbed = grabbed;
        // what came meanwhile: before the probe it is answered, after it news
        self.read_events();
    }

    /// Before a press: follows the agent, reads the news, and probes when there is any or while the core keyboard
    /// is the route.
    fn check_for_press(&mut self) {
        self.follow_agent();
        self.read_events();
        if self.dirty || self.route == Device::Core {
            self.probe();
        }
    }

    /// At a turn of the loop: probes only when there is news.
    fn check_for_turn(&mut self) -> bool {
        self.follow_agent();
        self.read_events();
        if self.dirty {
            self.probe();
            return true;
        }
        false
    }

    /// XkbLatchLockState on the core keyboard: exactly `locks`, and `latches` when there.
    fn put_state(&mut self, locks: u8, latches: Option<u8>) {
        let Some(x) = &self.x else {
            return;
        };
        let sent = (|| -> Result<(), AnyError> {
            let major = x
                .extension_information(xkb::X11_EXTENSION_NAME)?
                .ok_or("no XKB")?
                .major_opcode;
            let request = core_state(major, locks, latches);
            drop(x.send_request_without_reply(&[IoSlice::new(&request)], Vec::new())?);
            Ok(())
        })();
        if let Err(e) = sent {
            self.failed("the desktop's modifiers", &e);
        }
    }

    /// The core keyboard becomes the route: its own locks and controls are kept for later, and it takes the
    /// desktop's locks and `repeat`.
    fn switch_to_core(&mut self, repeat: Option<Repeat>) {
        let Some(x) = &self.x else {
            return;
        };
        self.grab += 1;
        let locks = match x.xkb_get_state(CORE_KEYBOARD).map(|c| c.reply()) {
            Ok(Ok(s)) => u16::from(s.locked_mods) as u8,
            _ => 0,
        };
        // the keys go through the core XTest keyboard, and the master repeats them for the grab (its own RepeatKeys
        // controls, which it copies from a keyboard at a switch of keyboards, `CopyKeyClass`): both take the
        // desktop's
        let mut saved = Saved {
            locks,
            ..Saved::default()
        };
        if repeat.is_some() {
            let mut keyboards = vec![CORE_KEYBOARD];
            keyboards.extend(
                super::keymap::keyboards_of(x, CORE_KEYBOARD)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|k| *k != CORE_KEYBOARD),
            );
            for kbd in keyboards {
                if let Ok(Ok(c)) = x.xkb_get_controls(kbd).map(|c| c.reply()) {
                    saved.controls.push((
                        kbd,
                        Repeat {
                            enabled: c.enabled_controls & xkb::BoolCtrl::REPEAT_KEYS
                                == xkb::BoolCtrl::REPEAT_KEYS,
                            delay: c.repeat_delay,
                            interval: c.repeat_interval,
                        },
                    ));
                }
            }
            saved.xtest = core_xtest_keyboard(x);
        }
        if let Some(r) = repeat
            && let Err(e) = saved.put_repeat(x, r)
        {
            self.failed("the desktop's key repeat", &e);
        }
        self.saved = Some(saved);
        self.route = Device::Core;
        self.latched = 0;
        let desktop_locks = self.desktop.locked;
        self.put_state(desktop_locks, None);
        if let Some(x) = &self.x {
            let _ = x.flush();
        }
        crate::log!(
            "-showwindows: an X client holds the core keyboard grabbed (one that has no shown window: a launcher \
             such as dmenu or rofi): the desktop's keys go to its grab, as on GNOME's own Xwayland (switch {})",
            self.grab
        );
    }

    /// The reverse keyboard is the route again: the core keyboard's own locks and controls are put back.
    fn switch_to_reverse(&mut self) {
        self.route = Device::Reverse;
        let saved = self.saved.take();
        let locks = saved.as_ref().map_or(0, |s| s.locks);
        self.put_state(locks, Some(0));
        self.latched = 0;
        if let (Some(x), Some(s)) = (&self.x, saved) {
            s.restore_repeat(x);
        }
        if let Some(x) = &self.x {
            let _ = x.flush();
        }
        crate::vlog!(
            "-showwindows: the core keyboard's grab ended: the desktop's keys go to shown windows again"
        );
    }

    /// Types `kc` (`press` or release) on the core keyboard; whether it went. A press first takes the desktop's
    /// locks, and its held and latched modifiers as latches (no KeyPress for a key the desktop held before).
    fn key(&mut self, kc: u8, press: bool) -> bool {
        if self.x.is_none() {
            return false;
        }
        if press {
            let latches = self.desktop.depressed | self.desktop.latched;
            let latch = (latches != 0 || self.latched != 0).then_some(latches);
            self.latched = latches;
            let locks = self.desktop.locked;
            self.put_state(locks, latch);
        }
        let Some(x) = &self.x else {
            return false;
        };
        // before the key: the agent may see its raw event before this returns
        ROUTED.note(kc, press, self.grab);
        let ty = if press { KEY_PRESS } else { KEY_RELEASE };
        let sent = xtest::fake_input(x, ty, kc, 0, self.root, 0, 0, 0).is_ok();
        // the key leaves at once
        let _ = x.flush();
        sent
    }

    fn failed(&mut self, what: &str, e: &AnyError) {
        if std::mem::replace(&mut self.failed, true) {
            crate::vlog!("-showwindows: can't put {what} onto the core keyboard again: {e}");
        } else {
            crate::warning!(
                "-showwindows: can't put {what} onto the core keyboard, so an X client's grab of it may type \
                 another case or repeat at the X server's own rate: {e}"
            );
        }
    }
}

/// The core keyboard's XTest keyboard ("Virtual core XTEST keyboard"): the slave keyboard attached to it whose
/// name ends so.
fn core_xtest_keyboard(x: &RustConnection) -> Option<u16> {
    x.xinput_xi_query_device(xinput::Device::ALL)
        .ok()?
        .reply()
        .ok()?
        .infos
        .iter()
        .find(|d| {
            d.type_ == xinput::DeviceType::SLAVE_KEYBOARD
                && d.attachment == CORE_KEYBOARD
                && d.name.ends_with(b"XTEST keyboard")
        })
        .map(|d| d.deviceid)
}

/// An XIGrabDevice of the core keyboard on `w` over `x` that makes no grab: its time is later than the X server's
/// now, and GrabDevice (dix/events.c) answers AlreadyGrabbed for another client's grab before it looks at the time,
/// then InvalidTime. A probe that held the keyboard, even only from its grab to its ungrab in one write, made other
/// clients' grabs fail: the X server's time slice is wall-clock time, and under load it read another client's grab
/// between the two (measured: `run_grabs.sh` on xvfb, `the_probe_never_makes_another_clients_grab_fail`). The X
/// server's clock is CLOCK_MONOTONIC in ms (GetTimeInMillis, os/utils.c), as `monotonic_millis`, so 2^30 ms ahead is
/// later for any small difference between the two (ClientTimeToServerTime takes up to 2^31 ahead as later). Should
/// the X server's clock be another one, the grab may be made: an XIUngrabDevice goes right behind it in the same
/// write (one of a grab that is not ours does nothing). The two requests' numbers and the X server's answer.
fn ask_core_grab(x: &RustConnection, w: Window) -> Result<(u64, u64, GrabStatus), AnyError> {
    let later = (super::monotonic_millis() as u32).wrapping_add(1 << 30);
    let c = x.xinput_xi_grab_device(
        w,
        later,
        x11rb::NONE,
        CORE_KEYBOARD,
        GrabMode::ASYNC,
        GrabMode::ASYNC,
        xinput::GrabOwner::NO_OWNER,
        &[],
    )?;
    let seq = c.sequence_number();
    let ungrab = x
        .xinput_xi_ungrab_device(x11rb::CURRENT_TIME, CORE_KEYBOARD)?
        .sequence_number();
    Ok((seq, ungrab, c.reply()?.status))
}

/// Device 3's focus events.
fn focus_mask() -> xinput::EventMask {
    xinput::EventMask {
        deviceid: CORE_KEYBOARD,
        mask: vec![xinput::XIEventMask::FOCUS_IN | xinput::XIEventMask::FOCUS_OUT],
    }
}

impl State {
    /// Opens the core keyboard's route on `x`, a second connection to the engine display.
    pub(super) fn attach_core_route(&mut self, x: RustConnection) {
        match self.core_route.attach(x, self.root) {
            Ok(()) => crate::vlog!(
                "-showwindows: a grab of the core keyboard by an X client without a shown window gets the \
                 desktop's keys"
            ),
            Err(e) => crate::warning!(
                "-showwindows: can't open the core keyboard's route ({e}): an X client's grab of the core keyboard \
                 (dmenu, rofi) gets no desktop keys"
            ),
        }
    }

    /// Whether a client holds the reverse keyboard grabbed, as RECORD's facts say (`grabs`).
    fn reverse_keyboard_grabbed(&self) -> bool {
        self.keyboard_grabs.holds(self.devs.keyboard)
    }

    /// The keyboard the desktop's next key press goes to (see the module).
    pub(super) fn press_route(&mut self) -> Device {
        if !self.core_route.attached() {
            return Device::Reverse;
        }
        self.core_route.check_for_press();
        self.settle_route();
        self.core_route.route()
    }

    /// A turn of the loop: device 3's focus events, RECORD's facts and an agent restart are checked now, so the
    /// core keyboard gets its own state back when the grab ends, not at the next key.
    pub(super) fn core_route_turn(&mut self) {
        if self.core_route.attached() && self.core_route.check_for_turn() {
            self.settle_route();
        }
    }

    fn settle_route(&mut self) {
        let want = press_device(
            self.core_route.core_grabbed,
            self.reverse_keyboard_grabbed(),
        );
        if want == self.core_route.route() {
            return;
        }
        match want {
            Device::Core => {
                // the reverse keyboard's latches for the keys held at enter are for its own next key: this one
                // goes elsewhere, so they go (the desktop's own latches stay)
                if let Some(m) = self.core_route.last_modifiers() {
                    self.kbd_state.clear_held();
                    self.kbd_state.forget_latches();
                    self.desktop_modifiers(m);
                }
                self.core_route.switch_to_core(self.repeat);
                self.follow_core_presses(true);
            }
            Device::Reverse => {
                self.core_route.switch_to_reverse();
                self.follow_core_presses(false);
            }
        }
    }

    /// Types `kc` on keyboard `to` (the core keyboard's route falls back to the reverse keyboard if it is gone); the
    /// keyboard it went to.
    pub(super) fn type_key(&mut self, kc: u8, pressed: bool, to: Device) -> Device {
        if to == Device::Core && self.core_route.key(kc, pressed) {
            return Device::Core;
        }
        let ty = if pressed { KEY_PRESS } else { KEY_RELEASE };
        let _ = xtest::fake_input(&self.x, ty, kc, 0, self.root, 0, 0, 0);
        // the key leaves at once, not with the loop's flush after the repaints
        let _ = self.x.flush();
        Device::Reverse
    }

    /// Selects the core keyboard's raw presses on this thread's own connection, only while it is the route: they
    /// bring the X server's time of the desktop's keys that went to the grab, as the reverse keyboard's do
    /// (`presses`), before anything a client asks because of them. Checked when on: the keys go on
    /// another connection, so the selection must be in place before the first.
    fn follow_core_presses(&self, on: bool) {
        let mask = if on {
            vec![xinput::XIEventMask::RAW_KEY_PRESS]
        } else {
            Vec::new()
        };
        let selected = self
            .x
            .xinput_xi_select_events(
                self.root,
                &[xinput::EventMask {
                    deviceid: CORE_KEYBOARD,
                    mask,
                }],
            )
            .map_err(AnyError::from)
            .and_then(|c| {
                if on {
                    c.check().map_err(AnyError::from)
                } else {
                    c.ignore_error();
                    Ok(())
                }
            });
        if let Err(e) = selected {
            crate::vlog!("-showwindows: can't follow the core keyboard's presses: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_goes_to_the_core_keyboard_only_while_another_client_holds_it_and_not_the_reverse_one()
     {
        assert_eq!(press_device(true, false), Device::Core);
        assert_eq!(press_device(false, false), Device::Reverse);
        assert_eq!(press_device(true, true), Device::Reverse);
        assert_eq!(press_device(false, true), Device::Reverse);
    }

    #[test]
    fn a_release_goes_where_its_press_went_and_the_held_keys_go_with_their_keyboards() {
        let mut held = Held::default();
        // a pressed during the grab, then the grab ended: its release still goes to the core keyboard
        held.press(38, press_device(true, false));
        let after = press_device(false, false);
        held.press(56, after);
        assert_eq!(held.release(38), Some(Device::Core));
        assert_eq!(held.release(38), None, "released once");
        // a key pressed before the grab and released during it goes back to the reverse keyboard
        held.press(39, Device::Reverse);
        assert_eq!(held.release(39), Some(Device::Reverse));
        // what is still held at a leave: each on its own keyboard
        held.press(40, Device::Core);
        let mut all = held.take();
        all.sort_by_key(|(k, _)| *k);
        assert_eq!(all, vec![(40, Device::Core), (56, Device::Reverse)]);
        assert!(held.take().is_empty());
    }

    #[test]
    fn the_probes_own_focus_events_and_the_older_ones_are_no_news() {
        // nothing probed yet: every event is news
        assert!(news(None, GRAB, 5));
        // a probe that grabbed (request 10) and ungrabbed (11)
        let p = Some(Probe {
            grab: 10,
            ungrab: Some(11),
        });
        assert!(!news(p, GRAB, 9), "before the probe: answered by it");
        assert!(!news(p, 0, 3));
        assert!(!news(p, GRAB, 10), "its own grab");
        assert!(!news(p, UNGRAB, 11), "its own ungrab");
        // a client's grab right after our ungrab carries the same number, with mode Grab
        assert!(news(p, GRAB, 11));
        assert!(news(p, UNGRAB, 10), "no ungrab of ours before 11");
        assert!(news(p, 0, 10), "a focus move while we held it");
        assert!(news(p, UNGRAB, 12));
        // a probe answered AlreadyGrabbed sent no events of its own
        let held = Some(Probe {
            grab: 20,
            ungrab: None,
        });
        assert!(!news(held, UNGRAB, 19));
        assert!(news(held, UNGRAB, 20));
        assert!(news(held, GRAB, 20));
    }

    #[test]
    fn the_agent_claims_each_routed_key_once() {
        let r = Routed::new();
        assert_eq!(r.take(38, true), None);
        r.note(38, true, 1);
        r.note(38, false, 1);
        assert_eq!(
            r.take(38, false),
            Some(1),
            "press and release are told apart"
        );
        assert_eq!(r.take(38, true), Some(1));
        assert_eq!(r.take(38, true), None);
        // more than it keeps: the oldest go
        for i in 0..MAX_ROUTED + 10 {
            r.note(50, true, i as u64);
        }
        assert_eq!(r.take(50, true), Some(10));
    }

    #[test]
    fn the_core_keyboards_state_request_leaves_its_group_alone() {
        let r = core_state(135, 0x12, Some(0x01));
        assert_eq!(r[0], 135);
        assert_eq!(r[1], xkb::LATCH_LOCK_STATE_REQUEST);
        assert_eq!(u16::from_ne_bytes([r[4], r[5]]), CORE_KEYBOARD);
        // affectModLocks, modLocks; lockGroup false; affectModLatches, latchMods
        assert_eq!(
            (r[6], r[7], r[8], r[9], r[10], r[11]),
            (0xff, 0x12, 0, 0, 0xff, 0x01)
        );
        assert_eq!(
            core_state(135, 0, None)[10],
            0,
            "no latch: latches untouched"
        );
    }

    /// On a real X server: the reverse thread's state (`testbed`), an agent's focus window with the core keyboard on
    /// it (as `Agent::setup_reverse` makes it), a shown client's window with the reverse keyboard on it, and a client
    /// `a` with no window, whose ClientPointer is the core pointer (dmenu).
    mod x {
        use std::time::{Duration, Instant};

        use x11rb::connection::Connection as _;
        use x11rb::protocol::Event;
        use x11rb::protocol::xinput::ConnectionExt as _;
        use x11rb::protocol::xkb::{self, ConnectionExt as _};
        use x11rb::protocol::xproto::{
            ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, GrabStatus, InputFocus,
            WindowClass,
        };
        use x11rb::rust_connection::RustConnection;
        use x11rb::wrapper::ConnectionExt as _;

        use super::super::super::kbdstate::Modifiers;
        use super::super::super::testbed::Bed;
        use super::super::{CORE_KEYBOARD, Device};
        use crate::bridge::input::{KEY_PRESS, KEY_RELEASE};
        use crate::xvfb::wmfacts::{Fact, What};

        /// evdev keys (X keycode - 8) and their X keycodes.
        const A: u32 = 30;
        const B: u32 = 48;
        const SHIFT_L: u32 = 42;
        const KC_A: u8 = 38;
        const KC_B: u8 = 56;
        const KC_SHIFT_L: u8 = 50;
        const SHIFT: u16 = 0x01;
        const LOCK: u16 = 0x02;

        struct Grabs {
            bed: Bed,
            /// The agent's connection, whose window has the core keyboard's focus.
            agent: RustConnection,
            /// The dmenu-style client.
            a: RustConnection,
        }

        impl Grabs {
            fn new() -> Option<Grabs> {
                let mut bed = Bed::new(false, [])?;
                let root = bed.root;
                // the agent's focus window for the core keyboard
                let agent = bed.connect();
                let kfocus = agent.generate_id().unwrap();
                agent
                    .create_window(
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
                        &CreateWindowAux::new()
                            .override_redirect(1)
                            .event_mask(EventMask::FOCUS_CHANGE),
                    )
                    .unwrap();
                agent.map_window(kfocus).unwrap();
                agent
                    .set_input_focus(InputFocus::PARENT, kfocus, x11rb::CURRENT_TIME)
                    .unwrap();
                agent.sync().unwrap();
                bed.state
                    .core_route
                    .set_agent_focus(Box::new(move || Some(kfocus)));
                // the shown client: given the reverse master, its window has the reverse keyboard
                let shown = bed.client.generate_id().unwrap();
                bed.client
                    .create_window(
                        0,
                        shown,
                        root,
                        0,
                        0,
                        200,
                        100,
                        0,
                        WindowClass::INPUT_OUTPUT,
                        0,
                        &CreateWindowAux::new()
                            .event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE),
                    )
                    .unwrap();
                bed.client.map_window(shown).unwrap();
                bed.client.sync().unwrap();
                let devs = bed.state.devs.clone();
                bed.state
                    .x
                    .xinput_xi_set_client_pointer(shown, devs.pointer)
                    .unwrap()
                    .check()
                    .unwrap();
                bed.state
                    .x
                    .xinput_xi_set_focus(shown, x11rb::CURRENT_TIME, devs.keyboard)
                    .unwrap()
                    .check()
                    .unwrap();
                let a = bed.connect();
                Some(Grabs { bed, agent, a })
            }

            fn attach(&mut self) {
                let route = self.bed.connect();
                self.bed.state.attach_core_route(route);
                assert!(self.bed.state.core_route.attached());
            }

            fn grab(&self) {
                let r = self
                    .a
                    .grab_keyboard(
                        false,
                        self.bed.root,
                        x11rb::CURRENT_TIME,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )
                    .unwrap()
                    .reply()
                    .unwrap();
                assert_eq!(r.status, GrabStatus::SUCCESS);
            }

            fn ungrab(&self) {
                self.a.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
                self.a.sync().unwrap();
            }

            /// The desktop's key `key` pressed or released, as `wl_keyboard.key` does it.
            fn key(&mut self, key: u32, pressed: bool) {
                self.bed.state.key(key, pressed);
                // both connections' requests are done: the X server has handled the keys
                self.bed.state.x.sync().unwrap();
                if let Some(x) = &self.bed.state.core_route.x {
                    x.sync().unwrap();
                }
            }

            fn type_key(&mut self, key: u32) {
                self.key(key, true);
                self.key(key, false);
            }
        }

        /// The key events client `c` has had: (press, keycode, state).
        fn keys(c: &RustConnection) -> Vec<(bool, u8, u16)> {
            c.sync().unwrap();
            let mut got = Vec::new();
            while let Some(ev) = c.poll_for_event().unwrap() {
                match ev {
                    Event::KeyPress(e) => got.push((true, e.detail, u16::from(e.state))),
                    Event::KeyRelease(e) => got.push((false, e.detail, u16::from(e.state))),
                    _ => {}
                }
            }
            got
        }

        /// Until `c` has had `n` key events (5 s at most): what it had.
        fn wait_keys(c: &RustConnection, n: usize) -> Vec<(bool, u8, u16)> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut got = keys(c);
            while got.len() < n && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
                got.extend(keys(c));
            }
            got
        }

        fn codes(got: &[(bool, u8, u16)]) -> Vec<(bool, u8)> {
            got.iter().map(|&(p, kc, _)| (p, kc)).collect()
        }

        /// The keys down on the core keyboard (QueryKeymap of a client of the core pointer).
        fn down_on_core(c: &RustConnection) -> Vec<u8> {
            let keys = c.query_keymap().unwrap().reply().unwrap().keys;
            (0..256)
                .filter(|&kc| keys[kc / 8] & (1 << (kc % 8)) != 0)
                .map(|kc| kc as u8)
                .collect()
        }

        #[test]
        fn a_core_keyboard_grab_gets_the_desktops_keys_and_gives_them_back_at_its_end() {
            let Some(mut t) = Grabs::new() else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            // dmenu grabs before the route opens: the thread finds the grab that was there when it started
            t.grab();
            t.attach();
            t.type_key(A);
            assert_eq!(
                codes(&wait_keys(&t.a, 2)),
                vec![(true, KC_A), (false, KC_A)],
                "the grab gets the key's press and release"
            );
            assert_eq!(t.bed.state.core_route.route(), Device::Core);
            assert!(keys(&t.bed.client).is_empty(), "the shown window gets none");
            // the grab ends: the next key is the shown window's
            t.ungrab();
            t.type_key(A);
            assert_eq!(
                codes(&wait_keys(&t.bed.client, 2)),
                vec![(true, KC_A), (false, KC_A)]
            );
            assert!(keys(&t.a).is_empty());
            assert_eq!(t.bed.state.core_route.route(), Device::Reverse);
            // a press during the grab and its release after it: the release goes where the press went
            t.grab();
            t.key(A, true);
            assert_eq!(codes(&wait_keys(&t.a, 1)), vec![(true, KC_A)]);
            assert_eq!(down_on_core(&t.a), vec![KC_A]);
            t.ungrab();
            t.key(A, false);
            assert!(
                down_on_core(&t.a).is_empty(),
                "no key is left down on the core keyboard"
            );
            // and the next key reaches the shown window without stuck modifiers
            t.type_key(B);
            let got = wait_keys(&t.bed.client, 2);
            assert_eq!(codes(&got), vec![(true, KC_B), (false, KC_B)]);
            assert_eq!(got[0].2 & 0xff, 0, "{got:?}");
            assert!(keys(&t.a).is_empty());
        }

        /// rofi grabs the keyboard and asks for its keyboard's state within a few milliseconds, and the bridge gives
        /// it the reverse master for that (`latekbd`): by the time the grab's fact is read its ClientPointer is the
        /// reverse one, but the grab it made before that is the core keyboard's.
        #[test]
        fn a_grab_made_before_the_client_got_the_reverse_master_stays_the_core_keyboards() {
            let Some(mut t) = Grabs::new() else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            t.attach();
            let w = t.a.generate_id().unwrap();
            let aux = CreateWindowAux::new().override_redirect(1);
            let class = WindowClass::INPUT_OUTPUT;
            t.a.create_window(0, w, t.bed.root, 300, 0, 200, 20, 0, class, 0, &aux)
                .unwrap();
            t.a.map_window(w).unwrap();
            let client = w & !t.a.setup().resource_id_mask;
            let grabbed = |t: &mut Grabs| {
                let mode = GrabMode::ASYNC;
                let r = t.a.grab_keyboard(false, w, x11rb::CURRENT_TIME, mode, mode);
                assert_eq!(r.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
            };
            let fact = |t: &mut Grabs| {
                t.bed.state.keyboard_grab_fact(&Fact {
                    client,
                    time: 1,
                    what: What::GrabKeyboard {
                        window: w,
                        owner_events: false,
                        pointer_mode: 1,
                        keyboard_mode: 1,
                        grab_time: 0,
                        status: 0,
                    },
                });
            };
            let both = vec![(true, KC_A), (false, KC_A)];
            // the grab, then the reverse master, then the grab's fact
            grabbed(&mut t);
            let pointer = t.bed.state.devs.pointer;
            let set = t.bed.state.x.xinput_xi_set_client_pointer(w, pointer);
            set.unwrap().check().unwrap();
            fact(&mut t);
            for round in 0..2 {
                t.type_key(A);
                assert_eq!(
                    codes(&wait_keys(&t.a, 2)),
                    both,
                    "key {round} is the grab's"
                );
                assert!(keys(&t.bed.client).is_empty(), "the shown window gets none");
            }
            assert_eq!(t.bed.state.core_route.route(), Device::Core);
            // the same client's next grab is of the reverse keyboard: its keys come from there
            t.ungrab();
            t.bed.state.keyboard_grab_fact(&Fact {
                client,
                time: 2,
                what: What::UngrabKeyboard { grab_time: 0 },
            });
            grabbed(&mut t);
            fact(&mut t);
            t.type_key(A);
            assert_eq!(codes(&wait_keys(&t.a, 2)), both);
            assert_eq!(t.bed.state.core_route.route(), Device::Reverse);
            assert!(keys(&t.bed.client).is_empty());
            t.ungrab();
        }

        #[test]
        fn shift_held_across_the_grabs_start_shifts_every_key_typed_into_it() {
            let Some(mut t) = Grabs::new() else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            t.attach();
            // Shift goes down in the shown window, and mutter says so
            t.key(SHIFT_L, true);
            assert_eq!(
                codes(&wait_keys(&t.bed.client, 1)),
                vec![(true, KC_SHIFT_L)]
            );
            t.bed.state.core_route.desktop_depressed(SHIFT as u8);
            t.grab();
            t.type_key(A);
            t.type_key(B);
            let got = wait_keys(&t.a, 4);
            let presses: Vec<_> = got.iter().filter(|k| k.0).collect();
            assert_eq!(
                presses.iter().map(|k| k.1).collect::<Vec<_>>(),
                vec![KC_A, KC_B],
                "no KeyPress for the Shift held before: {got:?}"
            );
            for p in presses {
                assert_eq!(p.2 & SHIFT, SHIFT, "every key is shifted: {got:?}");
            }
            // Shift comes up where it went down
            t.key(SHIFT_L, false);
            assert_eq!(
                codes(&wait_keys(&t.bed.client, 1)),
                vec![(false, KC_SHIFT_L)]
            );
            t.bed.state.core_route.desktop_depressed(0);
            t.type_key(A);
            let got = wait_keys(&t.a, 2);
            assert_eq!(codes(&got), vec![(true, KC_A), (false, KC_A)]);
            assert_eq!(got[0].2 & SHIFT, 0, "{got:?}");
            t.ungrab();
        }

        #[test]
        fn the_grab_has_the_desktops_locks_and_the_core_keyboard_gets_its_own_back() {
            let Some(mut t) = Grabs::new() else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            t.attach();
            let state = |c: &RustConnection| {
                let s = c.xkb_get_state(CORE_KEYBOARD).unwrap().reply().unwrap();
                (u16::from(s.locked_mods), u8::from(s.locked_group))
            };
            t.a.xkb_use_extension(1, 0).unwrap().reply().unwrap();
            let before = state(&t.a);
            // Caps Lock on, on the desktop
            t.bed.state.desktop_modifiers(Modifiers {
                locked: u32::from(LOCK),
                ..Modifiers::default()
            });
            t.grab();
            t.type_key(A);
            let got = wait_keys(&t.a, 2);
            assert_eq!(got[0].2 & LOCK, LOCK, "{got:?}");
            assert_eq!(state(&t.a).0, LOCK);
            // the grab ends: at the loop's next turn the core keyboard has its own locks again, no key needed
            t.ungrab();
            let deadline = Instant::now() + Duration::from_secs(5);
            while t.bed.state.core_route.route() == Device::Core && Instant::now() < deadline {
                t.bed.state.core_route_turn();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(t.bed.state.core_route.route(), Device::Reverse);
            t.a.sync().unwrap();
            assert_eq!(state(&t.a), before);
        }

        #[test]
        fn the_route_comes_back_when_the_grab_ends_with_the_core_keyboards_focus_elsewhere() {
            let Some(mut t) = Grabs::new() else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            t.attach();
            // the grabbing client's own window, mapped and selecting keys (where a stuck route would type)
            let own = t.a.generate_id().unwrap();
            t.a.create_window(
                0,
                own,
                t.bed.root,
                300,
                0,
                50,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .override_redirect(1)
                    .event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE),
            )
            .unwrap();
            t.a.map_window(own).unwrap();
            t.a.sync().unwrap();
            // rofi -steal-focus: it grabs on the root, takes device 3's focus, and lets go before the agent
            // takes the focus back: the Ungrab goes to its window, not the agent's
            t.grab();
            t.type_key(A);
            assert_eq!(
                codes(&wait_keys(&t.a, 2)),
                vec![(true, KC_A), (false, KC_A)]
            );
            t.a.set_input_focus(InputFocus::PARENT, own, x11rb::CURRENT_TIME)
                .unwrap();
            t.ungrab();
            t.type_key(A);
            assert_eq!(
                codes(&wait_keys(&t.bed.client, 2)),
                vec![(true, KC_A), (false, KC_A)],
                "the next key reaches the reverse keyboard's focus"
            );
            assert!(keys(&t.a).is_empty(), "not the client's window");
            assert!(down_on_core(&t.a).is_empty());
            // the order the review gives: the focus moves first, then a grab and its end before any retake
            t.grab();
            t.ungrab();
            t.type_key(B);
            assert_eq!(
                codes(&wait_keys(&t.bed.client, 2)),
                vec![(true, KC_B), (false, KC_B)]
            );
            assert!(keys(&t.a).is_empty());
            // the probes made with the focus away from the agent's window are no news to themselves: turns of
            // the loop do not keep probing
            for _ in 0..3 {
                t.bed.state.core_route_turn();
                t.bed.state.core_route.x.as_ref().unwrap().sync().unwrap();
            }
            t.bed.state.core_route_turn();
            assert!(
                !t.bed.state.core_route.dirty,
                "a probe's own focus events made more probes"
            );
        }

        #[test]
        fn the_probe_never_makes_another_clients_grab_fail() {
            let Some(mut t) = Grabs::new() else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            t.attach();
            t.bed.state.core_route.follow_agent();
            // probes alone make no grab: the agent's window, which has the core keyboard's focus, sees no focus
            // event of theirs (a grab there sends FocusOut and FocusIn of mode Grab and Ungrab, also from == to)
            t.agent.sync().unwrap();
            while t.agent.poll_for_event().unwrap().is_some() {}
            for _ in 0..20 {
                t.bed.state.core_route.probe();
                assert!(!t.bed.state.core_route.core_grabbed);
            }
            t.bed.state.core_route.x.as_ref().unwrap().sync().unwrap();
            t.agent.sync().unwrap();
            let mut seen = Vec::new();
            while let Some(ev) = t.agent.poll_for_event().unwrap() {
                if let Event::FocusIn(e) | Event::FocusOut(e) = ev {
                    seen.push((e.response_type, u8::from(e.mode)));
                }
            }
            assert_eq!(seen, vec![], "the probes made grabs");
            // a client grabs and lets go of the core keyboard as fast as the X server takes it, while the route
            // probes: a probe that held device 3 while the X server read another client's request would make that
            // request's grab AlreadyGrabbed
            let a = t.bed.connect();
            let root = t.bed.root;
            // (after each batch the client waits for two probes more: with nothing to wait for, all its grabs were
            // over after 2 probes on a host that gave the probing thread no CPU; and with no end to them the
            // route would never have read the last of their focus events)
            use std::sync::atomic::{AtomicU32, Ordering};
            const BATCHES: u32 = 100;
            let probes = std::sync::Arc::new(AtomicU32::new(0));
            let made = probes.clone();
            let flood = std::thread::spawn(move || {
                let mut failed = 0;
                for _ in 0..BATCHES {
                    let before = made.load(Ordering::Acquire);
                    let cookies: Vec<_> = (0..30)
                        .map(|_| {
                            let c = a
                                .grab_keyboard(
                                    false,
                                    root,
                                    x11rb::CURRENT_TIME,
                                    GrabMode::ASYNC,
                                    GrabMode::ASYNC,
                                )
                                .unwrap();
                            a.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
                            c
                        })
                        .collect();
                    a.flush().unwrap();
                    while made.load(Ordering::Acquire) < before + 2 {
                        std::thread::yield_now();
                    }
                    failed += cookies
                        .into_iter()
                        .map(|c| c.reply().unwrap().status)
                        .filter(|s| *s != GrabStatus::SUCCESS)
                        .count();
                }
                failed
            });
            while !flood.is_finished() {
                t.bed.state.core_route.probe();
                probes.fetch_add(1, Ordering::AcqRel);
            }
            let failed = flood.join().unwrap();
            let probes = probes.load(Ordering::Acquire);
            assert_eq!(
                failed,
                0,
                "{failed} of the client's {} grabs met one of {probes} probes",
                30 * BATCHES
            );
        }

        #[test]
        fn a_held_key_repeats_in_the_grab_at_the_desktops_rate_and_the_core_keyboard_gets_its_own_back()
         {
            let Some(mut t) = Grabs::new() else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            t.attach();
            let controls = |c: &RustConnection, kbd: u16| {
                let r = c.xkb_get_controls(kbd).unwrap().reply().unwrap();
                (
                    r.enabled_controls & xkb::BoolCtrl::REPEAT_KEYS,
                    r.repeat_delay,
                    r.repeat_interval,
                )
            };
            t.a.xkb_use_extension(1, 0).unwrap().reply().unwrap();
            let xtest = super::super::core_xtest_keyboard(&t.a).expect("the core XTest keyboard");
            let before = (controls(&t.a, CORE_KEYBOARD), controls(&t.a, xtest));
            // a display client typed through XTest before (xdotool): the core keyboard's events come from its
            // XTest keyboard already, so the master copies nothing from it at the routed key
            for ty in [KEY_PRESS, KEY_RELEASE] {
                x11rb::protocol::xtest::fake_input(&t.a, ty, KC_B, 0, x11rb::NONE, 0, 0, 0)
                    .unwrap();
            }
            t.a.sync().unwrap();
            // the desktop repeats after 150 ms at 50 Hz (Xvfb's own: 660 ms, 25 Hz)
            t.bed.state.desktop_repeat(50, 150);
            t.grab();
            t.key(A, true);
            std::thread::sleep(Duration::from_secs(1));
            t.key(A, false);
            t.a.sync().unwrap();
            let presses = keys(&t.a).iter().filter(|k| k.0).count();
            // 1 + (1000 - 150) / 20 = 43
            assert!(
                (34..=48).contains(&presses),
                "1 s of a in the grab gave {presses} KeyPress events, not the desktop's ~43"
            );
            t.ungrab();
            let deadline = Instant::now() + Duration::from_secs(5);
            while t.bed.state.core_route.route() == Device::Core && Instant::now() < deadline {
                t.bed.state.core_route_turn();
                std::thread::sleep(Duration::from_millis(5));
            }
            t.a.sync().unwrap();
            assert_eq!(
                (controls(&t.a, CORE_KEYBOARD), controls(&t.a, xtest)),
                before,
                "the core keyboard and its XTest keyboard have their own controls back"
            );
        }
    }
}
