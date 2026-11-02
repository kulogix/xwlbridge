//! The bridge's side of mutter's check-alive state machine (`_NET_WM_PING`):
//! a shown toplevel that lists `_NET_WM_PING` in `WM_PROTOCOLS` is pinged on
//! pointer motion over it, a button press on it, `_NET_ACTIVE_WINDOW` and
//! close, and the shell's own "not responding" dialog (the extension's
//! `not-responding` feature) is shown when the pong does not come back in
//! `org.gnome.mutter check-alive-timeout` ms.
//!
//! This module is the pure state machine plus the live GSettings watcher; the
//! reverse thread owns the state (`Shown::ping`) and sends the X and D-Bus
//! messages ([`super::State`]). mutter 50.1: `core/display.c`
//! (`meta_display_ping_window`, the timeout, the pong), `core/delete.c` (the
//! motion count, the dialog), `core/events.c` (motion), `core/window.c`
//! (`meta_window_set_alive`, the WAIT re-show, button press, activation),
//! gnome-shell's `closeDialog.js` (the dialog's own 5000 ms pings).

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask,
    PropMode,
};
use x11rb::wrapper::ConnectionExt as _;

use crate::xvfb::gsettings;
use crate::xvfb::winsync::Request;

use super::{Role, State, Target, Window, monotonic_ms};

/// How often the shell's CloseDialog pings a window whose dialog is up
/// (`closeDialog.js` ALIVE_TIMEOUT, a constant, from the dialog's show).
pub const DIALOG_PING: Duration = Duration::from_millis(5000);

/// More motions than this while a ping is pending make the window not alive
/// before the timeout, with no dialog yet (`delete.c` MAX_QUEUED_EVENTS; the
/// motion that sent the ping counts as the first).
pub const MOTION_LIMIT: u32 = 400;

/// How long a close's fresh server time may wait for its PropertyNotify.
const FRESH_TIME_WAIT: Duration = Duration::from_millis(200);

/// `org.gnome.mutter check-alive-timeout`'s schema, key and dconf path.
pub const SCHEMA: &str = "org.gnome.mutter";
pub const KEY: &str = "check-alive-timeout";
pub const KEY_PATH: &str = "/org/gnome/mutter/check-alive-timeout";
/// mutter's default when the key cannot be read.
pub const DEFAULT_MS: u32 = 5000;

/// What a ping tick found due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    Nothing,
    /// The pending ping timed out, or a WAIT's re-show is due, and the
    /// dialog was not shown: show it.
    ShowDialog,
    /// The same while the dialog is shown: mutter shows it again, which only
    /// gives it the keyboard again if the window has the focus.
    FocusDialog,
    /// While the dialog is up, its 5000 ms tick with no ping pending: ping.
    PingAgain,
}

/// One shown toplevel's check-alive state, as mutter keeps it.
#[derive(Clone, Debug)]
pub struct Ping {
    /// The serial of the ping in flight (one at most, as mutter).
    pub pending: Option<u32>,
    /// When that ping times out: mutter arms its timer with the
    /// check-alive-timeout of the moment it sends.
    pub deadline: Option<Instant>,
    /// mutter's `events_during_ping`: motions since the last ping went out,
    /// the motion that sent it included.
    pub motions: u32,
    /// The window answered (or has not been found hung).
    pub alive: bool,
    /// The shell's dialog is shown for it.
    pub dialog: bool,
    /// A WAIT response's re-show (mutter's `close_dialog_timeout`).
    pub reshow: Option<Instant>,
    /// While the dialog is shown: its next 5000 ms check-alive.
    pub dialog_next: Option<Instant>,
    /// Whether `WM_PROTOCOLS` listed `_NET_WM_PING` when last read; `None`
    /// (never read, or its property changed) reads it once on the next
    /// trigger. mutter re-reads the property when it changes too.
    pub supported: Option<bool>,
}

impl Default for Ping {
    fn default() -> Ping {
        Ping {
            pending: None,
            deadline: None,
            motions: 0,
            alive: true,
            dialog: false,
            reshow: None,
            dialog_next: None,
            supported: None,
        }
    }
}

impl Ping {
    /// `meta_display_ping_window`: sends a ping with `serial` unless one is
    /// pending, the serial is 0 (refused, also when another window's pending
    /// ping has it) or `timeout` is 0 (pings off). True: the caller sends it.
    pub fn check_alive(&mut self, now: Instant, serial: u32, timeout: Duration) -> bool {
        if timeout.is_zero() || serial == 0 || self.pending.is_some() {
            return false;
        }
        self.pending = Some(serial);
        self.deadline = Some(now + timeout);
        self.motions = 0;
        true
    }

    /// Pointer motion over the window (`meta_window_check_alive_on_event`):
    /// a ping when none is pending, and the count of motions since the ping,
    /// the sending one included; past [`MOTION_LIMIT`] the window is not
    /// alive, with no dialog yet. Nothing while the dialog is shown (mutter
    /// returns before it) or the timeout is 0. True: the caller sends it.
    pub fn motion(&mut self, now: Instant, serial: u32, timeout: Duration) -> bool {
        if self.dialog || timeout.is_zero() {
            return false;
        }
        let sent = self.check_alive(now, serial, timeout);
        self.motions = self.motions.saturating_add(1);
        if self.motions > MOTION_LIMIT {
            self.alive = false;
        }
        sent
    }

    /// The due work at `now`: a ping's timeout (not alive, the dialog shown,
    /// the ping dropped), a WAIT's re-show, and the shown dialog's 5000 ms
    /// check-alive (which sends nothing while a ping is pending).
    pub fn tick(&mut self, now: Instant) -> Tick {
        let mut show = false;
        if let Some(d) = self.deadline
            && now >= d
        {
            self.pending = None;
            self.deadline = None;
            self.alive = false;
            show = true;
        }
        if let Some(r) = self.reshow
            && now >= r
        {
            self.reshow = None;
            show |= !self.alive;
        }
        if show {
            if self.dialog {
                return Tick::FocusDialog;
            }
            self.dialog = true;
            self.dialog_next = Some(now + DIALOG_PING);
            return Tick::ShowDialog;
        }
        if self.dialog
            && let Some(n) = self.dialog_next
            && now >= n
        {
            self.dialog_next = Some(now + DIALOG_PING);
            if self.pending.is_none() {
                return Tick::PingAgain;
            }
        }
        Tick::Nothing
    }

    /// The pong for `serial`: only the pending one counts (a late pong is
    /// ignored, as mutter ignores it). Some((was alive, the dialog was
    /// shown)) when it answered: alive again, the dialog and its re-show gone.
    pub fn pong(&mut self, serial: u32) -> Option<(bool, bool)> {
        if self.pending != Some(serial) {
            return None;
        }
        self.pending = None;
        self.deadline = None;
        self.reshow = None;
        self.dialog_next = None;
        let was_alive = std::mem::replace(&mut self.alive, true);
        Some((was_alive, std::mem::replace(&mut self.dialog, false)))
    }

    /// The dialog answered WAIT (it hid itself): show it again after
    /// `timeout` while the window is still not alive. An armed re-show is
    /// kept (`meta_window_ensure_close_dialog_timeout`); a pending ping stays
    /// pending and its own timeout shows the dialog too.
    pub fn wait_done(&mut self, now: Instant, timeout: Duration) {
        self.dialog = false;
        self.dialog_next = None;
        if self.reshow.is_none() && !self.alive && !timeout.is_zero() {
            self.reshow = Some(now + timeout);
        }
    }

    /// The dialog answered FORCE_CLOSE (it hid itself). A pending ping
    /// stays: if the kill does not take, its timeout shows the dialog again.
    pub fn force_done(&mut self) {
        self.dialog = false;
        self.dialog_next = None;
    }

    /// Whether pointer input must not reach the window now (not alive, or
    /// its dialog is up).
    pub fn drops_input(&self) -> bool {
        !self.alive || self.dialog
    }
}

impl State {
    /// Whether the extension carries the shell's "not responding" dialog
    /// (frozen while it is away, as every extension feature).
    pub(super) fn not_responding(&self) -> bool {
        self.sync
            .as_ref()
            .is_some_and(|s| s.available && s.has("not-responding"))
    }

    /// The live `check-alive-timeout`.
    pub(super) fn check_alive(&self) -> Duration {
        Duration::from_millis(u64::from(self.check_alive_ms))
    }

    /// Takes the check-alive timeout the watcher sent. As in mutter, a new
    /// value is for the pings sent from now on (and 0 sends none); pending
    /// ones keep the deadline they were sent with.
    pub(super) fn poll_check_alive(&mut self) {
        let mut last = None;
        if let Some(rx) = self.check_alive_rx.as_ref() {
            while let Ok(v) = rx.try_recv() {
                last = Some(v);
            }
        }
        if let Some(v) = last
            && v != self.check_alive_ms
        {
            crate::log!(
                "-showwindows: check-alive-timeout is {v} ms{}",
                if v == 0 { " (no pings)" } else { "" }
            );
            self.check_alive_ms = v;
        }
    }

    /// How long the main loop may sleep before a ping times out, a WAIT
    /// re-show is due or the dialog's next ping is.
    pub(super) fn ping_timeout_ms(&self) -> Option<i32> {
        if !self.not_responding() {
            return None;
        }
        let now = (self.ping_clock)();
        let next = self
            .windows
            .values()
            .filter(|s| matches!(s.role, Role::Toplevel(_)))
            .flat_map(|s| {
                let p = &s.ping;
                [
                    p.deadline,
                    p.reshow,
                    p.dialog.then_some(p.dialog_next).flatten(),
                ]
            })
            .flatten()
            .min()?;
        let left = next.saturating_duration_since(now);
        Some(left.as_micros().div_ceil(1000).clamp(1, 1000) as i32)
    }

    /// Whether `w` takes mutter's ping: the feature is there, it is a shown
    /// toplevel mutter manages (an override-redirect one never loads
    /// WM_PROTOCOLS: `window-props.c`) and its WM_PROTOCOLS lists
    /// `_NET_WM_PING`.
    fn pingable(&mut self, w: Window) -> bool {
        self.not_responding()
            && self
                .windows
                .get(&w)
                .is_some_and(|s| matches!(s.role, Role::Toplevel(_)) && !s.or_toplevel)
            && self.ping_supported(w)
    }

    /// `serial`, or 0 (refused) when it is 0 or another pending ping has it:
    /// mutter does not send a ping with a reused serial.
    fn free_serial(&self, serial: u32) -> u32 {
        if self
            .windows
            .values()
            .any(|s| s.ping.pending == Some(serial))
        {
            return 0;
        }
        serial
    }

    /// Pointer motion over a shown toplevel's content or frame, with the
    /// event's time (`core/events.c`): the ping and the motion count. A
    /// motion without a time is skipped, as mutter skips one.
    pub(super) fn ping_motion(&mut self, w: Window, c_ms: u32) {
        if c_ms == 0 || !self.pingable(w) {
            return;
        }
        let now = (self.ping_clock)();
        let timeout = self.check_alive();
        let serial = self.free_serial(c_ms);
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let was_alive = s.ping.alive;
        let sent = s.ping.motion(now, serial, timeout);
        let gone = was_alive && !s.ping.alive;
        if sent {
            self.send_ping(w, serial);
        }
        if gone {
            crate::log!(
                "-showwindows: {w:#x} is not responding ({MOTION_LIMIT} motions since its ping)"
            );
            self.drop_pointer_for_hang(w);
        }
    }

    /// A button press over a shown toplevel's content or frame
    /// (`meta_window_handle_ungrabbed_event`): a ping with the press's time,
    /// not counted with the motions. While the dialog covers the window the
    /// press goes to the dialog instead.
    pub(super) fn ping_press(&mut self, w: Window, c_ms: u32) {
        if c_ms == 0 || !self.pingable(w) || self.windows.get(&w).is_some_and(|s| s.ping.dialog) {
            return;
        }
        self.ping_now(w, c_ms);
    }

    /// `_NET_ACTIVE_WINDOW` for a shown toplevel (`meta_window_activate_full`
    /// pings with the request's time): a time older than the last user input
    /// is refused before it (no ping), and 0 is replaced by a fresh server
    /// time (`meta_display_get_current_time_roundtrip`; the server's clock is
    /// CLOCK_MONOTONIC in ms, the one `monotonic_ms` reads).
    pub(super) fn ping_activate(&mut self, w: Window, x_time: u32) {
        if !self.pingable(w) {
            return;
        }
        let serial = if x_time == 0 {
            monotonic_ms().unwrap_or(1).max(1)
        } else {
            if let Some(i) = self.last_input
                && i.x_ms != 0
                && (i.x_ms.wrapping_sub(x_time) as i32) > 0
            {
                return;
            }
            x_time
        };
        self.ping_now(w, serial);
    }

    /// A close (`meta_window_delete`): the same X time as `WM_DELETE_WINDOW`
    /// (0, as `_NET_CLOSE_WINDOW` without a time or the frame's button gives
    /// it, sends none).
    pub(super) fn ping_on_close(&mut self, w: Window, time: u32) {
        if time == 0 || !self.pingable(w) {
            return;
        }
        self.ping_now(w, time);
    }

    /// `meta_window_check_alive(w, serial)`.
    fn ping_now(&mut self, w: Window, serial: u32) {
        let now = (self.ping_clock)();
        let timeout = self.check_alive();
        let serial = self.free_serial(serial);
        if self
            .windows
            .get_mut(&w)
            .is_some_and(|s| s.ping.check_alive(now, serial, timeout))
        {
            self.send_ping(w, serial);
        }
    }

    /// Whether `w`'s `WM_PROTOCOLS` lists `_NET_WM_PING`, cached until that
    /// property changes (so pointer motion does not make an X round-trip).
    fn ping_supported(&mut self, w: Window) -> bool {
        if let Some(v) = self.windows.get(&w).and_then(|s| s.ping.supported) {
            return v;
        }
        let v = self.protocols(w).contains(&self.atoms.net_wm_ping);
        if let Some(s) = self.windows.get_mut(&w) {
            s.ping.supported = Some(v);
        }
        v
    }

    /// Sends the ping exactly as mutter does: a ClientMessage to the window,
    /// event_mask 0, type WM_PROTOCOLS,
    /// `[_NET_WM_PING, serial, 0, 0, 0]`.
    fn send_ping(&self, w: Window, serial: u32) {
        let ev = ClientMessageEvent::new(
            32,
            w,
            self.atoms.wm_protocols,
            [self.atoms.net_wm_ping, serial, 0, 0, 0],
        );
        let _ = self.x.send_event(false, w, EventMask::NO_EVENT, ev);
        crate::vlog!("-showwindows: pinged {w:#x} (serial {serial})");
    }

    /// The state machine's due work: timeouts show the dialog, a WAIT
    /// re-show does so after the timeout, and a shown dialog pings again
    /// every 5000 ms.
    pub(super) fn ping_tick(&mut self) {
        if !self.not_responding() {
            return;
        }
        let now = (self.ping_clock)();
        // (one window may have two things due at once: a ping's timeout and
        // the shown dialog's next ping)
        let due: Vec<(Window, Tick)> = self
            .windows
            .iter_mut()
            .filter(|(_, s)| matches!(s.role, Role::Toplevel(_)))
            .flat_map(|(w, s)| {
                std::iter::from_fn(|| Some(s.ping.tick(now)).filter(|t| *t != Tick::Nothing))
                    .take(3)
                    .map(|t| (*w, t))
                    .collect::<Vec<_>>()
            })
            .collect();
        for (w, t) in due {
            match t {
                Tick::ShowDialog => {
                    crate::log!(
                        "-showwindows: {w:#x} is not responding: showing the shell's dialog"
                    );
                    self.drop_pointer_for_hang(w);
                    self.tell_alive(w, false);
                }
                Tick::FocusDialog => self.tell_alive(w, false),
                Tick::PingAgain => {
                    // the shell pings with a roundtrip time: the server's
                    // clock, which needs no X round trip here
                    let serial = monotonic_ms().unwrap_or(1).max(1);
                    self.ping_now(w, serial);
                }
                Tick::Nothing => {}
            }
        }
    }

    /// A pong from `root` (matched on its serial alone, as mutter): alive
    /// again, the dialog hidden, and the pointer over it entered again.
    pub(super) fn ping_pong(&mut self, serial: u32) {
        let w = self
            .windows
            .iter()
            .find(|(_, s)| s.ping.pending == Some(serial))
            .map(|(w, _)| *w);
        let Some(w) = w else {
            return; // a late pong is ignored
        };
        let Some((was_alive, had_dialog)) =
            self.windows.get_mut(&w).and_then(|s| s.ping.pong(serial))
        else {
            return;
        };
        crate::vlog!("-showwindows: {w:#x} answered its ping (serial {serial})");
        if had_dialog {
            self.tell_alive(w, true);
        }
        if !was_alive {
            crate::log!("-showwindows: {w:#x} responds again");
            self.resume_pointer();
        }
    }

    /// The shell's dialog's answer, taken only while the bridge shows a
    /// dialog for the window (a stale one, after a pong, a restart of the
    /// extension or for a window whose XID a new client took, never kills):
    /// WAIT shows it again after the timeout while the window is still not
    /// alive; FORCE_CLOSE kills the X client (never the bridge or its engine).
    pub(super) fn ping_response(&mut self, w: Window, response: u32) {
        let now = (self.ping_clock)();
        let timeout = self.check_alive();
        let Some(s) = self.windows.get_mut(&w).filter(|s| s.ping.dialog) else {
            crate::log!(
                "-showwindows: {w:#x}: CloseDialogResponse {response} for no dialog of the bridge's: ignored"
            );
            return;
        };
        match response {
            0 => {
                s.ping.wait_done(now, timeout);
                crate::log!(
                    "-showwindows: {w:#x}: the dialog waits; it comes back if still not alive"
                );
            }
            1 => {
                s.ping.force_done();
                self.force_quit(w);
            }
            other => crate::vlog!("-showwindows: {w:#x}: unknown CloseDialogResponse {other}"),
        }
    }

    /// Force Quit: SIGKILL the X client whose pid XRes reports, when it is
    /// a real client and not this process or the engine server; else
    /// XKillClient (mutter's fallback).
    fn force_quit(&mut self, w: Window) {
        let pid = crate::xvfb::attrib::client_pid(&self.x, self.client_of(w));
        self.force_quit_with(w, pid);
    }

    /// [`Self::force_quit`] with the pid already looked up (tests inject it):
    /// mutter's order (`meta_window_kill`), the kill first, XKillClient when
    /// there is no pid or the kill failed, and never one of the bridge's own
    /// connections (its own, the agent's, the tray's) or the server's.
    pub(super) fn force_quit_with(&mut self, w: Window, pid: Option<u32>) {
        let own = std::process::id();
        let engine = (self.engine_pid)();
        if let Some(p) = pid {
            // (a pid past i32::MAX would be a process group for kill(2))
            if p > 1 && p != own && p != engine && i32::try_from(p).is_ok() {
                if (self.killer)(p) {
                    crate::log!("-showwindows: Force Quit: killed pid {p}, the X client of {w:#x}");
                    return;
                }
                crate::log!(
                    "-showwindows: Force Quit: pid {p} of {w:#x} could not be killed: XKillClient"
                );
            } else {
                crate::log!(
                    "-showwindows: Force Quit: {w:#x}'s pid {p} is not a client's own (0, 1, the bridge's, the engine's or out of range): not killed"
                );
            }
        }
        let base = self.client_of(w);
        if base == 0
            || self.bridge_window(w)
            || super::is_reverse_client(base)
            || crate::xvfb::tray::is_tray_client(base)
        {
            crate::log!(
                "-showwindows: Force Quit: {w:#x} is the X server's or one of the bridge's own connections: not disconnected"
            );
            return;
        }
        crate::log!("-showwindows: Force Quit: XKillClient of {w:#x}'s client (pid {pid:?})");
        let _ = self.x.kill_client(w);
    }

    /// The extension came (or came back after the lock) with the feature: a
    /// window whose dialog was shown gets it again (the shell dropped it with
    /// the extension), and the pointer over a not-alive window is dropped
    /// again. The timers kept their deadlines, and the next tick runs those
    /// that fell due meanwhile.
    pub(super) fn ping_available(&mut self) {
        if !self.not_responding() {
            return;
        }
        let shown: Vec<Window> = self
            .windows
            .iter()
            .filter(|(_, s)| matches!(s.role, Role::Toplevel(_)) && s.ping.dialog)
            .map(|(w, _)| *w)
            .collect();
        for w in shown {
            self.tell_alive(w, false);
        }
        if let Some(w) = self.pointer_on
            && self.ping_drops_input(w)
        {
            self.drop_pointer_for_hang(w);
        }
    }

    /// The extension went: nothing is pinged or dropped without it (the
    /// state stays for its return), so the pointer over a window that is not
    /// alive is entered again.
    pub(super) fn ping_unavailable(&mut self) {
        self.resume_pointer();
    }

    /// The pointer focus leaving a window that just stopped being alive: the
    /// effect of `wl_pointer.leave` (mutter takes the Wayland pointer focus
    /// off it), keeping where the pointer is for the enter that comes when
    /// it is alive again, and the Default cursor mutter shows then.
    pub(super) fn drop_pointer_for_hang(&mut self, w: Window) {
        if self.pointer_on != Some(w) {
            return;
        }
        let target = self.pointer_target;
        self.pointer_leave_effects();
        self.pointer_target = target;
        self.hang_cursor(self.enter_serial);
    }

    /// The Default cursor over a window that is not alive (mutter's own,
    /// with no Wayland surface under the pointer): set once, on the change.
    pub(super) fn hang_cursor(&self, serial: u32) {
        if let Some(dev) = self.cursor_shape.as_ref() {
            dev.set_shape(serial, wp_cursor_shape_device_v1::Shape::Default);
        }
    }

    /// Alive again (or the extension went) while the pointer is still over
    /// the window: an enter at the current position, as mutter's re-picked
    /// focus gives one (no new `wl_pointer.enter` comes when no shell dialog
    /// covered the window: the 400 motions, a WAIT).
    fn resume_pointer(&mut self) {
        if self.pointer_on.is_some() {
            return;
        }
        let (Some(target), Some((sx, sy))) = (self.pointer_target, self.pointer_s) else {
            return;
        };
        let w = match target {
            Target::Content(w) | Target::Header(w) => w,
            Target::Shadow(_) => return,
        };
        if self.ping_drops_input(w) {
            return;
        }
        self.pointer_enter_effects(w, sx, sy, self.enter_serial, Some(target));
    }

    fn tell_alive(&mut self, w: Window, alive: bool) {
        if let Some(sync) = self.sync.as_mut() {
            sync.tell(Request::SetAlive { xid: w, alive });
        }
    }

    /// Whether pointer and button input must not reach `w` now: it is not
    /// alive or its dialog is shown, and the extension is there.
    pub(super) fn ping_drops_input(&self, w: Window) -> bool {
        self.not_responding() && self.windows.get(&w).is_some_and(|s| s.ping.drops_input())
    }

    /// Whether `w`'s shell dialog is shown: its keys are dropped too (the
    /// pointer is already off the covered window).
    pub(super) fn ping_dialog(&self, w: Window) -> bool {
        self.not_responding() && self.windows.get(&w).is_some_and(|s| s.ping.dialog)
    }

    /// The X time of a close the compositor asked for (`xdg_toplevel.close`
    /// names none): the input's (through `x_offset`, as `input_on`), else
    /// the last input's, else a fresh server time from a zero-length
    /// property append. Never 0.
    pub(super) fn close_time(&mut self) -> u32 {
        if self.input_time != 0
            && let Some(offset) = self.x_offset
        {
            let t = self.input_time.wrapping_sub(offset);
            if t != 0 {
                return t;
            }
        }
        if let Some(i) = self.last_input
            && i.x_ms != 0
        {
            return i.x_ms;
        }
        self.fresh_server_time().max(1)
    }

    /// A fresh X server time: a zero-length property append's PropertyNotify,
    /// read on a scratch connection so no event of the reverse connection is
    /// disturbed, waiting at most [`FRESH_TIME_WAIT`] (then the server's
    /// clock as this process reads it).
    fn fresh_server_time(&mut self) -> u32 {
        let fallback = || monotonic_ms().unwrap_or(1).max(1);
        self.time_connections += 1;
        let Ok((conn, _)) = super::super::connect_with_cookie(self.display, self.auth_cookie)
        else {
            return fallback();
        };
        let Some(atom) = conn
            .intern_atom(false, b"XWLBRIDGE_TIME")
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return fallback();
        };
        // the PropertyNotify comes only to a client selecting the mask
        let _ = conn.change_window_attributes(
            self.root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        );
        let _ = conn.change_property8(
            PropMode::APPEND,
            self.root,
            atom.atom,
            AtomEnum::STRING,
            &[],
        );
        if conn.flush().is_err() {
            return fallback();
        }
        let until = Instant::now() + FRESH_TIME_WAIT;
        loop {
            match conn.poll_for_event() {
                Ok(Some(Event::PropertyNotify(e)))
                    if e.window == self.root && e.atom == atom.atom =>
                {
                    return e.time.max(1);
                }
                Ok(Some(_)) => continue,
                Ok(None) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => return fallback(),
            }
        }
    }
}

/// Parses `gsettings get`'s uint output (`5000`, or `uint32 5000`).
pub fn parse_ms(text: &str) -> Option<u32> {
    let t = text.trim();
    let t = t.strip_prefix("uint32 ").unwrap_or(t);
    t.parse().ok()
}

/// Starts the thread that follows `check-alive-timeout`: the first value and
/// one after every change arrive on `tx`, until its receiver is gone. The
/// default is sent when the key cannot be read, so pings work without it.
pub fn watch(tx: Sender<u32>) {
    let _ = std::thread::Builder::new()
        .name("check-alive".into())
        .spawn(move || {
            let mut last = None;
            gsettings::follow(KEY_PATH, || {
                let value = gsettings::get(SCHEMA, KEY)
                    .ok()
                    .and_then(|t| parse_ms(&t))
                    .unwrap_or(DEFAULT_MS);
                if last == Some(value) {
                    return true;
                }
                last = Some(value);
                // (false: the reverse thread is gone, and the need with it)
                tx.send(value).is_ok()
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    const T1500: Duration = Duration::from_millis(1500);

    fn ms(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }

    #[test]
    fn check_alive_timeout_reads_both_gsettings_spellings() {
        assert_eq!(parse_ms("5000"), Some(5000));
        assert_eq!(parse_ms("uint32 1500\n"), Some(1500));
        assert_eq!(parse_ms("0"), Some(0));
        assert_eq!(parse_ms("not a number"), None);
    }

    #[test]
    fn one_ping_is_pending_and_a_late_pong_is_ignored() {
        let mut p = Ping::default();
        let t = Instant::now();
        assert!(p.motion(t, 11, T1500));
        assert!(!p.motion(t, 12, T1500), "one pending ping at most");
        assert_eq!(p.pong(12), None, "not the pending serial");
        assert_eq!(p.pending, Some(11));
        assert_eq!(p.pong(11), Some((true, false)), "alive, no dialog to hide");
        assert_eq!(p.pong(11), None, "the late pong is ignored");
        assert!(!p.check_alive(t, 0, T1500), "serial 0 is refused");
        assert!(!p.check_alive(t, 5, Duration::ZERO), "timeout 0: no pings");
    }

    #[test]
    fn a_timeout_shows_the_dialog_and_the_dialog_pings_every_5000_ms_from_its_show() {
        let mut p = Ping::default();
        let t0 = Instant::now();
        p.motion(t0, 7, T1500);
        assert_eq!(p.tick(ms(t0, 1499)), Tick::Nothing);
        assert_eq!(p.tick(ms(t0, 1500)), Tick::ShowDialog);
        assert!(!p.alive && p.dialog && p.pending.is_none());
        assert_eq!(p.tick(ms(t0, 6499)), Tick::Nothing);
        assert_eq!(p.tick(ms(t0, 6500)), Tick::PingAgain);
        assert!(p.check_alive(ms(t0, 6500), 8, T1500));
        // its timeout while the dialog is shown: shown again (the focus)
        assert_eq!(p.tick(ms(t0, 8000)), Tick::FocusDialog);
        assert_eq!(p.tick(ms(t0, 11500)), Tick::PingAgain);
    }

    #[test]
    fn the_dialogs_tick_sends_nothing_while_a_ping_is_pending_and_keeps_its_cadence() {
        let mut p = Ping::default();
        let t0 = Instant::now();
        let long = Duration::from_millis(7000);
        p.motion(t0, 1, T1500);
        assert_eq!(p.tick(ms(t0, 1500)), Tick::ShowDialog);
        // the show's tick at +5000 pings with a 7000 ms timeout (pending
        // until +12500); the next tick at +10000 is refused, the one at
        // +15000 pings
        assert_eq!(p.tick(ms(t0, 6500)), Tick::PingAgain);
        assert!(p.check_alive(ms(t0, 6500), 2, long));
        assert_eq!(p.tick(ms(t0, 11500)), Tick::Nothing, "pending: nothing");
        assert_eq!(p.tick(ms(t0, 13500)), Tick::FocusDialog);
        assert_eq!(p.tick(ms(t0, 16499)), Tick::Nothing);
        assert_eq!(p.tick(ms(t0, 16500)), Tick::PingAgain, "the cadence held");
    }

    #[test]
    fn the_401st_motion_counting_the_one_that_pinged_makes_it_not_alive_without_a_dialog() {
        let mut p = Ping::default();
        let t = Instant::now();
        assert!(p.motion(t, 1, T1500));
        assert_eq!(p.motions, 1, "the motion that sent the ping counts");
        for _ in 0..399 {
            assert!(!p.motion(t, 2, T1500));
        }
        assert!(p.alive, "1 + 399 motions: alive");
        assert!(!p.motion(t, 2, T1500));
        assert!(
            !p.alive && !p.dialog,
            "1 + 400 motions: not alive, no dialog"
        );
        assert_eq!(p.tick(ms(t, 1499)), Tick::Nothing);
        assert_eq!(
            p.tick(ms(t, 1500)),
            Tick::ShowDialog,
            "the dialog at the timeout"
        );
    }

    #[test]
    fn pings_from_a_press_or_a_close_start_the_count_at_zero() {
        let mut p = Ping::default();
        let t = Instant::now();
        assert!(p.check_alive(t, 5, T1500));
        assert_eq!(p.motions, 0);
        for _ in 0..400 {
            p.motion(t, 6, T1500);
        }
        assert!(
            p.alive,
            "400 motions after a press's ping are not more than 400"
        );
        p.motion(t, 6, T1500);
        assert!(!p.alive);
    }

    #[test]
    fn a_not_alive_window_with_its_dialog_hidden_is_pinged_by_motion() {
        let mut p = Ping::default();
        let t = Instant::now();
        p.motion(t, 1, T1500);
        p.tick(ms(t, 1500));
        assert!(
            !p.motion(ms(t, 1600), 2, T1500),
            "not while the dialog shows"
        );
        assert_eq!(p.motions, 1, "nor counted");
        p.wait_done(ms(t, 2000), T1500);
        assert!(p.motion(ms(t, 2100), 3, T1500), "after WAIT: pinged again");
        assert_eq!(p.pong(3), Some((false, false)), "alive again");
        assert!(p.alive && p.reshow.is_none(), "the re-show is cancelled");
    }

    #[test]
    fn timeout_zero_sends_nothing_and_a_wait_reshows_after_the_timeout() {
        let mut p = Ping::default();
        let t = Instant::now();
        assert!(!p.motion(t, 1, Duration::ZERO));
        assert_eq!(p.motions, 0, "timeout 0: not even counted");
        p.motion(t, 1, T1500);
        p.tick(ms(t, 1500));
        assert!(p.dialog);
        p.wait_done(ms(t, 1600), T1500);
        assert!(!p.dialog);
        assert_eq!(p.tick(ms(t, 3099)), Tick::Nothing);
        assert_eq!(p.tick(ms(t, 3100)), Tick::ShowDialog);
        // a second WAIT keeps a re-show that is armed already
        p.wait_done(ms(t, 3200), T1500);
        p.reshow = Some(ms(t, 4000));
        p.wait_done(ms(t, 3300), T1500);
        assert_eq!(p.reshow, Some(ms(t, 4000)));
        // a WAIT with timeout 0 arms none
        let mut q = Ping::default();
        q.motion(t, 1, T1500);
        q.tick(ms(t, 1500));
        q.wait_done(ms(t, 1600), Duration::ZERO);
        assert!(q.reshow.is_none());
    }

    #[test]
    fn a_pending_ping_keeps_the_timeout_it_was_sent_with() {
        let mut p = Ping::default();
        let t = Instant::now();
        p.motion(t, 1, Duration::from_millis(5000));
        assert_eq!(p.tick(ms(t, 1500)), Tick::Nothing, "not the new value");
        assert_eq!(p.tick(ms(t, 5000)), Tick::ShowDialog);
    }

    #[test]
    fn a_pong_hides_the_dialog_and_force_close_keeps_the_pending_ping() {
        let mut p = Ping::default();
        let t = Instant::now();
        p.motion(t, 1, T1500);
        p.tick(ms(t, 1500));
        assert_eq!(p.tick(ms(t, 6500)), Tick::PingAgain);
        p.check_alive(ms(t, 6500), 2, T1500);
        assert_eq!(p.pong(2), Some((false, true)), "the dialog is hidden");
        assert!(p.alive && !p.dialog && p.pending.is_none());
        assert!(!p.drops_input());
        // FORCE_CLOSE whose kill did not take: the pending ping's timeout
        // shows the dialog again
        p.motion(ms(t, 7000), 3, T1500);
        p.tick(ms(t, 8500));
        p.check_alive(ms(t, 13500), 4, T1500);
        p.force_done();
        assert!(!p.dialog && p.pending == Some(4));
        assert_eq!(p.tick(ms(t, 15000)), Tick::ShowDialog);
    }
}
