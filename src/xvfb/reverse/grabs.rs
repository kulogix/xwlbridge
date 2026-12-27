//! Keyboard grabs of shown windows, by mutter's policy (`grabpolicy`): the
//! rules in force, the `_XWAYLAND_MAY_GRAB_KEYBOARD` announcements, and what
//! an active grab of a shown window would be granted.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use wayland_client::{Connection as WlConnection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::{self, ZwpKeyboardShortcutsInhibitManagerV1},
    zwp_keyboard_shortcuts_inhibitor_v1::{self, ZwpKeyboardShortcutsInhibitorV1},
};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

use super::super::grabpolicy::{self, Rules, Verdict, WmClass};
use super::super::winsync::Request;
use super::super::wmfacts::{Fact, What};
use super::{Role, State};

/// How much of WM_CLASS is read (mutter reads all of it; real ones are a few
/// dozen bytes), in 4-byte units: 64 KiB.
const WM_CLASS_WORDS: u32 = 16 * 1024;

/// How long a grab's verdict waits for the first rules (the watcher's first
/// `gsettings get`, a few milliseconds after the thread starts).
const FIRST_RULES_WAIT: Duration = Duration::from_millis(500);

impl State {
    /// `_XWAYLAND_MAY_GRAB_KEYBOARD`, sent to the root by a client (SDL 3
    /// sends it before `XGrabKeyboard`): whether the window's grabs may be
    /// granted, as mutter reads it ([`grabpolicy::may_grab_value`]).
    pub(super) fn may_grab_message(&mut self, e: &ClientMessageEvent) {
        let Some(value) = grabpolicy::may_grab_value(e.format, &e.data.as_data8()) else {
            crate::vlog!(
                "-showwindows: {:#x} _XWAYLAND_MAY_GRAB_KEYBOARD in format {}: ignored",
                e.window,
                e.format
            );
            return;
        };
        self.set_may_grab(e.window, value);
    }

    /// Records the announcement for the shown window `w`, as mutter takes it
    /// (`handle_other_xevent`, `src/x11/events.c`): as the
    /// `xwayland-may-grab-keyboard` property of the managed window the
    /// message names, which lives as long as that window is managed (here:
    /// shown; an unmap loses it). mutter manages override-redirect windows
    /// too, and drops the message
    /// - for a window it does not manage (one not mapped yet, the root);
    /// - for the `_NET_WM_USER_TIME_WINDOW` of a managed window that is not
    ///   override-redirect, which it sets aside for everything but its
    ///   property changes: a child of the window, as GTK 3 and Qt have it
    ///   (not a shown window here either), or the window itself
    ///   ([`own_user_time_window`]; measured on GNOME 50.1: no grant). It
    ///   never loads that property for an override-redirect window, so such a
    ///   window that names itself keeps its messages (measured: granted).
    ///
    /// A shown window that another one names as its user-time window keeps
    /// its own messages, as on GNOME's Xwayland when it was mapped first
    /// (measured: granted); one named before it was mapped is not mapped
    /// there at all.
    pub(super) fn set_may_grab(&mut self, w: Window, value: bool) {
        let v = u8::from(value);
        if self.may_grab_flag(w).is_none() {
            crate::vlog!(
                "-showwindows: {w:#x} _XWAYLAND_MAY_GRAB_KEYBOARD {v}: not a shown window, ignored"
            );
            return;
        }
        let (x, atom) = (&self.x, self.atoms.net_wm_user_time_window);
        if own_user_time_window(self.shown_override_redirect(w), w, || {
            read_user_time_window(x, atom, w)
        }) {
            crate::vlog!(
                "-showwindows: {w:#x} _XWAYLAND_MAY_GRAB_KEYBOARD {v}: the window is its own _NET_WM_USER_TIME_WINDOW, which mutter sets aside, ignored"
            );
            return;
        }
        let Some(flag) = self.may_grab_flag(w) else {
            return;
        };
        let was = flag.replace(value);
        let Some((class, verdict)) = self.grab_verdict(w) else {
            return;
        };
        let effect = effect(&verdict);
        match was {
            // the same again
            Some(old) if old == value => crate::vlog!(
                "-showwindows: {w:#x} ({class}) sets _XWAYLAND_MAY_GRAB_KEYBOARD {v} again; {effect} ({verdict})"
            ),
            // the first one, and the default it was
            None if !value => crate::vlog!(
                "-showwindows: {w:#x} ({class}) sets _XWAYLAND_MAY_GRAB_KEYBOARD {v}; {effect} ({verdict})"
            ),
            _ => crate::log!(
                "-showwindows: {w:#x} ({class}) sets _XWAYLAND_MAY_GRAB_KEYBOARD {v}; {effect} ({verdict})"
            ),
        }
        self.announce_shortcuts_grant(w);
    }

    /// The announcement last recorded for the shown window `w` (None in it:
    /// none yet); None: `w` is not shown.
    fn may_grab_flag(&mut self, w: Window) -> Option<&mut Option<bool>> {
        if w == self.root {
            None
        } else if let Some(s) = self.windows.get_mut(&w) {
            Some(&mut s.may_grab_keyboard)
        } else {
            self.canvas
                .as_mut()
                .and_then(|c| c.members.get_mut(&w))
                .map(|m| &mut m.may_grab_keyboard)
        }
    }

    /// Whether the shown window `w` is override-redirect, as mutter records it
    /// once, when it manages the window: a popup (only override-redirect
    /// windows are shown as one), or an override-redirect `-showscreen`
    /// member.
    fn shown_override_redirect(&self, w: Window) -> bool {
        match self.windows.get(&w) {
            Some(s) => matches!(s.role, Role::Popup { .. }),
            None => self
                .canvas
                .as_ref()
                .and_then(|c| c.members.get(&w))
                .is_some_and(|m| m.override_redirect),
        }
    }

    /// Whether the extension is there with `shortcuts-inhibit`: its
    /// `SetShortcutsInhibitGrant` makes a granted grab's inhibitor silent.
    fn has_shortcuts_grant(&self) -> bool {
        self.sync
            .as_ref()
            .is_some_and(|s| s.available && s.has("shortcuts-inhibit"))
    }

    /// Tells the desktop `w`'s grant verdict when it differs from what was
    /// told: true (grant), or false only to revoke a told true.
    fn tell_shortcuts_grant(&mut self, w: Window, granted: bool) {
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        let told = s.grant_told;
        if told == Some(granted) || (!granted && told != Some(true)) {
            return;
        }
        let Some(sync) = self.sync.as_mut() else {
            return;
        };
        sync.tell(Request::SetShortcutsInhibitGrant { xid: w, granted });
        if let Some(s) = self.windows.get_mut(&w) {
            s.grant_told = Some(granted);
            if !granted {
                s.grant_confirmed = Some(false);
            }
        }
    }

    /// Tells `w`'s verdict now, when the extension has the feature (at show,
    /// on an announcement, and when the rules change).
    pub(super) fn announce_shortcuts_grant(&mut self, w: Window) {
        if !self.has_shortcuts_grant() {
            return;
        }
        // Only a toplevel is tracked by the extension: a popup's tag never
        // is, so telling it would park a pending entry there for 60 s.
        if !self
            .windows
            .get(&w)
            .is_some_and(|s| matches!(s.role, Role::Toplevel(_)))
        {
            return;
        }
        if let Some((_, verdict)) = self.grab_verdict(w) {
            self.tell_shortcuts_grant(w, verdict.granted());
        }
    }

    /// A toplevel was just shown: tell its verdict if the rules are already
    /// known (never wait for the first rules here: `apply_grab_rules` tells
    /// them once they come).
    pub(super) fn announce_shortcuts_grant_at_show(&mut self, w: Window) {
        if self.grab_rules.is_none()
            || !self
                .windows
                .get(&w)
                .is_some_and(|s| matches!(s.role, Role::Toplevel(_)))
        {
            return;
        }
        self.announce_shortcuts_grant(w);
    }

    /// The extension answered `SetShortcutsInhibitGrant` for `w`: a true
    /// grant makes a waiting grab's inhibitor now; false is only a revoke.
    pub(super) fn shortcuts_grant(&mut self, w: Window, granted: bool) {
        if let Some(s) = self.windows.get_mut(&w) {
            s.grant_confirmed = Some(granted);
            s.grant_failed = false;
        }
        if !granted {
            return;
        }
        let clients: Vec<u32> = self.keyboard_grabs.targeting(w).collect();
        for c in clients {
            self.resolve_grab(c);
        }
    }

    /// The extension refused `SetShortcutsInhibitGrant` for `w`: a grab that
    /// waited falls back to GNOME's dialog at once.
    pub(super) fn shortcuts_grant_failed(&mut self, w: Window) {
        if let Some(s) = self.windows.get_mut(&w) {
            s.grant_failed = true;
        }
        let clients: Vec<u32> = self.keyboard_grabs.targeting(w).collect();
        for c in clients {
            self.resolve_grab(c);
        }
    }

    /// With `-verbose`: what a keyboard grab of the window just shown would
    /// get (the first question when a VM viewer does not get Super).
    pub(super) fn note_grab_verdict(&mut self, w: Window) {
        if crate::LOG_LEVEL.load(std::sync::atomic::Ordering::Relaxed) < 2 {
            return;
        }
        if let Some((class, verdict)) = self.grab_verdict(w) {
            crate::vlog!(
                "-showwindows: {w:#x} ({class}) shown: {} ({verdict})",
                effect(&verdict)
            );
        }
    }

    /// What mutter would decide for an active keyboard grab of the shown
    /// window `w` now (`meta_xwayland_grab_is_granted`: its WM_CLASS now, its
    /// announcement, the rules in force), and the WM_CLASS it was decided
    /// on. None: `w` is not shown.
    pub(super) fn grab_verdict(&mut self, w: Window) -> Option<(WmClass, Verdict)> {
        let may_grab = *self.may_grab_flag(w)? == Some(true);
        let class = read_wm_class(&self.x, w);
        let verdict = grabpolicy::verdict(self.grab_rules(), &class, may_grab);
        Some((class, verdict))
    }

    /// The rules in force: the latest the watcher sent; before the first one,
    /// a short wait for it, then the system list alone.
    fn grab_rules(&mut self) -> &Rules {
        self.poll_grab_rules();
        if self.grab_rules.is_none() {
            match self
                .grab_rules_rx
                .as_ref()
                .and_then(|rx| rx.recv_timeout(FIRST_RULES_WAIT).ok())
            {
                Some(r) => self.apply_grab_rules(r),
                None => crate::warning!(
                    "-showwindows: xwayland-grab-access-rules not read yet: the bridge's verdicts use mutter's system list alone until it is read"
                ),
            }
        }
        self.grab_rules.get_or_insert_with(|| {
            let (system, origin) = grabpolicy::system_rules();
            Rules::new(&system, &origin, Vec::new(), "not read yet")
        })
    }

    /// Takes the watcher's latest rules (once per dispatch, and before every
    /// verdict, so a grab right after a change sees it).
    pub(super) fn poll_grab_rules(&mut self) {
        let mut last = None;
        if let Some(rx) = self.grab_rules_rx.as_ref() {
            while let Ok(r) = rx.try_recv() {
                last = Some(r);
            }
        }
        if let Some(r) = last {
            self.apply_grab_rules(r);
        }
    }

    pub(super) fn apply_grab_rules(&mut self, r: Rules) {
        let list = |v: Vec<&str>| format!("{v:?}");
        if self.grab_rules.is_none() {
            crate::log!(
                "-showwindows: mutter's rules for X keyboard grabs: the system list {:?} ({}), xwayland-grab-access-rules {:?} ({}); allowed {}, denied {}",
                r.system,
                r.system_origin,
                r.user,
                r.user_origin,
                list(r.allowed().collect()),
                list(r.denied().collect()),
            );
        } else if self.grab_rules.as_ref() != Some(&r) {
            crate::log!(
                "-showwindows: xwayland-grab-access-rules is now {:?} ({}): allowed {}, denied {}",
                r.user,
                r.user_origin,
                list(r.allowed().collect()),
                list(r.denied().collect()),
            );
        }
        let changed = self.grab_rules.as_ref() != Some(&r);
        self.grab_rules = Some(r);
        if changed {
            // A rule change may change every shown toplevel's verdict: tell
            // the desktop only what differs (a denied one only revokes a
            // told grant).
            let windows: Vec<Window> = self
                .windows
                .iter()
                .filter(|(_, s)| matches!(s.role, Role::Toplevel(_)))
                .map(|(w, _)| *w)
                .collect();
            for w in windows {
                self.announce_shortcuts_grant(w);
            }
        }
    }
}

/// What the verdict means where mutter applies it (the log's words).
fn effect(v: &Verdict) -> &'static str {
    if v.granted() {
        "on GNOME's own Xwayland a keyboard grab of it would take the desktop's shortcuts"
    } else {
        "on GNOME's own Xwayland a keyboard grab of it would leave the desktop its shortcuts"
    }
}

/// Whether mutter sets a message to the managed window `w` aside as one to
/// its own `_NET_WM_USER_TIME_WINDOW`: when `w` is not override-redirect and
/// that property (`user_time_window`, read only then) names `w` itself.
/// mutter loads the property only for windows that are not override-redirect
/// (its hook has no `INCLUDE_OR`, `src/x11/window-props.c`), so an
/// override-redirect window's user-time window stays None there.
fn own_user_time_window(
    override_redirect: bool,
    w: Window,
    user_time_window: impl FnOnce() -> Option<Window>,
) -> bool {
    !override_redirect && user_time_window() == Some(w)
}

/// `w`'s `_NET_WM_USER_TIME_WINDOW` (`atom`) as mutter reads it
/// (`window_from_results`: type WINDOW, format 32, at least one value; the
/// first). None: none, or not such a value.
pub(super) fn read_user_time_window(x: &RustConnection, atom: u32, w: Window) -> Option<Window> {
    let r = x
        .get_property(false, w, atom, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    if r.type_ != u32::from(AtomEnum::WINDOW) || r.format != 32 {
        return None;
    }
    r.value32()?.next()
}

/// `w`'s WM_CLASS as mutter reads it ([`WmClass::from_property`]).
pub(super) fn read_wm_class(x: &RustConnection, w: Window) -> WmClass {
    let reply = x
        .get_property(
            false,
            w,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            0,
            WM_CLASS_WORDS,
        )
        .map(|c| c.reply());
    let Ok(Ok(r)) = reply else {
        return WmClass::default();
    };
    WmClass::from_property(r.type_ == u32::from(AtomEnum::STRING), r.format, &r.value)
}

/// An X client's active keyboard grab, as its successful `GrabKeyboard` or
/// `XIGrabDevice` declared it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeyboardGrab {
    pub client: u32,
    /// The master keyboard it holds: GrabKeyboard's is the one paired with the
    /// client's ClientPointer (the core keyboard unless the client was given
    /// the reverse master), XIGrabDevice's the one it names.
    pub device: u16,
    /// The grab window the request named.
    pub window: Window,
    /// The X request time (RECORD's FromClientTime).
    pub time: u32,
    /// The shown window whose surface holds the inhibitor: the grab window's
    /// toplevel (a popup's parent), the client's focused or first toplevel
    /// for a root grab, or the screen window with `-showscreen`. None while
    /// no suitable surface is shown yet.
    pub target: Option<Window>,
    /// The user restored the desktop's shortcuts (the inhibitor's
    /// `inactive`, Super+Escape): no inhibitor until a new grab.
    pub restored: bool,
    /// When the grab fact arrived (the wait for the inhibitor is measured
    /// from here).
    pub started: Instant,
    /// The "waiting for the extension's grant" line was logged for it.
    pub waited: bool,
    /// The windows it hangs on (`State::grab_windows`).
    pub on: Vec<Window>,
}

/// The active keyboard grabs, one per client (a later grab by the same client
/// replaces the earlier one, as in X).
#[derive(Clone, Debug, Default)]
pub(super) struct KeyboardGrabs {
    grabs: HashMap<u32, KeyboardGrab>,
}

impl KeyboardGrabs {
    /// `grab` replaces the client's earlier one; the earlier one, if any.
    fn start(&mut self, grab: KeyboardGrab) -> Option<KeyboardGrab> {
        self.grabs.insert(grab.client, grab)
    }

    fn end(&mut self, client: u32) -> Option<KeyboardGrab> {
        self.grabs.remove(&client)
    }

    /// The clients whose grab hangs on `w` (the grab window, or one it is
    /// in), or whose inhibitor is on it: X ends an active grab when its window
    /// can no longer be seen.
    fn at(&self, w: Window) -> impl Iterator<Item = u32> + '_ {
        self.grabs
            .iter()
            .filter(move |(_, g)| g.window == w || g.target == Some(w) || g.on.contains(&w))
            .map(|(c, _)| *c)
    }

    fn clear(&mut self) -> Vec<KeyboardGrab> {
        self.grabs.drain().map(|(_, g)| g).collect()
    }

    fn get(&self, client: u32) -> Option<&KeyboardGrab> {
        self.grabs.get(&client)
    }

    fn get_mut(&mut self, client: u32) -> Option<&mut KeyboardGrab> {
        self.grabs.get_mut(&client)
    }

    fn clients(&self) -> impl Iterator<Item = u32> + '_ {
        self.grabs.keys().copied()
    }

    fn pending(&self) -> impl Iterator<Item = u32> + '_ {
        self.grabs
            .iter()
            .filter(|(_, g)| g.target.is_none())
            .map(|(c, _)| *c)
    }

    fn targeting(&self, w: Window) -> impl Iterator<Item = u32> + '_ {
        self.grabs
            .iter()
            .filter(move |(_, g)| g.target == Some(w))
            .map(|(c, _)| *c)
    }

    fn is_empty(&self) -> bool {
        self.grabs.is_empty()
    }

    /// Whether some client holds master keyboard `device` grabbed.
    pub fn holds(&self, device: u16) -> bool {
        self.grabs.values().any(|g| g.device == device)
    }
}

impl State {
    /// One fact a client asked of the window manager: an active keyboard
    /// grab that succeeded starts (or replaces) the client's, an ungrab or
    /// the client's end stops it (`grabpolicy`, `wmfacts`).
    pub(super) fn keyboard_grab_fact(&mut self, f: &Fact) {
        // whatever its status: the core keyboard's route asks the X server
        // itself (`coreroute`)
        if matches!(
            f.what,
            What::GrabKeyboard { .. }
                | What::XiGrabDevice { .. }
                | What::UngrabKeyboard { .. }
                | What::XiUngrabDevice { .. }
                | What::ClientGone
        ) {
            self.core_route.changed();
        }
        match &f.what {
            What::GrabKeyboard { window, status, .. } => {
                if *status == 0 {
                    let device = self.core_grab_keyboard(f.client, *window);
                    self.keyboard_grab_started(f.client, device, *window, f.time);
                }
            }
            What::XiGrabDevice {
                deviceid,
                window,
                status,
                ..
            } => {
                if *status == 0 && self.master_keyboard(*deviceid) {
                    self.keyboard_grab_started(f.client, *deviceid, *window, f.time);
                }
            }
            What::UngrabKeyboard { .. } => {
                self.keyboard_grab_ended(f.client, f.time, "UngrabKeyboard")
            }
            What::XiUngrabDevice { deviceid, .. } => {
                if self.master_keyboard(*deviceid) {
                    self.keyboard_grab_ended(f.client, f.time, "XIUngrabDevice");
                }
            }
            What::ClientGone => self.keyboard_grab_ended(f.client, 0, "the client went away"),
            _ => {}
        }
    }

    /// Whether `deviceid` is a master keyboard, as Xwayland hooks only those
    /// (`xwayland-input.c:2042-2046`). Asked once (`XIQueryDevice`).
    fn master_keyboard(&mut self, deviceid: u16) -> bool {
        if self.master_keyboards.is_none() {
            let masters = match self
                .x
                .xinput_xi_query_device(xinput::Device::ALL)
                .map(|c| c.reply())
            {
                Ok(Ok(r)) => r
                    .infos
                    .into_iter()
                    .filter(|d| d.type_ == xinput::DeviceType::MASTER_KEYBOARD)
                    .map(|d| d.deviceid)
                    .collect(),
                _ => {
                    crate::warning!(
                        "-showwindows: can't ask XInput for the master keyboards: XI2 keyboard grabs are not followed"
                    );
                    Default::default()
                }
            };
            self.master_keyboards = Some(masters);
        }
        self.master_keyboards
            .as_ref()
            .is_some_and(|m| m.contains(&deviceid))
    }

    /// The master keyboard `client`'s core GrabKeyboard on `window` took: the
    /// one paired with its ClientPointer (`PickKeyboard`). What can be asked
    /// is the ClientPointer of now, not of the grab: see
    /// [`State::only_the_core_keyboard_is_held`].
    fn core_grab_keyboard(&self, client: u32, window: Window) -> u16 {
        if self.core_grab_reverse(client, window) && !self.only_the_core_keyboard_is_held() {
            self.devs.keyboard
        } else {
            super::coreroute::CORE_KEYBOARD
        }
    }

    /// Whether `client`, whose core grab on `window` it is, has the reverse
    /// pointer as its ClientPointer. The X server says it for any resource of
    /// the client (XIGetClientPointer): the grab window if it is the client's,
    /// else a window of the client's this thread knows. A client with none of
    /// those created no top-level that is not override-redirect, so it has the
    /// core pointer (`adopt_at_create`).
    pub(super) fn core_grab_reverse(&self, client: u32, window: Window) -> bool {
        let owned = |w: &Window| self.client_of(*w) == client;
        let known = std::iter::once(window)
            .filter(owned)
            .chain(self.windows.keys().copied().filter(owned))
            .chain(self.adopted_damage.keys().copied().filter(owned));
        for w in known {
            if let Ok(Ok(r)) = self.x.xinput_xi_get_client_pointer(w).map(|c| c.reply()) {
                return r.set && r.deviceid == self.devs.pointer;
            }
        }
        false
    }

    /// Whether the X server has the core keyboard grabbed and the reverse one
    /// not. A client may be given the reverse master just after its grab and
    /// before the grab's fact is read here (rofi asks for its keyboard's
    /// state, `latekbd`, within milliseconds of its grab): its ClientPointer
    /// is the reverse one then, but the grab stays on the core keyboard.
    fn only_the_core_keyboard_is_held(&self) -> bool {
        self.master_grabbed(super::coreroute::CORE_KEYBOARD) == Some(true)
            && self.master_grabbed(self.devs.keyboard) == Some(false)
    }

    fn keyboard_grab_started(&mut self, client: u32, device: u16, window: Window, time: u32) {
        let old = self.keyboard_grabs.start(KeyboardGrab {
            client,
            device,
            window,
            time,
            target: None,
            restored: false,
            started: Instant::now(),
            waited: false,
            on: self.grab_windows(window),
        });
        if let Some(old) = old {
            self.destroy_grab_inhibitor(
                old.target,
                old.time,
                "a new keyboard grab of the client replaced it",
            );
        }
        // X has one active grab of a keyboard: a successful grab ends any other
        // client's of the same master keyboard we still held (its ungrab fact
        // may be lost); the core keyboard and the reverse one each have theirs
        let others: Vec<u32> = self
            .keyboard_grabs
            .clients()
            .filter(|c| *c != client)
            .filter(|c| {
                self.keyboard_grabs
                    .get(*c)
                    .is_some_and(|g| g.device == device)
            })
            .collect();
        for c in others {
            if let Some(g) = self.keyboard_grabs.end(c) {
                self.destroy_grab_inhibitor(
                    g.target,
                    g.time,
                    "another client's keyboard grab became active",
                );
            }
        }
        crate::vlog!(
            "-showwindows: {client:#x} actively grabbed the keyboard on {window:#x} at X request time {time}"
        );
        // (over already? a grab on the root lasts until the client's request)
        if window != self.root {
            self.keyboard_grab_asked(client);
        }
        self.resolve_grab(client);
    }

    fn keyboard_grab_ended(&mut self, client: u32, time: u32, reason: &str) {
        let Some(g) = self.keyboard_grabs.end(client) else {
            return;
        };
        self.destroy_grab_inhibitor(g.target, if time == 0 { g.time } else { time }, reason);
        crate::vlog!(
            "-showwindows: {client:#x} no longer holds the keyboard grab on {:#x} ({reason})",
            g.window
        );
    }

    /// Asks the X server for the grabs that hang on `w` (None: for all of
    /// them), and ends those that are over there (`grabend`).
    pub(super) fn keyboard_grabs_asked(&mut self, w: Option<Window>) {
        let asked: Vec<u32> = match w {
            Some(w) => self.keyboard_grabs.at(w).collect(),
            None => self.keyboard_grabs.clients().collect(),
        };
        for client in asked {
            self.keyboard_grab_asked(client);
        }
    }

    fn keyboard_grab_asked(&mut self, client: u32) {
        if self
            .keyboard_grabs
            .get(client)
            .is_some_and(|g| self.grab_over(g.device, &[g.window]))
        {
            self.core_route.changed();
            self.keyboard_grab_ended(client, 0, "the X server ended it");
        }
    }

    /// The shown window `w` goes: the grabs X ended with it end. One that X
    /// still has (the window is up, and only not shown any more) loses its
    /// surface, and with it the inhibitor, and waits for another.
    pub(super) fn keyboard_grab_window_gone(&mut self, w: Window) {
        self.core_route.changed();
        self.keyboard_grabs_asked(Some(w));
        let left: Vec<u32> = self.keyboard_grabs.targeting(w).collect();
        for client in left {
            if let Some(g) = self.keyboard_grabs.get_mut(client) {
                g.target = None;
                g.waited = false;
                let time = g.time;
                self.destroy_grab_inhibitor(Some(w), time, "its window is not shown any more");
            }
        }
    }

    /// RECORD stopped (or started afresh): what it saw before is unknown, so
    /// no grab of that time is inhibited any more.
    pub(super) fn keyboard_grabs_clear(&mut self, reason: &str) {
        self.core_route.changed();
        for g in self.keyboard_grabs.clear() {
            self.destroy_grab_inhibitor(g.target, g.time, reason);
        }
        let left: Vec<Window> = self
            .windows
            .iter()
            .filter(|(_, s)| s.shortcuts.is_some())
            .map(|(w, _)| *w)
            .collect();
        for w in left {
            self.destroy_grab_inhibitor(Some(w), 0, reason);
        }
    }

    /// A shown window appeared: a grab that waited for its surface may have
    /// one now.
    pub(super) fn resolve_pending_keyboard_grabs(&mut self) {
        let clients: Vec<u32> = self.keyboard_grabs.pending().collect();
        for c in clients {
            self.resolve_grab(c);
        }
    }

    /// The rules or a grant changed: every held grab is decided again
    /// (`xwayland-grab-access-rules` is live).
    pub(super) fn refresh_keyboard_grabs(&mut self) {
        if self.keyboard_grabs.is_empty() {
            return;
        }
        let clients: Vec<u32> = self.keyboard_grabs.clients().collect();
        for c in clients {
            self.resolve_grab(c);
        }
    }

    /// Maps `client`'s grab on `grab_window` to the shown surface that holds
    /// the inhibitor, as mutter checks the focus surface (a toplevel, never a
    /// popup, which an inhibitor on would not reach):
    /// - `-showscreen`: the screen;
    /// - the root: the client's shown toplevel with the keyboard, else its
    ///   first shown toplevel;
    /// - otherwise the grab window's root child, a popup's parent toplevel.
    fn grab_target(&self, client: u32, grab_window: Window) -> Option<Window> {
        if self.screen_mode() {
            return Some(self.root);
        }
        if grab_window == self.root {
            return self.focused_or_first_toplevel(client);
        }
        let mut target = self.root_child(grab_window)?;
        for _ in 0..64 {
            let s = self.windows.get(&target)?;
            match &s.role {
                Role::Popup { parent, .. } => target = *parent,
                _ => return Some(target),
            }
        }
        None
    }

    /// The client's shown toplevel with the desktop's keyboard, else its
    /// first shown toplevel in management order.
    fn focused_or_first_toplevel(&self, client: u32) -> Option<Window> {
        if let Some(w) = self.keyboard_on
            && let Some(t) = self.toplevel_of(w)
            && self.windows.get(&t).is_some_and(|s| s.client == client)
        {
            return Some(t);
        }
        self.client_list.as_slice().iter().copied().find(|w| {
            self.windows
                .get(w)
                .is_some_and(|s| s.client == client && matches!(s.role, Role::Toplevel(_)))
        })
    }

    /// `w`'s shown toplevel (itself, or a popup's parent chain).
    pub(super) fn toplevel_of(&self, mut w: Window) -> Option<Window> {
        for _ in 0..64 {
            match &self.windows.get(&w)?.role {
                Role::Popup { parent, .. } => w = *parent,
                Role::Toplevel(_) | Role::Screen { .. } => return Some(w),
            }
        }
        None
    }

    /// `w`'s child of the root (walking up with QueryTree).
    fn root_child(&self, w: Window) -> Option<Window> {
        let mut cur = w;
        for _ in 0..64 {
            if cur == self.root {
                return Some(self.root);
            }
            let tree = self.x.query_tree(cur).ok()?.reply().ok()?;
            if tree.parent == self.root {
                return Some(cur);
            }
            if tree.parent == 0 || tree.parent == cur {
                return None;
            }
            cur = tree.parent;
        }
        None
    }

    /// The shown window whose WM_CLASS and `_XWAYLAND_MAY_GRAB_KEYBOARD`
    /// decide the grab in `-showscreen` mode: the client's focused member,
    /// else its first, or the grab window's member.
    fn screen_member_for(&self, client: u32, grab_window: Window) -> Option<Window> {
        let c = self.canvas.as_ref()?;
        if grab_window != self.root {
            return self.root_child(grab_window);
        }
        if let Some(f) = c.focus
            && c.members.contains_key(&f)
            && self.client_of(f) == client
        {
            return Some(f);
        }
        c.order
            .iter()
            .rev()
            .copied()
            .find(|w| c.members.contains_key(w) && self.client_of(*w) == client)
            .or_else(|| {
                c.members
                    .keys()
                    .copied()
                    .find(|w| self.client_of(*w) == client)
            })
    }

    /// What mutter would decide for `client`'s grab on `grab_window` now.
    fn shortcut_verdict(
        &mut self,
        client: u32,
        grab_window: Window,
        target: Window,
    ) -> Option<Verdict> {
        if self.screen_mode() {
            let source = self.screen_member_for(client, grab_window)?;
            let may_grab = self
                .canvas
                .as_ref()?
                .members
                .get(&source)?
                .may_grab_keyboard
                == Some(true);
            let class = read_wm_class(&self.x, source);
            Some(grabpolicy::verdict(self.grab_rules(), &class, may_grab))
        } else {
            self.grab_verdict(target).map(|(_, v)| v)
        }
    }

    /// `client`'s grab: its surface, then mutter's verdict. Granted: an
    /// inhibitor on it, unless one is there already. Refused: none (and a
    /// held one goes, a deny rule may have appeared).
    fn resolve_grab(&mut self, client: u32) {
        let Some(g) = self.keyboard_grabs.get(client).cloned() else {
            return;
        };
        if g.restored {
            return;
        }
        let target = match g.target {
            Some(t) => Some(t),
            None => self.grab_target(client, g.window),
        };
        if target != g.target
            && let Some(e) = self.keyboard_grabs.get_mut(client)
        {
            e.target = target;
        }
        let Some(target) = target else {
            return;
        };
        let granted = self
            .shortcut_verdict(client, g.window, target)
            .is_some_and(|v| v.granted());
        let held = self
            .windows
            .get(&target)
            .is_some_and(|s| s.shortcuts.is_some());
        if granted {
            if !held {
                let (confirmed, failed) = self.windows.get(&target).map_or((false, false), |s| {
                    (s.grant_confirmed == Some(true), s.grant_failed)
                });
                if !self.has_shortcuts_grant() || confirmed || failed {
                    self.inhibit_shortcuts_on(client, &g, target);
                } else {
                    // A granted grab with the extension's feature: make the
                    // inhibitor only once the desktop has the grant, so no
                    // dialog appears (R shows none). Tell true once; the
                    // request that overtakes the reply is handled after the
                    // grant (gnome-shell runs the method first).
                    self.tell_shortcuts_grant(target, true);
                    if let Some(e) = self.keyboard_grabs.get_mut(client)
                        && !e.waited
                    {
                        e.waited = true;
                        crate::vlog!(
                            "-showwindows: {target:#x} waiting for the extension's grant for {client:#x}'s keyboard grab"
                        );
                    }
                }
            }
        } else if held {
            self.destroy_grab_inhibitor(
                Some(target),
                g.time,
                "xwayland-grab-access-rules do not grant it",
            );
        }
    }

    fn inhibit_shortcuts_on(&mut self, client: u32, g: &KeyboardGrab, target: Window) {
        let Some(manager) = self.shortcuts_manager.clone() else {
            if !self.shortcuts_missing_logged {
                self.shortcuts_missing_logged = true;
                crate::warning!(
                    "-showwindows: the compositor has no zwp_keyboard_shortcuts_inhibit_manager_v1: a keyboard grab of a shown window cannot take the desktop's shortcuts"
                );
            }
            return;
        };
        let Some(seat) = self.seat.clone() else {
            return;
        };
        let Some(surface) = self.windows.get(&target).map(|s| s.surface.clone()) else {
            return;
        };
        // a second inhibitor for the same surface and seat is a protocol
        // error (already_inhibited) that would end every shown window's
        // connection: never make one while one is held
        if self
            .windows
            .get(&target)
            .is_some_and(|s| s.shortcuts.is_some())
        {
            return;
        }
        let inhibitor = manager.inhibit_shortcuts(&surface, &seat, &self.qh, ());
        if let Some(s) = self.windows.get_mut(&target) {
            s.shortcuts = Some(inhibitor);
        }
        crate::log!(
            "-showwindows: {target:#x} keyboard shortcuts inhibited: {client:#x} grabbed the keyboard on {:#x} at X request time {} (mutter's xwayland-grab-access-rules grant it)",
            g.window,
            g.time
        );
    }

    fn destroy_grab_inhibitor(&mut self, target: Option<Window>, time: u32, reason: &str) {
        let Some(target) = target else {
            return;
        };
        let Some(s) = self.windows.get_mut(&target) else {
            return;
        };
        let Some(inhibitor) = s.shortcuts.take() else {
            return;
        };
        inhibitor.destroy();
        crate::log!(
            "-showwindows: {target:#x} keyboard shortcuts restored: {reason} (grab request time {time})"
        );
    }

    /// The window whose surface holds `inhibitor`, if still shown.
    fn shortcut_window(&self, inhibitor: &ZwpKeyboardShortcutsInhibitorV1) -> Option<Window> {
        self.windows
            .iter()
            .find(|(_, s)| {
                s.shortcuts
                    .as_ref()
                    .is_some_and(|i| i.id() == inhibitor.id())
            })
            .map(|(w, _)| *w)
    }

    /// The compositor inhibited the shortcuts for a surface: the grab took
    /// effect.
    pub(super) fn shortcuts_active(&mut self, inhibitor: &ZwpKeyboardShortcutsInhibitorV1) {
        if let Some(w) = self.shortcut_window(inhibitor) {
            let ms = self
                .keyboard_grabs
                .targeting(w)
                .filter_map(|c| self.keyboard_grabs.get(c))
                .map(|g| g.started.elapsed().as_secs_f64() * 1000.0)
                .reduce(f64::max);
            match ms {
                Some(ms) => crate::vlog!(
                    "-showwindows: {w:#x} keyboard shortcuts are inhibited now ({ms:.1} ms after the grab fact)"
                ),
                None => crate::vlog!("-showwindows: {w:#x} keyboard shortcuts are inhibited now"),
            }
        }
    }

    /// The compositor restored its own shortcuts (the user pressed
    /// Super+Escape): the inhibitor goes, and the grab is `restored` until a
    /// new successful grab, as on Xwayland.
    pub(super) fn shortcuts_inactive(&mut self, inhibitor: &ZwpKeyboardShortcutsInhibitorV1) {
        let Some(w) = self.shortcut_window(inhibitor) else {
            inhibitor.destroy();
            return;
        };
        if let Some(s) = self.windows.get_mut(&w) {
            s.shortcuts = None;
        }
        inhibitor.destroy();
        let clients: Vec<u32> = self.keyboard_grabs.targeting(w).collect();
        for c in clients {
            if let Some(g) = self.keyboard_grabs.get_mut(c) {
                g.restored = true;
                crate::log!(
                    "-showwindows: {w:#x} the user restored the desktop's keyboard shortcuts (Super+Escape); the grab holds no inhibitor until a new one (grab request time {})",
                    g.time
                );
            }
        }
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitManagerV1,
        _: zwp_keyboard_shortcuts_inhibit_manager_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for State {
    fn event(
        state: &mut Self,
        inhibitor: &ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active => state.shortcuts_active(inhibitor),
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive => {
                state.shortcuts_inactive(inhibitor)
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testbed::Bed;
    use super::*;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        ChangeWindowAttributesAux, CreateWindowAux, EventMask, GrabMode, GrabStatus, PropMode,
        WindowClass,
    };
    use x11rb::wrapper::ConnectionExt as _;

    fn window(x: &RustConnection) -> Window {
        let root = x.setup().roots[0].root;
        let w = x.generate_id().unwrap();
        x.create_window(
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
        .unwrap()
        .check()
        .unwrap();
        w
    }

    fn atom(x: &RustConnection, name: &str) -> u32 {
        x.intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    }

    #[test]
    fn wm_class_is_read_from_a_real_x_server_as_mutter_reads_it() {
        let Some(xvfb) = crate::xvfb::tests::TestXvfb::start() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let app = xvfb.connect();
        let us = xvfb.connect();
        let w = window(&app);
        let set = |ty: u32, value: &[u8]| {
            app.change_property8(PropMode::REPLACE, w, AtomEnum::WM_CLASS, ty, value)
                .unwrap()
                .check()
                .unwrap();
        };
        let class = |name: &str, class: &str| WmClass {
            res_name: name.into(),
            res_class: class.into(),
        };
        // none yet
        assert_eq!(read_wm_class(&us, w), WmClass::default());
        // XSetClassHint
        set(AtomEnum::STRING.into(), b"remote-viewer\0Remote-viewer\0");
        assert_eq!(
            read_wm_class(&us, w),
            class("remote-viewer", "Remote-viewer")
        );
        // Latin-1
        set(AtomEnum::STRING.into(), b"caf\xe9\0Caf\xe9\0");
        assert_eq!(read_wm_class(&us, w), class("caf\u{e9}", "Caf\u{e9}"));
        // no NUL: no class
        set(AtomEnum::STRING.into(), b"lonely");
        assert_eq!(read_wm_class(&us, w), class("lonely", ""));
        // UTF8_STRING is not STRING: mutter reads none
        set(atom(&app, "UTF8_STRING"), b"a\0b\0");
        assert_eq!(read_wm_class(&us, w), WmClass::default());
        // format 32: none either
        app.change_property32(
            PropMode::REPLACE,
            w,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            &[0x61],
        )
        .unwrap()
        .check()
        .unwrap();
        assert_eq!(read_wm_class(&us, w), WmClass::default());
        // a long one is read whole (4 KiB instance)
        let long = "n".repeat(4096);
        set(AtomEnum::STRING.into(), format!("{long}\0C\0").as_bytes());
        assert_eq!(read_wm_class(&us, w), class(&long, "C"));
        // a window that is gone
        assert_eq!(read_wm_class(&us, 0x7fff_fff0), WmClass::default());
    }

    #[test]
    fn the_user_time_window_is_read_from_a_real_x_server_as_mutter_reads_it() {
        let Some(xvfb) = crate::xvfb::tests::TestXvfb::start() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let app = xvfb.connect();
        let us = xvfb.connect();
        let w = window(&app);
        let utw = atom(&app, "_NET_WM_USER_TIME_WINDOW");
        let set32 = |ty: u32, v: &[u32]| {
            app.change_property32(PropMode::REPLACE, w, utw, ty, v)
                .unwrap()
                .check()
                .unwrap();
        };
        // none yet
        assert_eq!(read_user_time_window(&us, utw, w), None);
        // GTK 3's: a child
        let child = app.generate_id().unwrap();
        app.create_window(
            0,
            child,
            w,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        set32(AtomEnum::WINDOW.into(), &[child]);
        assert_eq!(read_user_time_window(&us, utw, w), Some(child));
        // the window itself (what set_may_grab ignores)
        set32(AtomEnum::WINDOW.into(), &[w]);
        assert_eq!(read_user_time_window(&us, utw, w), Some(w));
        // the first of several
        set32(AtomEnum::WINDOW.into(), &[child, w]);
        assert_eq!(read_user_time_window(&us, utw, w), Some(child));
        // None is a value: no user-time window
        set32(AtomEnum::WINDOW.into(), &[0]);
        assert_eq!(read_user_time_window(&us, utw, w), Some(0));
        // empty, a wrong type, a wrong format: not a value
        set32(AtomEnum::WINDOW.into(), &[]);
        assert_eq!(read_user_time_window(&us, utw, w), None);
        set32(AtomEnum::CARDINAL.into(), &[w]);
        assert_eq!(read_user_time_window(&us, utw, w), None);
        app.change_property8(
            PropMode::REPLACE,
            w,
            utw,
            AtomEnum::WINDOW,
            &w.to_ne_bytes(),
        )
        .unwrap()
        .check()
        .unwrap();
        assert_eq!(read_user_time_window(&us, utw, w), None);
        // a window that is gone
        assert_eq!(read_user_time_window(&us, utw, 0x7fff_fff0), None);
    }

    #[test]
    fn only_a_window_that_is_not_override_redirect_loses_messages_to_itself() {
        // the rule alone: an override-redirect window's property is not read
        let reads = &std::cell::Cell::new(0);
        let named = |v: Option<Window>| {
            move || {
                reads.set(reads.get() + 1);
                v
            }
        };
        assert!(own_user_time_window(false, 7, named(Some(7))));
        assert!(!own_user_time_window(false, 7, named(Some(8))));
        assert!(!own_user_time_window(false, 7, named(Some(0))));
        assert!(!own_user_time_window(false, 7, named(None)));
        assert_eq!(reads.get(), 4);
        assert!(!own_user_time_window(true, 7, named(Some(7))));
        assert_eq!(reads.get(), 4);

        // on a real X server, the window's kind as `consider` reads it (an
        // override-redirect window is shown as a popup or an
        // override-redirect -showscreen member)
        let Some(xvfb) = crate::xvfb::tests::TestXvfb::start() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let app = xvfb.connect();
        let us = xvfb.connect();
        let utw = atom(&app, "_NET_WM_USER_TIME_WINDOW");
        let managed = window(&app);
        let or = app.generate_id().unwrap();
        app.create_window(
            0,
            or,
            app.setup().roots[0].root,
            0,
            0,
            10,
            10,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )
        .unwrap()
        .check()
        .unwrap();
        for w in [managed, or] {
            app.change_property32(PropMode::REPLACE, w, utw, AtomEnum::WINDOW, &[w])
                .unwrap()
                .check()
                .unwrap();
            app.map_window(w).unwrap().check().unwrap();
        }
        let set_aside = |w: Window| {
            let a = us.get_window_attributes(w).unwrap().reply().unwrap();
            own_user_time_window(a.override_redirect, w, || {
                read_user_time_window(&us, utw, w)
            })
        };
        // both name themselves; mutter sets aside the managed one's message
        // alone
        assert!(set_aside(managed));
        assert!(!set_aside(or));
    }

    #[test]
    fn the_announcement_reaches_a_root_listener_as_sdl3_sends_it() {
        let Some(xvfb) = crate::xvfb::tests::TestXvfb::start() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        // the reverse thread's root selection
        let us = xvfb.connect();
        let root = us.setup().roots[0].root;
        us.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::STRUCTURE_NOTIFY),
        )
        .unwrap()
        .check()
        .unwrap();
        let app = xvfb.connect();
        let w = window(&app);
        let may = atom(&app, "_XWAYLAND_MAY_GRAB_KEYBOARD");
        assert_eq!(atom(&us, "_XWAYLAND_MAY_GRAB_KEYBOARD"), may);
        // X11_SetWindowKeyboardGrab: window = the grab window, format 32,
        // l[0] = 1, to the root with SubstructureNotify|SubstructureRedirect
        let mask = EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT;
        let send = |format: u8, data: [u8; 20]| {
            let ev = ClientMessageEvent::new(format, w, may, data);
            app.send_event(false, root, mask, ev)
                .unwrap()
                .check()
                .unwrap();
        };
        let mut one = [0u8; 20];
        one[..4].copy_from_slice(&1u32.to_ne_bytes());
        send(32, one);
        send(32, [0; 20]);
        // format 8: the last byte of Xlib's l[0] (byte 7 on a 64-bit host)
        let mut byte = [0u8; 20];
        byte[std::mem::size_of::<std::ffi::c_long>() - 1] = 1;
        send(8, byte);
        let mut got = Vec::new();
        while got.len() < 3 {
            match us.wait_for_event().unwrap() {
                Event::ClientMessage(e) if e.type_ == may => {
                    assert_eq!(e.window, w);
                    got.push(grabpolicy::may_grab_value(e.format, &e.data.as_data8()));
                }
                _ => {}
            }
        }
        assert_eq!(got, [Some(true), Some(false), Some(true)]);
    }

    fn grab_fact(client: u32, time: u32, window: Window, status: u8) -> Fact {
        Fact {
            client,
            time,
            what: What::GrabKeyboard {
                window,
                owner_events: false,
                pointer_mode: 1,
                keyboard_mode: 1,
                grab_time: time,
                status,
            },
        }
    }

    /// The client's successful GrabKeyboard on `window`, made in X too, as the
    /// bridge asks the X server for it.
    fn grab(bed: &mut Bed, client: u32, time: u32, window: Window) {
        grab_in_x(bed, window);
        bed.state
            .keyboard_grab_fact(&grab_fact(client, time, window, 0));
    }

    fn grab_in_x(bed: &Bed, window: Window) {
        let how = GrabMode::ASYNC;
        let c = &bed.client;
        let r = c.grab_keyboard(false, window, x11rb::CURRENT_TIME, how, how);
        assert_eq!(r.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    }

    fn ungrab_fact(client: u32, time: u32) -> Fact {
        Fact {
            client,
            time,
            what: What::UngrabKeyboard { grab_time: time },
        }
    }

    #[test]
    fn keyboard_grabs_are_one_per_client_and_end_with_their_window() {
        let mut g = KeyboardGrabs::default();
        let first = KeyboardGrab {
            client: 1,
            device: 3,
            window: 0x10,
            time: 7,
            target: None,
            restored: false,
            started: Instant::now(),
            waited: false,
            on: vec![0x10],
        };
        assert!(g.start(first.clone()).is_none());
        // a later grab by the same client replaces it
        let mut second = first.clone();
        second.window = 0x11;
        second.time = 9;
        second.on = vec![0x11, 0x20];
        assert_eq!(g.start(second.clone()), Some(first.clone()));
        assert_eq!(g.get(1), Some(&second));
        // a grab hangs on its grab window and on the windows that one is in
        for w in [0x11, 0x20] {
            assert_eq!(g.at(w).collect::<Vec<_>>(), vec![1], "{w:#x}");
        }
        assert_eq!(g.at(0x10).count(), 0, "the replaced one's");
        assert_eq!(g.end(1), Some(second.clone()));
        assert!(g.is_empty());
        // and on its target surface (a popup's parent)
        let mut child = second.clone();
        child.window = 0x12;
        child.on = vec![0x12];
        child.target = Some(0x20);
        g.start(child.clone());
        assert_eq!(g.pending().count(), 0);
        assert_eq!(g.targeting(0x20).collect::<Vec<_>>(), vec![1]);
        assert_eq!(g.at(0x20).collect::<Vec<_>>(), vec![1]);
        assert_eq!(g.end(1), Some(child));
        assert!(g.is_empty());
        // the client going ends its grab alone
        g.start(first.clone());
        g.start(KeyboardGrab {
            client: 2,
            device: 3,
            window: 0x30,
            time: 8,
            target: None,
            restored: false,
            started: Instant::now(),
            waited: false,
            on: vec![0x30],
        });
        assert_eq!(g.end(1), Some(first));
        assert_eq!(g.clients().collect::<Vec<_>>(), vec![2]);
        assert_eq!(g.clear().len(), 1);
        assert!(g.is_empty());
    }

    #[test]
    fn a_granted_grab_inhibits_the_shown_toplevel_until_ungrab_restore_or_its_end() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        assert!(bed.state.windows.contains_key(&w), "the window is shown");
        let client = bed.state.client_of(w);
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        // the window announces that its grabs may take the shortcuts
        bed.state.set_may_grab(w, true);

        // a successful GrabKeyboard -> one inhibitor on the toplevel's surface
        grab(&mut bed, client, 10, w);
        bed.settle();
        {
            let books = bed.mutter.books();
            assert_eq!(books.inhibits.len(), 1);
            assert_eq!(books.inhibits[0].1, surface);
            assert_eq!(books.inhibitors.len(), 1);
        }
        assert!(bed.state.windows[&w].shortcuts.is_some());

        // a failed reply (AlreadyGrabbed, InvalidTime, NotViewable, Frozen)
        // creates none and keeps the held one
        for status in 1..=4 {
            bed.state
                .keyboard_grab_fact(&grab_fact(client, 11, w, status));
            bed.settle();
            assert_eq!(bed.mutter.books().inhibits.len(), 1);
            assert!(bed.state.windows[&w].shortcuts.is_some());
        }

        // UngrabKeyboard -> the inhibitor goes
        bed.state.keyboard_grab_fact(&ungrab_fact(client, 20));
        bed.settle();
        assert!(bed.mutter.books().inhibitors.is_empty());
        assert!(bed.state.windows[&w].shortcuts.is_none());
        assert!(bed.state.keyboard_grabs.get(client).is_none());

        // a new successful grab -> a new inhibitor
        grab(&mut bed, client, 30, w);
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 2);

        // inactive (Super+Escape): destroy it, and do not make another
        // until a new grab, as on Xwayland
        let inhibitor = bed.state.windows[&w].shortcuts.clone().expect("held");
        bed.state.shortcuts_inactive(&inhibitor);
        bed.settle();
        assert!(bed.mutter.books().inhibitors.is_empty());
        assert!(bed.state.keyboard_grabs.get(client).unwrap().restored);
        bed.state.refresh_keyboard_grabs();
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 2);

        // a new grab replaces the restored one: a new inhibitor
        grab(&mut bed, client, 40, w);
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 3);

        // the client going ends the grab with the inhibitor
        bed.state.keyboard_grab_fact(&Fact {
            client,
            time: 0,
            what: What::ClientGone,
        });
        bed.settle();
        assert!(bed.mutter.books().inhibitors.is_empty());
    }

    #[test]
    fn a_refused_grab_inhibits_nothing_and_a_grab_on_a_child_uses_its_toplevel() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        // no WM_CLASS and no announcement: mutter would refuse it
        grab(&mut bed, client, 5, w);
        bed.settle();
        assert!(bed.mutter.books().inhibits.is_empty());
        assert!(bed.state.windows[&w].shortcuts.is_none());
        // the client's announcement alone grants it
        bed.state.set_may_grab(w, true);
        bed.state.refresh_keyboard_grabs();
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 1);
        // a deny rule that appears destroys the held inhibitor
        bed.state.set_may_grab(w, false);
        bed.state.refresh_keyboard_grabs();
        bed.settle();
        assert!(bed.mutter.books().inhibitors.is_empty());

        // a grab on a child window uses the child's toplevel, not the child
        let child = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                child,
                w,
                1,
                1,
                20,
                20,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        bed.client.map_window(child).unwrap();
        bed.settle();
        bed.state.set_may_grab(w, true);
        grab(&mut bed, client, 6, child);
        bed.settle();
        {
            let books = bed.mutter.books();
            assert_eq!(books.inhibits.len(), 2);
            assert_eq!(
                books.inhibits[1].1,
                bed.state.windows[&w].surface.id().protocol_id(),
                "the inhibitor is on the toplevel's surface"
            );
        }
        // the toplevel going (unmapped) ends it, although the grab window is
        // only its child
        bed.client.unmap_window(w).unwrap();
        bed.settle();
        assert!(bed.mutter.books().inhibitors.is_empty());
    }

    /// A window of the client's in `parent`, mapped.
    fn child_of(bed: &Bed, parent: Window, (x, y, w, h): (i16, i16, u16, u16)) -> Window {
        let c = &bed.client;
        let id = c.generate_id().unwrap();
        let (class, aux) = (WindowClass::INPUT_OUTPUT, CreateWindowAux::new());
        c.create_window(0, id, parent, x, y, w, h, 0, class, 0, &aux)
            .unwrap();
        c.map_window(id).unwrap();
        id
    }

    /// A shown toplevel that may take the shortcuts, a window in it and one in
    /// that.
    fn nested(bed: &mut Bed) -> (Window, Window, Window) {
        let w = bed.window((20, 20, 300, 200), false, &[]);
        let middle = child_of(bed, w, (10, 10, 200, 150));
        let inner = child_of(bed, middle, (10, 10, 100, 80));
        bed.settle();
        bed.state.set_may_grab(w, true);
        (w, middle, inner)
    }

    /// The X server ends a keyboard grab whose window can no longer be seen,
    /// and no request says so: the inhibitor goes, and the reverse keyboard
    /// counts as free again (`coreroute`), whichever window it was.
    #[test]
    fn a_grab_ends_with_any_window_it_hangs_on() {
        #[derive(Clone, Copy, Debug)]
        enum How {
            Unmap,
            UnmapAndMap,
            Destroy,
            Reparent,
        }
        for how in [How::Unmap, How::UnmapAndMap, How::Destroy, How::Reparent] {
            for depth in 0..3 {
                let Some(mut bed) = Bed::new(true, []) else {
                    eprintln!("skipped: no Xvfb here");
                    return;
                };
                let what = format!("{how:?} at depth {depth}");
                let (w, middle, inner) = nested(&mut bed);
                let client = bed.state.client_of(w);
                grab(&mut bed, client, 10, inner);
                bed.settle();
                assert_eq!(bed.mutter.books().inhibitors.len(), 1, "{what}");
                assert!(bed.state.keyboard_grabs.holds(bed.state.devs.keyboard));
                let gone = [w, middle, inner][depth];
                let c = &bed.client;
                match how {
                    How::Unmap => drop(c.unmap_window(gone).unwrap()),
                    How::UnmapAndMap => {
                        c.unmap_window(gone).unwrap();
                        c.map_window(gone).unwrap();
                    }
                    How::Destroy => drop(c.destroy_window(gone).unwrap()),
                    How::Reparent => drop(c.reparent_window(gone, bed.root, 5, 5).unwrap()),
                }
                bed.settle();
                assert!(bed.mutter.books().inhibitors.is_empty(), "{what}");
                assert!(bed.state.keyboard_grabs.is_empty(), "{what}");
                assert_eq!(bed.mutter.books().errors, Vec::<String>::new(), "{what}");
            }
        }
    }

    /// Events and facts come on two connections. The window's unmap is worked
    /// after the fact of a grab that is newer than it: X has that grab, and
    /// the bridge keeps it. And the fact of a grab that X ended meanwhile
    /// comes after the unmap: it starts none.
    #[test]
    fn a_window_change_older_than_the_grab_ends_none_and_a_newer_one_is_not_missed() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let (w, _, inner) = nested(&mut bed);
        let client = bed.state.client_of(w);
        // (watched from an earlier grab on)
        grab(&mut bed, client, 10, inner);
        bed.client.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
        bed.state.keyboard_grab_fact(&ungrab_fact(client, 11));
        bed.client.unmap_window(inner).unwrap();
        bed.client.map_window(inner).unwrap();
        grab(&mut bed, client, 12, inner);
        bed.settle();
        assert_eq!(bed.mutter.books().inhibitors.len(), 1, "the newer grab");
        assert!(bed.state.keyboard_grabs.get(client).is_some());
        bed.client.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
        bed.state.keyboard_grab_fact(&ungrab_fact(client, 13));

        let before = bed.mutter.books().inhibits.len();
        grab_in_x(&bed, inner);
        bed.client.unmap_window(inner).unwrap();
        bed.client.map_window(inner).unwrap();
        bed.settle();
        bed.state
            .keyboard_grab_fact(&grab_fact(client, 14, inner, 0));
        bed.settle();
        assert!(bed.state.keyboard_grabs.is_empty(), "over before its fact");
        assert_eq!(bed.mutter.books().inhibits.len(), before);
    }

    /// Another client has the keyboard by the time the window's unmap is
    /// worked: a grab whose window can't be seen is over all the same.
    #[test]
    fn a_grab_whose_window_is_out_of_sight_is_over_whoever_has_the_keyboard_now() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let (w, _, inner) = nested(&mut bed);
        let client = bed.state.client_of(w);
        grab(&mut bed, client, 10, inner);
        bed.settle();
        bed.client.unmap_window(inner).unwrap();
        bed.client.sync().unwrap();
        let other = bed.connect();
        let (rev, how) = (bed.state.devs.keyboard, GrabMode::ASYNC);
        let own = xinput::GrabOwner::NO_OWNER;
        let r = other.xinput_xi_grab_device(bed.root, 0u32, 0u32, rev, how, how, own, &[]);
        assert_eq!(r.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
        bed.settle();
        assert!(bed.state.keyboard_grabs.is_empty());
        assert!(bed.mutter.books().inhibitors.is_empty());
    }

    /// Hiding a window that stays up in X (one that got too big, a popup
    /// without a parent) ends no grab there: the inhibitor goes with the
    /// surface, and the grab gets another when the window is shown again.
    #[test]
    fn a_grab_outlives_a_surface_of_a_window_that_is_still_up() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let (w, _, inner) = nested(&mut bed);
        let client = bed.state.client_of(w);
        grab(&mut bed, client, 10, inner);
        bed.settle();
        assert_eq!(bed.mutter.books().inhibitors.len(), 1);
        let qh = bed.qh.clone();
        bed.state.hide(w, &qh);
        bed.settle();
        assert!(bed.mutter.books().inhibitors.is_empty());
        assert_eq!(bed.state.keyboard_grabs.get(client).unwrap().target, None);
        bed.state.consider(w, &qh);
        bed.state.set_may_grab(w, true);
        bed.state.refresh_keyboard_grabs();
        bed.settle();
        assert_eq!(bed.mutter.books().inhibitors.len(), 1, "on its new surface");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// Facts were lost: the X server is asked for what the bridge follows.
    #[test]
    fn a_grab_whose_ungrab_was_lost_ends_with_the_word_that_facts_were_lost() {
        use crate::xvfb::wmfacts::Notice;

        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let (w, _, inner) = nested(&mut bed);
        let client = bed.state.client_of(w);
        grab(&mut bed, client, 10, inner);
        bed.state.wm_notice(Notice::Lost(1));
        assert!(bed.state.keyboard_grabs.get(client).is_some(), "still held");
        bed.client.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
        bed.client.sync().unwrap();
        bed.state.wm_notice(Notice::Lost(1));
        assert!(bed.state.keyboard_grabs.is_empty());
        bed.settle();
        assert!(bed.mutter.books().inhibitors.is_empty());
    }

    #[test]
    fn a_root_grab_uses_the_clients_toplevel_and_a_popup_grab_its_parent() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let parent = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        bed.painted(parent);
        let popup = bed.window((40, 40, 80, 60), true, &[]);
        bed.settle();
        let client = bed.state.client_of(parent);
        assert!(matches!(
            bed.state.windows.get(&popup).map(|s| &s.role),
            Some(Role::Popup { parent: p, .. }) if *p == parent
        ));
        bed.state.set_may_grab(parent, true);
        let parent_surface = bed.state.windows[&parent].surface.id().protocol_id();

        // a grab whose window is the root goes on the client's shown toplevel
        bed.state
            .keyboard_grab_fact(&grab_fact(client, 3, bed.state.root, 0));
        bed.settle();
        {
            let books = bed.mutter.books();
            assert_eq!(books.inhibits.len(), 1);
            assert_eq!(books.inhibits[0].1, parent_surface);
        }

        // a grab on a popup goes on its parent toplevel, where mutter's
        // focus surface (the inhibitor must reach) is
        bed.state.keyboard_grab_fact(&Fact {
            client,
            time: 4,
            what: What::UngrabKeyboard { grab_time: 4 },
        });
        grab(&mut bed, client, 5, popup);
        bed.settle();
        {
            let books = bed.mutter.books();
            assert_eq!(books.inhibits.len(), 2);
            assert_eq!(books.inhibits[1].1, parent_surface);
        }
    }

    #[test]
    fn an_xi2_grab_counts_only_on_a_master_keyboard() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        bed.state.set_may_grab(w, true);
        let infos = bed
            .state
            .x
            .xinput_xi_query_device(xinput::Device::ALL)
            .unwrap()
            .reply()
            .unwrap()
            .infos;
        let master = infos
            .iter()
            .find(|d| d.type_ == xinput::DeviceType::MASTER_KEYBOARD)
            .expect("a master keyboard")
            .deviceid;
        let slave = infos
            .iter()
            .find(|d| d.type_ == xinput::DeviceType::SLAVE_KEYBOARD)
            .expect("a slave keyboard")
            .deviceid;
        let xi_grab = |deviceid| Fact {
            client,
            time: 8,
            what: What::XiGrabDevice {
                deviceid,
                window: w,
                cursor: 0,
                grab_time: 8,
                grab_mode: 1,
                paired_device_mode: 1,
                owner_events: false,
                status: 0,
            },
        };
        // a slave keyboard's grab is not one Xwayland hooks
        bed.state.keyboard_grab_fact(&xi_grab(slave));
        bed.settle();
        assert!(bed.mutter.books().inhibits.is_empty());
        assert!(bed.state.keyboard_grabs.get(client).is_none());
        // a master keyboard's is
        let how = GrabMode::ASYNC;
        let grab = bed.client.xinput_xi_grab_device(
            w,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            master,
            how,
            how,
            xinput::GrabOwner::NO_OWNER,
            &[],
        );
        assert_eq!(grab.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
        bed.state.keyboard_grab_fact(&xi_grab(master));
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 1);
        // XIUngrabDevice on the master ends it
        bed.state.keyboard_grab_fact(&Fact {
            client,
            time: 9,
            what: What::XiUngrabDevice {
                deviceid: master,
                grab_time: 9,
            },
        });
        bed.settle();
        assert!(bed.mutter.books().inhibitors.is_empty());
    }

    #[cfg(feature = "gnome")]
    use super::super::testbed::tests::show_of;

    #[cfg(feature = "gnome")]
    fn grant_features(bed: &mut Bed, features: &[&str]) {
        let sync = bed.state.sync.as_mut().expect("a window sync");
        sync.available = true;
        sync.on = true;
        sync.features = features.iter().map(|f| (*f).to_owned()).collect();
    }

    #[cfg(feature = "gnome")]
    fn grant_rules(deny: &[&str]) -> Rules {
        Rules::new(
            grabpolicy::UPSTREAM_SYSTEM_RULES,
            "test",
            deny.iter().map(|s| (*s).to_owned()).collect(),
            "test",
        )
    }

    #[cfg(feature = "gnome")]
    fn window_with_class(bed: &mut Bed, class: &[u8]) -> Window {
        let c = &bed.client;
        let id = c.generate_id().unwrap();
        c.create_window(
            0,
            id,
            bed.root,
            20,
            20,
            120,
            90,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap();
        c.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            class,
        )
        .unwrap();
        c.map_window(id).unwrap();
        bed.settle();
        id
    }

    #[cfg(feature = "gnome")]
    fn grants(bed: &Bed) -> Vec<(Window, bool)> {
        bed.state
            .sync
            .as_ref()
            .unwrap()
            .sent
            .iter()
            .filter_map(|r| match r {
                Request::SetShortcutsInhibitGrant { xid, granted } => Some((*xid, *granted)),
                _ => None,
            })
            .collect()
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn the_grant_verdict_is_told_at_show_and_on_an_announcement() {
        use crate::xvfb::winsync::Event as SyncEvent;

        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        grant_features(&mut bed, &["move-resize", "shortcuts-inhibit"]);
        bed.state.apply_grab_rules(grant_rules(&[]));

        // WM_CLASS remote-viewer is in mutter's system list: granted, told
        // when the window is shown (its first blocker would be silent)
        let viewer = window_with_class(&mut bed, b"remote-viewer\0Remote-viewer\0");
        assert_eq!(grants(&bed), vec![(viewer, true)]);

        // an unlisted class is not told at show; its announcement makes it
        // granted, and the verdict is told then
        let game = window_with_class(&mut bed, b"game\0Game\0");
        assert_eq!(grants(&bed), vec![(viewer, true)]);
        bed.state.set_may_grab(game, true);
        assert_eq!(grants(&bed), vec![(viewer, true), (game, true)]);

        // a first rules read tells every shown toplevel's verdict (the show
        // path could not wait for it)
        let late = window_with_class(&mut bed, b"remote-viewer\0Remote-viewer\0");
        assert_eq!(grants(&bed).len(), 3);
        assert_eq!(grants(&bed)[2], (late, true));

        // a deny rule tells false only for a window told true
        bed.state.apply_grab_rules(grant_rules(&["!*"]));
        let denied: Vec<(Window, bool)> = grants(&bed)
            .into_iter()
            .filter(|(_, granted)| !granted)
            .collect();
        assert_eq!(denied.len(), 3);
        assert!(denied.iter().any(|(w, _)| *w == viewer));
        assert!(denied.iter().any(|(w, _)| *w == game));
        assert!(denied.iter().any(|(w, _)| *w == late));
        assert_eq!(grants(&bed).iter().filter(|(w, _)| *w == game).count(), 2);

        // and the same rules again tell nothing
        let before = grants(&bed).len();
        bed.state.apply_grab_rules(grant_rules(&["!*"]));
        assert_eq!(grants(&bed).len(), before);

        // granting rules again revoke nothing but tell true where false was
        bed.state.apply_grab_rules(grant_rules(&[]));
        assert_eq!(grants(&bed).len(), before + 3);

        // the extension going and coming back forgets what was told: every
        // toplevel is told once more
        let before = grants(&bed).len();
        bed.state.sync_event_from(SyncEvent::Unavailable);
        bed.state.sync_event_from(SyncEvent::Available {
            version: 1,
            features: vec!["move-resize".into(), "shortcuts-inhibit".into()],
        });
        assert_eq!(grants(&bed).len(), before + 3);
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_granted_grab_waits_for_the_confirmed_grant_and_then_inhibits() {
        use crate::xvfb::winsync::Event as SyncEvent;

        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        grant_features(&mut bed, &["move-resize", "shortcuts-inhibit"]);
        bed.state.apply_grab_rules(grant_rules(&[]));
        let w = window_with_class(&mut bed, b"remote-viewer\0Remote-viewer\0");
        let client = bed.state.client_of(w);
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        assert_eq!(grants(&bed), vec![(w, true)]);

        // not confirmed yet: no inhibitor, and no second telling over many
        // dispatches of the same grab
        grab(&mut bed, client, 10, w);
        for _ in 0..8 {
            bed.state.refresh_keyboard_grabs();
        }
        bed.settle();
        assert!(bed.mutter.books().inhibits.is_empty());
        assert_eq!(grants(&bed), vec![(w, true)]);

        // the extension's confirmed grant makes the inhibitor
        bed.state.sync_event_from(SyncEvent::ShortcutsGrant {
            xid: w,
            show: show_of(&bed, w),
            granted: true,
        });
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.inhibits.len(), 1);
        assert_eq!(books.inhibits[0].1, surface);
        assert!(bed.state.windows[&w].shortcuts.is_some());
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_confirmed_grant_inhibits_at_the_grab_and_failures_fall_back_to_the_dialog() {
        use crate::xvfb::winsync::Event as SyncEvent;

        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        grant_features(&mut bed, &["move-resize", "shortcuts-inhibit"]);
        bed.state.apply_grab_rules(grant_rules(&[]));
        let w = window_with_class(&mut bed, b"remote-viewer\0Remote-viewer\0");
        let client = bed.state.client_of(w);
        bed.state.sync_event_from(SyncEvent::ShortcutsGrant {
            xid: w,
            show: show_of(&bed, w),
            granted: true,
        });
        // confirmed before the grab: the inhibitor is made at once
        grab(&mut bed, client, 10, w);
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 1);
        bed.state.keyboard_grab_fact(&ungrab_fact(client, 11));

        // a refused grant falls back to GNOME's dialog: with no confirmed
        // true grant, the next grab makes its inhibitor at once
        bed.state.sync_event_from(SyncEvent::ShortcutsGrant {
            xid: w,
            show: show_of(&bed, w),
            granted: false,
        });
        bed.state.sync_event_from(SyncEvent::Failed {
            xid: w,
            show: show_of(&bed, w),
            method: "SetShortcutsInhibitGrant",
            error: "NoSuchWindow".into(),
            answered: true,
        });
        grab(&mut bed, client, 12, w);
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 2);

        // the extension gone: at once too (no feature)
        bed.state.keyboard_grab_fact(&ungrab_fact(client, 13));
        bed.state.sync_event_from(SyncEvent::Unavailable);
        grab(&mut bed, client, 14, w);
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 3);

        // and an extension without the feature: at once
        grant_features(&mut bed, &["move-resize"]);
        bed.state.keyboard_grab_fact(&ungrab_fact(client, 15));
        grab(&mut bed, client, 16, w);
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 4);
    }

    /// A waiting granted grab with a remote-viewer toplevel told true (at
    /// show) and not yet confirmed.
    #[cfg(feature = "gnome")]
    fn waiting_granted_grab(bed: &mut Bed) -> (Window, u32) {
        grant_features(bed, &["move-resize", "shortcuts-inhibit"]);
        bed.state.apply_grab_rules(grant_rules(&[]));
        let w = window_with_class(bed, b"remote-viewer\0Remote-viewer\0");
        let client = bed.state.client_of(w);
        assert_eq!(grants(bed), vec![(w, true)]);
        grab(bed, client, 10, w);
        assert!(bed.state.windows[&w].shortcuts.is_none(), "it waits");
        (w, client)
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_waiting_grab_inhibits_immediately_when_its_grant_is_confirmed() {
        use crate::xvfb::winsync::Event as SyncEvent;

        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        let (w, _) = waiting_granted_grab(&mut bed);
        // No settle/turn: the ShortcutsGrant path must resolve the grab
        // itself (the real loop's second poll would otherwise wait 1 s).
        bed.state.sync_event_from(SyncEvent::ShortcutsGrant {
            xid: w,
            show: show_of(&bed, w),
            granted: true,
        });
        assert!(bed.state.windows[&w].shortcuts.is_some());
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 1);
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_waiting_grab_inhibits_immediately_when_the_grant_fails() {
        use crate::xvfb::winsync::Event as SyncEvent;

        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        let (w, _) = waiting_granted_grab(&mut bed);
        bed.state.sync_event_from(SyncEvent::Failed {
            xid: w,
            show: show_of(&bed, w),
            method: "SetShortcutsInhibitGrant",
            error: "NoSuchWindow".into(),
            answered: true,
        });
        assert!(bed.state.windows[&w].shortcuts.is_some());
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 1);
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_waiting_grab_inhibits_immediately_when_the_extension_goes() {
        use crate::xvfb::winsync::Event as SyncEvent;

        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        let (w, _) = waiting_granted_grab(&mut bed);
        bed.state.sync_event_from(SyncEvent::Unavailable);
        assert!(bed.state.windows[&w].shortcuts.is_some());
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 1);
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_waiting_grab_inhibits_immediately_when_the_extension_returns_without_the_feature() {
        use crate::xvfb::winsync::Event as SyncEvent;

        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        let (w, _) = waiting_granted_grab(&mut bed);
        bed.state.sync_event_from(SyncEvent::Available {
            version: 1,
            features: vec!["move-resize".into()],
        });
        assert!(bed.state.windows[&w].shortcuts.is_some());
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 1);
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_window_shown_before_the_first_rules_is_told_once_the_rules_come() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        grant_features(&mut bed, &["move-resize", "shortcuts-inhibit"]);
        // no rules read yet: the show path does not wait for them, and it
        // tells nothing
        let w = window_with_class(&mut bed, b"remote-viewer\0Remote-viewer\0");
        assert!(grants(&bed).is_empty());
        // the first rules read tells every shown toplevel's verdict
        bed.state.apply_grab_rules(grant_rules(&[]));
        assert_eq!(grants(&bed), vec![(w, true)]);
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_window_gone_of_an_earlier_show_leaves_the_grant_of_the_window_shown_now() {
        use crate::xvfb::winsync::Event as SyncEvent;

        // v_tagreuse T8: the window withdrawn and mapped again (one client
        // flush) is a new show with its own tag; its grant is told and
        // confirmed for that show. The desktop's WindowGone of the earlier
        // show (its closing MetaWindow, which no request for the new show can
        // reach) comes after: it is not about the window shown now, so the
        // grant stays in force and is not told again, and a grab inhibits at
        // once. (The head re-told the grant here, as its tag could land on
        // the closing window.)
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        grant_features(&mut bed, &["move-resize", "shortcuts-inhibit"]);
        bed.state.apply_grab_rules(grant_rules(&[]));
        let w = window_with_class(&mut bed, b"remote-viewer\0Remote-viewer\0");
        let client = bed.state.client_of(w);
        let s1 = show_of(&bed, w);
        bed.client.unmap_window(w).unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        let s2 = show_of(&bed, w);
        assert_ne!(s1, s2, "shown again: a new show");
        assert_eq!(
            grants(&bed),
            vec![(w, true), (w, true)],
            "told at each show"
        );
        bed.state.sync_event_from(SyncEvent::ShortcutsGrant {
            xid: w,
            show: s2,
            granted: true,
        });
        assert_eq!(bed.state.windows[&w].grant_confirmed, Some(true));

        // the earlier show's desktop window goes
        bed.state.sync_event_from(SyncEvent::WindowGone(w, s1));
        assert_eq!(
            grants(&bed),
            vec![(w, true), (w, true)],
            "no new SetShortcutsInhibitGrant"
        );
        assert_eq!(bed.state.windows[&w].grant_confirmed, Some(true));
        grab(&mut bed, client, 10, w);
        assert!(
            bed.state.windows[&w].shortcuts.is_some(),
            "the grab inhibits without waiting"
        );
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 1);
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_grant_answer_for_an_earlier_show_lets_no_waiting_grab_inhibit() {
        use crate::xvfb::winsync::Event as SyncEvent;

        // v_tagreuse T14 (verify 3.1, the grant's own effect): the window is withdrawn and mapped again (one
        // client flush) and a keyboard grab of the window shown now waits for the answer of *its* call. The
        // answer the closing desktop window of the earlier show gives confirms nothing: the grant of the
        // window shown now stays unconfirmed, the grab keeps waiting and no inhibitor is asked of the
        // compositor (the head took it, and inhibited with a desktop window that was closing). The same
        // answer naming the show shown now confirms it and the grab inhibits at once.
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        grant_features(&mut bed, &["move-resize", "shortcuts-inhibit"]);
        bed.state.apply_grab_rules(grant_rules(&[]));
        let w = window_with_class(&mut bed, b"remote-viewer\0Remote-viewer\0");
        let client = bed.state.client_of(w);
        let s1 = show_of(&bed, w);
        bed.client.unmap_window(w).unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        let s2 = show_of(&bed, w);
        assert_ne!(s1, s2, "shown again: a new show");
        assert_eq!(
            grants(&bed),
            vec![(w, true), (w, true)],
            "the grant is told at each show"
        );
        // a grab of the window shown now waits for the answer of its own show
        grab(&mut bed, client, 10, w);
        assert!(bed.state.windows[&w].shortcuts.is_none(), "it waits");
        // the answer of the desktop window that was closing confirms nothing
        bed.state.sync_event_from(SyncEvent::ShortcutsGrant {
            xid: w,
            show: s1,
            granted: true,
        });
        assert_eq!(
            bed.state.windows[&w].grant_confirmed, None,
            "the earlier show's answer confirms the grant of nobody"
        );
        assert!(
            bed.state.windows[&w].shortcuts.is_none(),
            "and the grab of the window shown now still waits"
        );
        bed.settle();
        assert!(
            bed.mutter.books().inhibits.is_empty(),
            "and no inhibitor is asked of the compositor"
        );
        // its own answer: confirmed, the grab inhibits at once
        bed.state.sync_event_from(SyncEvent::ShortcutsGrant {
            xid: w,
            show: s2,
            granted: true,
        });
        assert_eq!(bed.state.windows[&w].grant_confirmed, Some(true));
        assert!(
            bed.state.windows[&w].shortcuts.is_some(),
            "its own answer lets the grab in"
        );
        bed.settle();
        assert_eq!(bed.mutter.books().inhibits.len(), 1);
    }

    #[test]
    #[cfg(feature = "gnome")]
    fn a_popup_announcement_tells_no_grant() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        super::super::testbed::tests::set_sync_scale(&mut bed, 1);
        grant_features(&mut bed, &["move-resize", "shortcuts-inhibit"]);
        bed.state.apply_grab_rules(grant_rules(&[]));
        let parent = window_with_class(&mut bed, b"remote-viewer\0Remote-viewer\0");
        bed.painted(parent);
        let popup = bed.window((30, 30, 60, 40), true, &[]);
        bed.settle();
        assert!(matches!(
            bed.state.windows.get(&popup).map(|s| &s.role),
            Some(Role::Popup { parent: p, .. }) if *p == parent
        ));
        let before = grants(&bed);
        bed.state.set_may_grab(popup, true);
        assert_eq!(
            grants(&bed),
            before,
            "no SetShortcutsInhibitGrant for a popup"
        );
    }
}
