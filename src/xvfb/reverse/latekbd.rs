//! The desktop's keyboard state for the clients that asked for it before the bridge gave them the reverse keyboard.
//!
//! A client is given the reverse master at the CreateNotify of its first top-level window (`adopt_at_create`), which
//! is a race with what the client does next. GDK opens a display by creating its leader window and selecting
//! XkbStateNotify, XkbMapNotify and XkbNewKeyboardNotify of XkbUseCoreKbd, once and for all. The X server turns that
//! name into a device when the selection is made. A selection made before the client had the reverse master stays on
//! the core keyboard, which never gets the desktop's keys nor its locks: GDK reads the state once (by then the reverse
//! keyboard's) and never hears of a change, so `gdk_keymap_get_modifier_state` (GTK 3) and GdkDevice's modifier-state,
//! caps-lock-state and active-layout-index (GTK 4) keep what they were then for ever, and a password entry's Caps
//! Lock warning with them. On GNOME's own Xwayland there is one seat keyboard and no such race. No request of ours
//! moves another client's selection, and no window a client creates later repairs it.
//!
//! - GTK 3's leader window is a top-level like any other, and its selection comes a few round trips later: a bridge
//!   that is late (a loaded host, a busy moment) loses the race.
//! - GTK 4 loses it always. Its leader window is override-redirect, for which the bridge does not give a client the
//!   reverse master (a client with no other window, a launcher, has the core keyboard: `coreroute`), and it selects
//!   right after it created that one (0.2 to 5 ms, eight starts of GTK 4.22), 50 to 80 ms before its first top-level.
//!
//! RECORD has the X server's own order of the three requests (the client's first CreateWindow on the root, whatever
//! kind of window it is, its XkbSelectEvents, the bridge's XISetClientPointer), so the clients that lost the race are
//! known ([`What::LateKeyboard`]), with the parts of the state they asked for. They are read from the start of the
//! agent's first RECORD context (`wmfacts::follow`), long before this thread runs, and kept for it. So that is true of
//! every client but one that made these requests before that context began (an app that waited for the bridge's display
//! and opened it in its first moments), and one that did while no context ran (an agent restart).
//!
//! Such a client gets the reverse master as soon as RECORD shows that it asked, from the RECORD thread itself
//! (`wmfacts::Reader::asking`), not at its first top-level: GTK 4 sets that one up in one go, while the bridge reads of
//! it, and a password entry in it follows the keyboard of the seat that is the client's then. A VNC server that asks
//! like that keeps the core keyboard, which it types on for the desktop (`record::Classifier::adopt_asking`).
//!
//! And the -showwindows thread sends it the events it misses: each XkbStateNotify of the reverse keyboard's modifiers
//! and group with a part it asked for, with SendEvent to a window of its own on the root (no event mask: the X server
//! gives it to the window's client), as the server sent it, which is after the key event that made it. Xlib takes a
//! sent XKB event like the server's own. A client that selected before it had any window (Qt, Java) is not one of them:
//! it has the core keyboard's keymap too, with one layout, and this group would be wrong in it. The keymap changes need
//! nothing: the X server keeps the XkbNewKeyboardNotify and XkbMapNotify selections per client, not per keyboard
//! (`newKeyboardNotifyMask` and `mapNotifyMask` of its `ClientRec`), so the client hears the reverse keyboard's own
//! load and reads that keymap again.
//!
//! The core keyboard's own changes still reach such a client from the X server, and nothing can stop them. Most are a
//! VNC viewer's: its server types on the core keyboard with XTest, the agent sends the key to the desktop, and the
//! desktop's key comes back on the reverse keyboard, some milliseconds later. The client is to hear of that key once.
//! So the bridge keeps what each late client heard last, from whomever, and the changes of the core keyboard that the
//! reverse one does not show yet ([`Ahead`]). The state a client is to have is the reverse keyboard's with those made to
//! it, and it is sent that only when it heard another one last:
//! - a viewer's Shift: the X server's event says it, and the reverse keyboard's own change, the same key with the same
//!   direction, says nothing new. The client is sent nothing at all.
//! - the X server's event has the core keyboard's state in all else too: its locks and its one layout, and none of the
//!   keys held at the desktop. Where those are not the desktop's, the client is sent the right state at once.
//! - a key that does not come back (GNOME took it, or the agent did not send it on). While the key is down it is held,
//!   whoever knows of it; its release takes it away again. What it locked is not the desktop's state then, so it is
//!   given up when a later key has come back, or the time of a trip is long over ([`TRIP`]).
//! - except while the desktop's keyboard is on none of the bridge's surfaces (another app has it, GNOME's overview or
//!   lock screen, a drag): then no key comes back, yet the desktop has the state all the same, and tells it when the
//!   keyboard comes (`wl_keyboard.enter` with its `modifiers`). What the X server said counts until then.
//!
//! A late client stays one as long as it has a window on the root: the X server tells this connection of each one's
//! end, in order with the next client's windows in the same slot, so this needs no RECORD and goes on through an agent
//! restart (GTK 4 apps are all late, and would be deaf after it).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use x11rb::connection::RequestConnection as _;
use x11rb::protocol::xkb::{self, ConnectionExt as _, StatePart};
use x11rb::protocol::xproto::{ConnectionExt as _, EventMask, ModMask, Window};
use x11rb::rust_connection::RustConnection;

use super::State;
use super::coreroute::CORE_KEYBOARD;
use crate::bridge::input::{KEY_PRESS, KEY_RELEASE};
use crate::xvfb::AnyError;
use crate::xvfb::wmfacts::{Fact, What};

/// The parts of the keyboard's state that go to the late clients: the modifiers and the group (the rest are derived
/// from them, or are the pointer's buttons).
const PARTS: u16 = 0xff;

/// How long a key of the core keyboard is looked for on the reverse one. Its trip through the desktop took 2 ms in the
/// middle and 45 at most on a host with a load of 250 (`run_gtk4_mods.sh`); a desktop that hangs can make it longer.
const TRIP: Duration = Duration::from_secs(2);

/// The modifiers of a keyboard's state: of the keys held down, the latched and the locked ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Mods {
    base: u16,
    latched: u16,
    locked: u16,
}

impl Mods {
    fn of(e: &xkb::StateNotifyEvent) -> Mods {
        Mods {
            base: e.base_mods.into(),
            latched: e.latched_mods.into(),
            locked: e.locked_mods.into(),
        }
    }

    fn effective(self) -> u16 {
        self.base | self.latched | self.locked
    }
}

/// Some modifiers of a state, and what they are set to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Change {
    which: Mods,
    to: Mods,
}

impl Change {
    /// What makes `is` of `was`.
    fn between(was: Mods, is: Mods) -> Change {
        Change {
            which: Mods {
                base: was.base ^ is.base,
                latched: was.latched ^ is.latched,
                locked: was.locked ^ is.locked,
            },
            to: is,
        }
    }

    fn on(&self, m: Mods) -> Mods {
        let set = |m: u16, which: u16, to: u16| (m & !which) | (to & which);
        Mods {
            base: set(m.base, self.which.base, self.to.base),
            latched: set(m.latched, self.which.latched, self.to.latched),
            locked: set(m.locked, self.which.locked, self.to.locked),
        }
    }

    /// This change, and then `next`.
    fn then(&self, next: &Change) -> Change {
        Change {
            which: Mods {
                base: self.which.base | next.which.base,
                latched: self.which.latched | next.which.latched,
                locked: self.which.locked | next.which.locked,
            },
            to: next.on(self.to),
        }
    }
}

/// A key that changed the core keyboard's state.
#[derive(Clone, Copy, Debug)]
struct Step {
    key: u8,
    press: bool,
    change: Change,
    at: Instant,
}

/// The changes keys made to the core keyboard's state that the reverse keyboard's does not show.
#[derive(Debug, Default)]
struct Ahead {
    /// The keys on their way through the desktop, which keeps their order, and before them those that are down and did
    /// not come back.
    steps: Vec<Step>,
    /// What the keys changed whose time ran out while the desktop's keyboard was elsewhere.
    elsewhere: Change,
    /// Keys pressed when their lock was another one on each keyboard: what they do to the core keyboard's says nothing
    /// of the desktop's.
    apart: Vec<u8>,
}

impl Ahead {
    /// When the next of the keys is given up ([`give_up`](Self::give_up)); one that was due by `now` and is here
    /// still is down, and has no time any more.
    fn next(&self, now: Instant) -> Option<Instant> {
        self.steps
            .iter()
            .map(|s| s.at + TRIP)
            .find(|due| *due > now)
    }

    /// The state a client is to have while the reverse keyboard's is `m`.
    fn on(&self, m: Mods) -> Mods {
        let m = self.elsewhere.on(m);
        self.steps.iter().fold(m, |m, s| s.change.on(m))
    }

    /// `key` changed the core keyboard's state from `was` to `is`, while the clients were to have `desktop`'s.
    fn key(&mut self, key: u8, press: bool, (was, is): (Mods, Mods), desktop: Mods, now: Instant) {
        let mut change = Change::between(was, is);
        let mods = change.which.base;
        let known = self.apart.len();
        self.apart.retain(|k| *k != key);
        // a lock key locks what is not locked, and unlocks at its release what was locked at its press: where the two
        // keyboards differ there, the desktop's does the other thing
        let apart = if press {
            (was.locked ^ desktop.locked) & mods != 0
        } else {
            // (a modifier let go is not latched either, for a key held since before the keyboard came:
            // `KbdState::set_held`)
            change.which.latched |= mods;
            self.apart.len() != known
        };
        if apart {
            change.which.locked = 0;
            if press {
                self.apart.push(key);
            }
        }
        // (a change of the layout group alone is none of the desktop's)
        if change.which != Mods::default() {
            self.steps.push(Step {
                key,
                press,
                change,
                at: now,
            });
        }
    }

    /// `key` changed the reverse keyboard's state: if it was on its way, it has come, and what was typed before it
    /// will not. `away`: the desktop's keyboard is on none of the bridge's surfaces.
    fn came(&mut self, key: u8, press: bool, away: bool) {
        let step = |s: &Step| (s.key, s.press) == (key, press);
        if let Some(i) = self.steps.iter().position(step) {
            self.steps[i].change = Change::default();
            self.over(i + 1, away);
        }
    }

    /// The first `n` steps are on their way no more: a key that is down on the core keyboard still is held, whoever
    /// knows of it, and the rest is no state of the desktop's, or not told while its keyboard is `away`.
    fn over(&mut self, n: usize, away: bool) {
        let all = std::mem::take(&mut self.steps);
        for (i, s) in all.iter().enumerate() {
            let down = s.press && s.change.which.base != 0;
            let up = |r: &Step| r.key == s.key && !r.press;
            if i >= n || (down && !all[i..].iter().any(up)) {
                self.steps.push(*s);
            } else if away {
                self.elsewhere = self.elsewhere.then(&s.change);
            }
        }
    }

    /// Gives up the keys that are out for longer than [`TRIP`] at `now`; whether there were any.
    fn give_up(&mut self, now: Instant, away: bool) -> bool {
        let late = |s: &&Step| now.saturating_duration_since(s.at) >= TRIP;
        let (n, before) = (self.steps.iter().take_while(late).count(), self.steps.len());
        if n != 0 {
            self.over(n, away);
        }
        self.steps.len() != before
    }
}

/// A client whose XKB state events come from the core keyboard.
#[derive(Debug)]
struct Late {
    /// Its windows on the root. The events go to the first: GDK's leader window, which stays as long as its connection.
    windows: Vec<Window>,
    /// The request that listed them: what the X server said of windows before it answered that is of no client but
    /// the ones listed (another client had this one's place, and its window ids, before).
    listed: u64,
    /// The parts of the state it asked for.
    parts: u16,
    /// The state it heard last, from the X server or from the bridge.
    heard: xkb::StateNotifyEvent,
    /// The bridge's last event to it.
    sent: u64,
}

/// The two keyboards' states as last heard.
#[derive(Debug)]
struct Keyboards {
    reverse: xkb::StateNotifyEvent,
    core: Mods,
    /// The requests that read them (an event of before is older).
    read: (u64, u64),
}

/// The late clients, by resource base.
#[derive(Debug, Default)]
pub(super) struct LateKeyboards {
    clients: HashMap<u32, Late>,
    /// While there are any.
    keyboards: Option<Keyboards>,
    ahead: Ahead,
    /// The core keyboard's last change, until the clients' state is looked at for it.
    core_changed: Option<xkb::StateNotifyEvent>,
    /// The desktop's keyboard is about to come to one of the bridge's surfaces, or has come: the reverse keyboard has
    /// all of the desktop's state then.
    enters: bool,
    entered: bool,
}

/// The parts of the state in which `a` and `b` differ.
fn differ(a: &xkb::StateNotifyEvent, b: &xkb::StateNotifyEvent) -> u16 {
    [
        (a.mods != b.mods, StatePart::MODIFIER_STATE),
        (a.base_mods != b.base_mods, StatePart::MODIFIER_BASE),
        (a.latched_mods != b.latched_mods, StatePart::MODIFIER_LATCH),
        (a.locked_mods != b.locked_mods, StatePart::MODIFIER_LOCK),
        (a.group != b.group, StatePart::GROUP_STATE),
        (a.base_group != b.base_group, StatePart::GROUP_BASE),
        (a.latched_group != b.latched_group, StatePart::GROUP_LATCH),
        (a.locked_group != b.locked_group, StatePart::GROUP_LOCK),
    ]
    .iter()
    .filter(|(d, _)| *d)
    .fold(0, |parts, (_, p)| parts | u16::from(*p))
}

/// The state `e` with the modifiers `m`.
fn with_mods(e: &xkb::StateNotifyEvent, m: Mods) -> xkb::StateNotifyEvent {
    let mods = m.effective();
    let other = u16::from(e.mods) ^ mods;
    // (what the X server derives from the effective ones: the same but for these)
    let derived = |d: ModMask| ModMask::from((u16::from(d) & !other) | (mods & other));
    xkb::StateNotifyEvent {
        mods: mods.into(),
        base_mods: m.base.into(),
        latched_mods: m.latched.into(),
        locked_mods: m.locked.into(),
        compat_state: derived(e.compat_state),
        grab_mods: derived(e.grab_mods),
        compat_grab_mods: derived(e.compat_grab_mods),
        lookup_mods: derived(e.lookup_mods),
        compat_loockup_mods: derived(e.compat_loockup_mods),
        ..*e
    }
}

impl LateKeyboards {
    /// The state the late clients are to have.
    fn state(&self) -> Option<xkb::StateNotifyEvent> {
        let k = self.keyboards.as_ref()?;
        Some(with_mods(&k.reverse, self.ahead.on(Mods::of(&k.reverse))))
    }
}

/// Sends `e` to the client of `w` over `x`: the request's number. A window that is gone (its client is ending) is no
/// error to tell of.
fn send_keyboard_state(
    x: &RustConnection,
    e: &xkb::StateNotifyEvent,
    w: Window,
) -> Result<u64, AnyError> {
    let sent = x.send_event(false, w, EventMask::NO_EVENT, e)?;
    let seq = sent.sequence_number();
    sent.ignore_error();
    Ok(seq)
}

impl State {
    /// A client lost the race, or selected its state events again since, or is gone.
    pub(super) fn late_keyboard_fact(&mut self, f: &Fact) {
        match f.what {
            What::LateKeyboard { window, parts } if parts & PARTS != 0 => {
                if let Err(e) = self.late_keyboard(f, window, parts) {
                    crate::vlog!("-showwindows: can't send {window:#x} its keyboard's state: {e}");
                }
            }
            What::LateKeyboard { .. } | What::ClientGone => self.late_keyboard_over(f.client),
            _ => {}
        }
    }

    fn late_keyboard(&mut self, f: &Fact, window: Window, parts: u16) -> Result<(), AnyError> {
        let first = self.late_keyboards.keyboards.is_none();
        if first {
            self.hear_keyboard_state(true)?;
        }
        let tree = self.x.query_tree(self.root)?;
        let listed = tree.sequence_number();
        let keyboards = first.then(|| self.read_keyboards(f.time)).transpose()?;
        let mut windows = tree.reply()?.children;
        windows.retain(|w| self.client_of(*w) == f.client);
        // (its first one first)
        windows.sort_by_key(|w| *w != window);
        if let Some(k) = keyboards {
            self.late_keyboards.keyboards = Some(k);
        }
        let state = self.late_keyboards.state();
        let (Some(&to), Some(heard)) = (windows.first(), state) else {
            // (it has gone meanwhile)
            self.late_keyboard_over(f.client);
            return Ok(());
        };
        crate::vlog!(
            "-showwindows: the X client of {window:#x} asked for its keyboard's state before it had the reverse keyboard: it is sent"
        );
        // (what it may have read before was the core keyboard's too)
        let all = StatePart::from(PARTS);
        let e = xkb::StateNotifyEvent {
            changed: all,
            time: f.time,
            ..heard
        };
        let sent = send_keyboard_state(&self.x, &e, to)?;
        self.late_keyboards.clients.insert(
            f.client,
            Late {
                windows,
                listed,
                parts,
                heard,
                sent,
            },
        );
        Ok(())
    }

    /// The two keyboards' states now (`time`: for the event made of the reverse one's).
    fn read_keyboards(&self, time: u32) -> Result<Keyboards, AnyError> {
        let reverse = self.x.xkb_get_state(self.devs.keyboard)?;
        let core = self.x.xkb_get_state(CORE_KEYBOARD)?;
        Ok(Keyboards {
            read: (reverse.sequence_number(), core.sequence_number()),
            reverse: self.keyboard_state(reverse.reply()?, time)?,
            core: Mods::of(&self.keyboard_state(core.reply()?, time)?),
        })
    }

    /// `w` came to the root (event `seq`).
    pub(super) fn late_keyboard_window(&mut self, w: Window, seq: u64) {
        let client = self.client_of(w);
        if let Some(late) = self.late_keyboards.clients.get_mut(&client)
            && seq >= late.listed
            && !late.windows.contains(&w)
        {
            late.windows.push(w);
        }
    }

    /// `w` is gone from the root (event `seq`).
    pub(super) fn late_keyboard_window_gone(&mut self, w: Window, seq: u64) {
        let client = self.client_of(w);
        if let Some(late) = self.late_keyboards.clients.get_mut(&client)
            && seq >= late.listed
        {
            late.windows.retain(|x| *x != w);
            if late.windows.is_empty() {
                self.late_keyboard_over(client);
            }
        }
    }

    /// `client` is not late, or not any more.
    fn late_keyboard_over(&mut self, client: u32) {
        self.late_keyboards.clients.remove(&client);
        if self.late_keyboards.clients.is_empty()
            && std::mem::take(&mut self.late_keyboards).keyboards.is_some()
        {
            let _ = self.hear_keyboard_state(false);
        }
    }

    /// Whether no key of the desktop's comes here now: another app has its keyboard, or GNOME itself, or a drag.
    fn desktop_keyboard_away(&self) -> bool {
        self.keyboard_on.is_none() || self.dnd_deferred_leave.is_some()
    }

    /// The state of the reverse keyboard changed, or the core keyboard's (event `seq`), which the late clients heard
    /// too.
    pub(super) fn keyboard_state_event(&mut self, e: &xkb::StateNotifyEvent, seq: u64) {
        let away = self.desktop_keyboard_away();
        let late = &mut self.late_keyboards;
        let Some(k) = &mut late.keyboards else {
            return;
        };
        let press = e.event_type == KEY_PRESS;
        let key = (e.keycode != 0 && (press || e.event_type == KEY_RELEASE)).then_some(e.keycode);
        let device = u16::from(e.device_id);
        if device == self.devs.keyboard && seq >= k.read.0 {
            k.reverse = *e;
            if let Some(key) = key {
                late.ahead.came(key, press, away);
            }
            // each of its changes is told, also when the next one is here already
            late.core_changed = None;
            self.tell_late_keyboards(e);
        } else if device == CORE_KEYBOARD && seq >= k.read.1 {
            let (was, is) = (k.core, Mods::of(e));
            k.core = is;
            for c in late.clients.values_mut() {
                // (what the bridge sent it last may have come after this one)
                if c.parts & u16::from(e.changed) != 0 && seq >= c.sent {
                    c.heard = *e;
                }
            }
            if let Some(key) = key {
                let desktop = late.ahead.on(Mods::of(&k.reverse));
                late.ahead
                    .key(key, press, (was, is), desktop, Instant::now());
            }
            // (the clients have heard those that follow it already, too)
            late.core_changed = Some(*e);
        }
    }

    /// A turn of the loop, after the X events that have come: the late clients heard of the core keyboard's changes,
    /// the desktop's keyboard came, or a key did not come back.
    pub(super) fn late_keyboards_turn(&mut self, now: Instant) {
        let away = self.desktop_keyboard_away();
        let late = &mut self.late_keyboards;
        let Some(k) = &late.keyboards else {
            return;
        };
        let mut cause = late.core_changed.take();
        let entered = std::mem::take(&mut late.entered);
        if entered {
            late.ahead.elsewhere = Change::default();
        }
        if late.ahead.give_up(now, away) || entered {
            cause = cause.or(Some(xkb::StateNotifyEvent {
                keycode: 0,
                event_type: 0,
                ..k.reverse
            }));
        }
        if let Some(cause) = cause {
            self.tell_late_keyboards(&cause);
        }
    }

    /// When [`late_keyboards_turn`](Self::late_keyboards_turn) has a key to give up, for the loop's poll (within a
    /// second, as the loop's other timeouts: the next turn asks again).
    pub(super) fn late_keyboards_timeout_ms(&self) -> Option<i32> {
        let now = Instant::now();
        let wait = self.late_keyboards.ahead.next(now)? - now;
        // (rounded up: not a turn too early)
        Some((wait.as_millis() + 1).min(1000) as i32)
    }

    /// `wl_keyboard.enter`: the desktop's keyboard comes to one of the bridge's surfaces, and its state right after it.
    pub(super) fn late_keyboards_enter(&mut self) {
        self.late_keyboards.enters = true;
    }

    /// `wl_keyboard.modifiers`, once the reverse keyboard has them. After an enter the X server has answered that
    /// (`kbdstate::apply` with its check), so the reverse keyboard's changes are here for the next turn.
    pub(super) fn late_keyboards_modifiers(&mut self) {
        self.late_keyboards.entered |= std::mem::take(&mut self.late_keyboards.enters);
    }

    /// Tells the late clients the state they are to have, those that heard another one last. `cause`: the event it
    /// comes from.
    fn tell_late_keyboards(&mut self, cause: &xkb::StateNotifyEvent) {
        let Some(state) = self.late_keyboards.state() else {
            return;
        };
        for late in self.late_keyboards.clients.values_mut() {
            let changed = differ(&late.heard, &state);
            let Some(&w) = late.windows.first() else {
                continue;
            };
            if changed & late.parts == 0 {
                continue;
            }
            let e = xkb::StateNotifyEvent {
                changed: (changed | (u16::from(cause.changed) & !PARTS)).into(),
                time: cause.time,
                keycode: cause.keycode,
                event_type: cause.event_type,
                request_major: cause.request_major,
                request_minor: cause.request_minor,
                ..state
            };
            match send_keyboard_state(&self.x, &e, w) {
                Ok(sent) => (late.heard, late.sent) = (state, sent),
                Err(err) => {
                    crate::vlog!("-showwindows: can't send {w:#x} its keyboard's state: {err}")
                }
            }
        }
    }

    /// Whether the two keyboards' changes of [`PARTS`] come to this thread (only while a client needs them; a pointer
    /// button is a change of another part).
    fn hear_keyboard_state(&self, on: bool) -> Result<(), AnyError> {
        let parts = StatePart::from(if on { PARTS } else { 0 });
        for keyboard in [self.devs.keyboard, CORE_KEYBOARD] {
            self.x
                .xkb_select_events(
                    keyboard,
                    xkb::EventType::from(0u16),
                    xkb::EventType::from(0u16),
                    xkb::MapPart::from(0u16),
                    xkb::MapPart::from(0u16),
                    &xkb::SelectEventsAux::new().state_notify(xkb::SelectEventsAuxStateNotify {
                        affect_state: StatePart::from(PARTS),
                        state_details: parts,
                    }),
                )?
                .ignore_error();
        }
        Ok(())
    }

    /// The keyboard's state `s`, as the event that says it all changed at server time `time`.
    fn keyboard_state(
        &self,
        s: xkb::GetStateReply,
        time: u32,
    ) -> Result<xkb::StateNotifyEvent, AnyError> {
        let first = self
            .x
            .extension_information(xkb::X11_EXTENSION_NAME)?
            .ok_or("no XKEYBOARD")?
            .first_event;
        Ok(xkb::StateNotifyEvent {
            response_type: first,
            xkb_type: xkb::STATE_NOTIFY_EVENT,
            sequence: 0,
            time,
            device_id: s.device_id,
            mods: s.mods,
            base_mods: s.base_mods,
            latched_mods: s.latched_mods,
            locked_mods: s.locked_mods,
            group: s.group,
            base_group: s.base_group,
            latched_group: s.latched_group,
            locked_group: s.locked_group,
            compat_state: s.compat_state,
            grab_mods: s.grab_mods,
            compat_grab_mods: s.compat_grab_mods,
            lookup_mods: s.lookup_mods,
            compat_loockup_mods: s.compat_lookup_mods,
            ptr_btn_state: s.ptr_btn_state,
            changed: StatePart::from(PARTS),
            keycode: 0,
            event_type: 0,
            request_major: 0,
            request_minor: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::testbed::Bed;
    use super::super::testbed::tests::{deliver_keyboard, keyboard_enter, keyboard_leave};
    use super::{CORE_KEYBOARD, TRIP};
    use crate::bridge::input::{KEY_PRESS, KEY_RELEASE};
    use crate::xvfb::wmfacts::{Fact, Notice, What};
    use std::time::Instant;
    use wayland_client::protocol::wl_keyboard;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xkb::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::WindowClass;
    use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, ModMask, Window};
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    /// Keycodes in Xvfb's default keymap (and every evdev one).
    const SHIFT_L: u8 = 50;
    const CONTROL_L: u8 = 37;
    const CAPS_LOCK: u8 = 66;
    const SHIFT: u16 = 1;
    const LOCK: u16 = 2;
    const CONTROL: u16 = 4;
    /// Every part of the state.
    const ALL: u16 = 0x3fff;
    /// The parts GTK 4 asks for: the effective modifiers and group.
    const GDK: u16 = 0x11;

    /// A bed whose bridge has XKB, as the -showwindows thread's own (`Keymaps::new`).
    fn bed() -> Option<Bed> {
        let bed = Bed::new(false, []);
        if let Some(bed) = &bed {
            let x = bed.state.x.xkb_use_extension(1, 0).unwrap();
            x.reply().unwrap();
        } else {
            eprintln!("skipped: no Xvfb here");
        }
        bed
    }

    /// The client asks for its core keyboard's state events, as GDK does.
    fn select_state(bed: &Bed) {
        select_parts(&bed.client, ALL);
    }

    fn select_parts(c: &RustConnection, parts: u16) {
        c.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        c.xkb_select_events(
            xkb::ID::USE_CORE_KBD.into(),
            xkb::EventType::from(0u16),
            xkb::EventType::from(0u16),
            xkb::MapPart::from(0u16),
            xkb::MapPart::from(0u16),
            &xkb::SelectEventsAux::new().state_notify(xkb::SelectEventsAuxStateNotify {
                affect_state: ALL.into(),
                state_details: parts.into(),
            }),
        )
        .unwrap()
        .check()
        .unwrap();
    }

    /// A late client that asked for `parts`, whose window has the desktop's keyboard, and a VNC server's connection,
    /// whose XTest goes to the core keyboard.
    fn viewed(parts: u16) -> Option<(Bed, Window, RustConnection)> {
        let mut bed = bed()?;
        let w = bed.window((20, 20, 120, 90), false, &[]);
        select_parts(&bed.client, parts);
        bed.settle();
        bed.state.keyboard_on = Some(w);
        late(&mut bed, w, parts);
        heard(&mut bed);
        let viewer = bed.connect();
        Some((bed, w, viewer))
    }

    /// A key typed by the viewer.
    fn viewer_key(viewer: &RustConnection, type_: u8, keycode: u8) {
        viewer
            .xtest_fake_input(type_, keycode, 0, x11rb::NONE, 0, 0, 0)
            .unwrap();
        viewer.sync().unwrap();
    }

    /// Locks (or not) Caps Lock on `keyboard`, with no key.
    fn caps_lock(bed: &mut Bed, keyboard: u16, on: bool) {
        let lock = if on { ModMask::LOCK } else { 0u16.into() };
        let none = ModMask::from(0u16);
        bed.state
            .x
            .xkb_latch_lock_state(
                keyboard,
                ModMask::LOCK,
                lock,
                false,
                xkb::Group::M1,
                none,
                false,
                0,
            )
            .unwrap()
            .check()
            .unwrap();
        bed.settle();
    }

    /// The loop's turn when a trip's time is over for every key so far.
    fn trip_over(bed: &mut Bed) {
        bed.state.late_keyboards_turn(Instant::now() + TRIP);
        assert_eq!(
            bed.state
                .late_keyboards
                .ahead
                .next(Instant::now() + TRIP)
                .map(|_| "a time to wake at"),
            None
        );
    }

    /// A desktop key on the reverse keyboard.
    fn key(bed: &mut Bed, type_: u8, keycode: u8) {
        bed.state
            .x
            .xtest_fake_input(type_, keycode, 0, x11rb::NONE, 0, 0, 0)
            .unwrap();
        bed.settle();
    }

    /// The state events the client got since the last call: (device, effective modifiers, sent by a client).
    fn heard(bed: &mut Bed) -> Vec<(u8, u16, bool)> {
        bed.settle();
        bed.client.sync().unwrap();
        let mut out = Vec::new();
        while let Some(e) = bed.client.poll_for_event().unwrap() {
            if let Event::XkbStateNotify(e) = e {
                out.push((e.device_id, u16::from(e.mods), e.response_type & 0x80 != 0));
            }
        }
        out
    }

    /// RECORD's fact `what` of `window`'s client reaches the bridge.
    fn tell(bed: &mut Bed, window: Window, what: What) {
        let f = Fact {
            client: bed.state.client_of(window),
            time: 1,
            what,
        };
        bed.state.late_keyboard_fact(&f);
    }

    fn late(bed: &mut Bed, window: Window, parts: u16) {
        tell(bed, window, What::LateKeyboard { window, parts });
    }

    fn destroy(bed: &mut Bed, window: Window) {
        bed.client.destroy_window(window).unwrap();
        bed.settle();
    }

    #[test]
    fn a_client_that_asked_too_early_is_sent_the_reverse_keyboards_state() {
        let Some(mut bed) = bed() else {
            return;
        };
        let keyboard = bed.state.devs.keyboard as u8;
        let w = bed.window((20, 20, 120, 90), false, &[]);
        // before the bridge has read the window's CreateNotify
        select_state(&bed);
        bed.settle();
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert!(
            heard(&mut bed).is_empty(),
            "the X server has its selection on the core keyboard"
        );
        // RECORD's order says so: it gets the state there is
        late(&mut bed, w, ALL);
        assert_eq!(heard(&mut bed), [(keyboard, SHIFT, true)]);
        // and each change
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert_eq!(heard(&mut bed), [(keyboard, 0, true)]);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert_eq!(
            heard(&mut bed),
            [(keyboard, SHIFT, true), (keyboard, 0, true)]
        );
        // (a key that changes no modifier says nothing)
        key(&mut bed, KEY_PRESS, 38);
        key(&mut bed, KEY_RELEASE, 38);
        assert!(heard(&mut bed).is_empty());
        // it selects again, now of the reverse keyboard: the X server's own
        select_state(&bed);
        late(&mut bed, w, 0);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert_eq!(heard(&mut bed), [(keyboard, SHIFT, false)]);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert!(bed.state.late_keyboards.clients.is_empty());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// GTK 4's order: its leader window is override-redirect and gets it no reverse keyboard, it asks right after
    /// that, and its first top-level comes later. The events go to the leader, once each; when a window they go to is
    /// gone, to another of its windows, and with the last one it is late no more.
    #[test]
    fn a_client_with_an_override_redirect_first_window_is_sent_the_state_while_it_has_one() {
        let Some(mut bed) = bed() else {
            return;
        };
        let keyboard = bed.state.devs.keyboard as u8;
        let leader = bed.window((-100, -100, 1, 1), true, &[]);
        bed.settle();
        select_state(&bed);
        let first = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        key(&mut bed, KEY_PRESS, SHIFT_L);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert!(heard(&mut bed).is_empty(), "adopted, and too late");
        late(&mut bed, leader, ALL);
        assert_eq!(heard(&mut bed), [(keyboard, 0, true)]);
        let to = |bed: &Bed| {
            let client = bed.state.client_of(leader);
            bed.state
                .late_keyboards
                .clients
                .get(&client)
                .map(|l| l.windows.clone())
        };
        assert_eq!(to(&bed), Some(vec![leader, first]));
        key(&mut bed, KEY_PRESS, SHIFT_L);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert_eq!(
            heard(&mut bed),
            [(keyboard, SHIFT, true), (keyboard, 0, true)]
        );
        // its first window goes, as a splash screen does: the next one takes the events, and one that came later too
        destroy(&mut bed, leader);
        assert_eq!(to(&bed), Some(vec![first]));
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert_eq!(heard(&mut bed), [(keyboard, SHIFT, true)]);
        let menu = bed.window((30, 30, 50, 50), true, &[]);
        bed.settle();
        destroy(&mut bed, first);
        assert_eq!(to(&bed), Some(vec![menu]));
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert_eq!(heard(&mut bed), [(keyboard, 0, true)]);
        // with no window left it may be gone, and its slot another client's
        destroy(&mut bed, menu);
        assert_eq!(to(&bed), None);
        bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        key(&mut bed, KEY_PRESS, SHIFT_L);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert!(heard(&mut bed).is_empty());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// A client hears of the parts of the state it asked for, and of no others: GDK asks for the effective modifiers
    /// and group.
    #[test]
    fn a_late_client_hears_of_the_parts_it_asked_for_alone() {
        const GDK: u16 = 0x11;
        /// The locked modifiers.
        const LOCKED: u16 = 8;
        let Some(mut bed) = bed() else {
            return;
        };
        let keyboard = bed.state.devs.keyboard as u8;
        let w = bed.window((20, 20, 120, 90), false, &[]);
        select_state(&bed);
        bed.settle();
        late(&mut bed, w, LOCKED);
        assert_eq!(heard(&mut bed).len(), 1, "the state there is");
        key(&mut bed, KEY_PRESS, SHIFT_L);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert!(heard(&mut bed).is_empty(), "nothing locked");
        late(&mut bed, w, GDK);
        heard(&mut bed);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert_eq!(heard(&mut bed), [(keyboard, SHIFT, true)]);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
    }

    /// The core keyboard's changes reach a late client from the X server (its selection is there), and are not its
    /// keyboard's: what it heard last is the reverse keyboard's state all the same.
    #[test]
    fn a_change_of_the_core_keyboard_leaves_a_late_client_with_the_reverse_ones_state() {
        let Some(mut bed) = bed() else {
            return;
        };
        let keyboard = bed.state.devs.keyboard as u8;
        let core = CORE_KEYBOARD as u8;
        let w = bed.window((20, 20, 120, 90), false, &[]);
        select_state(&bed);
        bed.settle();
        late(&mut bed, w, ALL);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        heard(&mut bed);
        // Caps Lock on the core keyboard with no key: a launcher's grab under Caps Lock (`coreroute`), numlockx
        for (lock, mods) in [(true, LOCK), (false, 0)] {
            caps_lock(&mut bed, CORE_KEYBOARD, lock);
            assert_eq!(
                heard(&mut bed),
                [(core, mods, false), (keyboard, SHIFT, true)]
            );
        }
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert_eq!(heard(&mut bed), [(keyboard, 0, true)]);
    }

    /// A VNC viewer's modifier key, typed on the core keyboard, comes back on the reverse one after its trip through the
    /// desktop. A late client hears of it from the X server, and of its coming back nothing.
    #[test]
    fn a_viewers_modifier_key_is_heard_once() {
        for parts in [ALL, GDK] {
            let Some((mut bed, _, viewer)) = viewed(parts) else {
                return;
            };
            let (core, keyboard) = (CORE_KEYBOARD as u8, bed.state.devs.keyboard as u8);
            for (type_, mods) in [(KEY_PRESS, SHIFT), (KEY_RELEASE, 0)] {
                viewer_key(&viewer, type_, SHIFT_L);
                assert_eq!(heard(&mut bed), [(core, mods, false)]);
                key(&mut bed, type_, SHIFT_L);
                assert_eq!(heard(&mut bed), []);
            }
            // typed faster than the trip
            for type_ in [KEY_PRESS, KEY_RELEASE, KEY_PRESS, KEY_RELEASE] {
                viewer_key(&viewer, type_, SHIFT_L);
            }
            let twice = [SHIFT, 0, SHIFT, 0].map(|mods| (core, mods, false));
            assert_eq!(heard(&mut bed), twice);
            for type_ in [KEY_PRESS, KEY_RELEASE, KEY_PRESS, KEY_RELEASE] {
                key(&mut bed, type_, SHIFT_L);
                assert_eq!(heard(&mut bed), []);
            }
            assert!(bed.state.late_keyboards.ahead.steps.is_empty());
            // and the desktop's own
            key(&mut bed, KEY_PRESS, SHIFT_L);
            key(&mut bed, KEY_RELEASE, SHIFT_L);
            assert_eq!(
                heard(&mut bed),
                [(keyboard, SHIFT, true), (keyboard, 0, true)]
            );
        }
    }

    /// The X server's event of a viewer's key has nothing of the keys held at the desktop: the client is sent the
    /// state with both at once, and the desktop's own changes meanwhile with the viewer's.
    #[test]
    fn a_viewers_key_is_added_to_the_desktops_state() {
        let Some((mut bed, _, viewer)) = viewed(GDK) else {
            return;
        };
        let (core, keyboard) = (CORE_KEYBOARD as u8, bed.state.devs.keyboard as u8);
        key(&mut bed, KEY_PRESS, CONTROL_L);
        assert_eq!(heard(&mut bed), [(keyboard, CONTROL, true)]);
        viewer_key(&viewer, KEY_PRESS, SHIFT_L);
        assert_eq!(
            heard(&mut bed),
            [(core, SHIFT, false), (keyboard, SHIFT | CONTROL, true)]
        );
        // the desktop's key first, then the viewer's comes back
        key(&mut bed, KEY_RELEASE, CONTROL_L);
        assert_eq!(heard(&mut bed), [(keyboard, SHIFT, true)]);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert_eq!(heard(&mut bed), []);
        viewer_key(&viewer, KEY_RELEASE, SHIFT_L);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert_eq!(heard(&mut bed), [(core, 0, false)]);
    }

    /// The bridge's event for a change of the desktop's can reach the X server after a viewer's key: the client then
    /// heard the bridge's last, whatever the bridge reads first.
    #[test]
    fn a_viewers_key_before_the_bridges_event_is_not_lost() {
        let Some((mut bed, _, viewer)) = viewed(GDK) else {
            return;
        };
        let (core, keyboard) = (CORE_KEYBOARD as u8, bed.state.devs.keyboard as u8);
        key(&mut bed, KEY_PRESS, CONTROL_L);
        heard(&mut bed);
        bed.state
            .x
            .xtest_fake_input(KEY_RELEASE, CONTROL_L, 0, x11rb::NONE, 0, 0, 0)
            .unwrap();
        bed.state.x.sync().unwrap();
        // (its event is written, not sent)
        bed.x_events_only();
        viewer_key(&viewer, KEY_PRESS, SHIFT_L);
        assert_eq!(
            heard(&mut bed),
            [
                (core, SHIFT, false),
                (keyboard, 0, true),
                (keyboard, SHIFT, true)
            ]
        );
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert_eq!(heard(&mut bed), []);
    }

    /// Caps Lock locks what is not locked. Where it is on at the desktop and not on the core keyboard, or the other
    /// way round, a viewer's Caps Lock does another thing on each, and the client is to have the desktop's.
    #[test]
    fn a_viewers_lock_key_does_what_it_does_at_the_desktop() {
        let Some((mut bed, _, viewer)) = viewed(GDK) else {
            return;
        };
        let (core, keyboard) = (CORE_KEYBOARD as u8, bed.state.devs.keyboard as u8);
        let both = |bed: &mut Bed, type_: u8| {
            viewer_key(&viewer, type_, CAPS_LOCK);
            let first = heard(bed);
            key(bed, type_, CAPS_LOCK);
            (first, heard(bed))
        };
        // the same on both: on at the first press, off at the second release
        for (type_, mods) in [
            (KEY_PRESS, Some(LOCK)),
            (KEY_RELEASE, None),
            (KEY_PRESS, None),
            (KEY_RELEASE, Some(0)),
        ] {
            let once = mods.map(|m| (core, m, false)).into_iter().collect();
            assert_eq!(both(&mut bed, type_), (once, vec![]));
        }
        // on at the desktop alone: another key of the viewer's does not take it away, and Caps Lock turns it off
        let reverse = bed.state.devs.keyboard;
        caps_lock(&mut bed, reverse, true);
        assert_eq!(heard(&mut bed), [(keyboard, LOCK, true)]);
        viewer_key(&viewer, KEY_PRESS, SHIFT_L);
        viewer_key(&viewer, KEY_RELEASE, SHIFT_L);
        assert_eq!(
            heard(&mut bed),
            [
                (core, SHIFT, false),
                (core, 0, false),
                (keyboard, LOCK, true)
            ]
        );
        key(&mut bed, KEY_PRESS, SHIFT_L);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert_eq!(heard(&mut bed), []);
        assert_eq!(
            both(&mut bed, KEY_PRESS),
            (vec![(core, LOCK, false)], vec![])
        );
        assert_eq!(
            both(&mut bed, KEY_RELEASE),
            (vec![], vec![(keyboard, 0, true)])
        );
        // now it is on on the core keyboard alone: it turns it on
        assert_eq!(
            both(&mut bed, KEY_PRESS),
            (vec![(keyboard, LOCK, true)], vec![])
        );
        assert_eq!(
            both(&mut bed, KEY_RELEASE),
            (vec![(core, 0, false), (keyboard, LOCK, true)], vec![])
        );
        assert!(bed.state.late_keyboards.ahead.steps.is_empty());
        assert!(bed.state.late_keyboards.ahead.apart.is_empty());
    }

    /// GNOME can take a key, or the agent keep it here, and it never comes back. What it locked is given up when a
    /// later key has come back, or a trip's time is over; while it is down it is held.
    #[test]
    fn a_viewers_key_that_does_not_come_back_is_given_up() {
        let Some((mut bed, _, viewer)) = viewed(GDK) else {
            return;
        };
        let (core, keyboard) = (CORE_KEYBOARD as u8, bed.state.devs.keyboard as u8);
        let caps = |bed: &mut Bed| {
            viewer_key(&viewer, KEY_PRESS, CAPS_LOCK);
            viewer_key(&viewer, KEY_RELEASE, CAPS_LOCK);
            heard(bed)
        };
        assert_eq!(caps(&mut bed), [(core, LOCK, false)]);
        let wait = bed.state.late_keyboards_timeout_ms();
        assert!(wait.is_some_and(|ms| ms > 0 && ms <= 1000), "{wait:?}");
        bed.state.late_keyboards_turn(Instant::now() + TRIP / 2);
        assert_eq!(heard(&mut bed), [], "it may come yet");
        trip_over(&mut bed);
        assert_eq!(heard(&mut bed), [(keyboard, 0, true)]);
        // (the core keyboard's own is on still: off again)
        assert_eq!(caps(&mut bed), [(core, 0, false)]);
        trip_over(&mut bed);
        assert_eq!(heard(&mut bed), []);
        // the next key comes back
        assert_eq!(caps(&mut bed), [(core, LOCK, false)]);
        viewer_key(&viewer, KEY_PRESS, SHIFT_L);
        assert_eq!(heard(&mut bed), [(core, SHIFT | LOCK, false)]);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert_eq!(heard(&mut bed), [(keyboard, SHIFT, true)]);
        viewer_key(&viewer, KEY_RELEASE, SHIFT_L);
        assert_eq!(
            heard(&mut bed),
            [(core, LOCK, false), (keyboard, 0, true)],
            "the core keyboard's lock"
        );
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        caps(&mut bed);
        // a key that is down
        viewer_key(&viewer, KEY_PRESS, CONTROL_L);
        assert_eq!(heard(&mut bed), [(core, CONTROL, false)]);
        trip_over(&mut bed);
        assert_eq!(heard(&mut bed), [], "it is held");
        viewer_key(&viewer, KEY_RELEASE, CONTROL_L);
        assert_eq!(heard(&mut bed), [(core, 0, false)]);
        trip_over(&mut bed);
        assert_eq!(heard(&mut bed), []);
        assert!(bed.state.late_keyboards.ahead.steps.is_empty());
    }

    /// While the desktop's keyboard is in another app, in GNOME's overview or in a drag, no key comes back, and yet the
    /// desktop has what the viewer typed: it counts until the keyboard comes, with the desktop's own word.
    #[test]
    fn a_viewers_key_counts_while_the_desktops_keyboard_is_elsewhere() {
        let Some((mut bed, w, viewer)) = viewed(GDK) else {
            return;
        };
        let (core, keyboard) = (CORE_KEYBOARD as u8, bed.state.devs.keyboard as u8);
        let comes = |bed: &mut Bed, serial: u32, keys: &[u32], locked: u16| {
            keyboard_enter(bed, serial, w, keys);
            let modifiers = wl_keyboard::Event::Modifiers {
                serial,
                mods_depressed: 0,
                mods_latched: 0,
                mods_locked: locked.into(),
                group: 0,
            };
            deliver_keyboard(bed, modifiers);
        };
        let caps = |bed: &mut Bed| {
            viewer_key(&viewer, KEY_PRESS, CAPS_LOCK);
            viewer_key(&viewer, KEY_RELEASE, CAPS_LOCK);
            heard(bed)
        };
        comes(&mut bed, 7, &[], 0);
        keyboard_leave(&mut bed, w, 8);
        assert_eq!(heard(&mut bed), []);
        viewer_key(&viewer, KEY_PRESS, CONTROL_L);
        assert_eq!(heard(&mut bed), [(core, CONTROL, false)]);
        trip_over(&mut bed);
        assert_eq!(heard(&mut bed), [], "held in a drag, say");
        viewer_key(&viewer, KEY_RELEASE, CONTROL_L);
        assert_eq!(heard(&mut bed), [(core, 0, false)]);
        assert_eq!(caps(&mut bed), [(core, LOCK, false)]);
        trip_over(&mut bed);
        assert_eq!(heard(&mut bed), []);
        // GNOME has it too
        comes(&mut bed, 9, &[], LOCK);
        assert_eq!(heard(&mut bed), []);
        keyboard_leave(&mut bed, w, 10);
        assert_eq!(caps(&mut bed), [(core, 0, false)]);
        trip_over(&mut bed);
        assert_eq!(heard(&mut bed), []);
        // GNOME did not take that one
        comes(&mut bed, 11, &[], LOCK);
        assert_eq!(heard(&mut bed), [(keyboard, LOCK, true)]);
        // the keyboard comes with a key of the viewer's down (evdev 29), which the bridge latches: it goes up once
        bed.state.refresh_modmap();
        comes(&mut bed, 12, &[], 0);
        keyboard_leave(&mut bed, w, 13);
        assert_eq!(heard(&mut bed), [(keyboard, 0, true)]);
        viewer_key(&viewer, KEY_PRESS, CONTROL_L);
        trip_over(&mut bed);
        comes(&mut bed, 14, &[29], 0);
        assert_eq!(heard(&mut bed), [(core, CONTROL, false)]);
        viewer_key(&viewer, KEY_RELEASE, CONTROL_L);
        assert_eq!(heard(&mut bed), [(core, 0, false)]);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// A client ends and the next one takes its place in the X server, with the same window ids, before the bridge has
    /// read the old window's end. RECORD's facts come by another way, and can be here first: the old end is not the new
    /// client's.
    #[test]
    fn the_end_of_the_client_before_does_not_end_the_next_one_in_its_place() {
        let Some(mut bed) = bed() else {
            return;
        };
        let keyboard = bed.state.devs.keyboard as u8;
        let root = bed.root;
        // GTK 4's leader window, and its selection
        let start = |bed: &Bed| {
            let c = bed.connect();
            let w = c.generate_id().unwrap();
            c.create_window(
                0,
                w,
                root,
                -100,
                -100,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().override_redirect(1),
            )
            .unwrap();
            select_parts(&c, GDK);
            (c, w)
        };
        let sent = |c: &RustConnection| {
            c.sync().unwrap();
            let mut out = Vec::new();
            while let Some(e) = c.poll_for_event().unwrap() {
                if let Event::XkbStateNotify(e) = e {
                    out.push((e.device_id, u16::from(e.mods), e.response_type & 0x80 != 0));
                }
            }
            out
        };
        let (old, leader) = start(&bed);
        bed.settle();
        late(&mut bed, leader, GDK);
        bed.settle();
        assert_eq!(sent(&old), [(keyboard, 0, true)]);
        // the last the X server says of the keyboard to the bridge for the old one's sake, not read yet either
        for type_ in [KEY_PRESS, KEY_RELEASE] {
            let x = &bed.state.x;
            x.xtest_fake_input(type_, SHIFT_L, 0, x11rb::NONE, 0, 0, 0)
                .unwrap();
        }
        drop(old);
        let (new, again) = loop {
            // (the X server closes a client some time after its connection)
            let gone = bed.client.get_window_attributes(leader).unwrap();
            if gone.reply().is_err() {
                break start(&bed);
            }
        };
        assert_eq!(again, leader, "the same place");
        tell(&mut bed, leader, What::ClientGone);
        late(&mut bed, again, GDK);
        // only now the old leader's DestroyNotify, then the new one's CreateNotify
        bed.settle();
        assert_eq!(sent(&new), [(keyboard, 0, true)]);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert_eq!(sent(&new), [(keyboard, SHIFT, true), (keyboard, 0, true)]);
        // its own end is one
        new.destroy_window(again).unwrap();
        new.sync().unwrap();
        bed.settle();
        assert!(bed.state.late_keyboards.clients.is_empty());
    }

    /// Its end is RECORD's fact, or that of its last window: a late client stays one while the agent restarts and
    /// RECORD follows nobody.
    #[test]
    fn a_client_that_is_gone_is_sent_nothing_more_and_an_agent_restart_ends_nothing() {
        let Some(mut bed) = bed() else {
            return;
        };
        let keyboard = bed.state.devs.keyboard as u8;
        let w = bed.window((20, 20, 120, 90), false, &[]);
        select_state(&bed);
        bed.settle();
        late(&mut bed, w, ALL);
        assert_eq!(heard(&mut bed).len(), 1);
        tell(&mut bed, w, What::ClientGone);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert!(heard(&mut bed).is_empty());
        late(&mut bed, w, ALL);
        assert_eq!(heard(&mut bed), [(keyboard, SHIFT, true)]);
        // (Stopped, which comes before it, also ends the process's idle inhibitors: not in a test)
        bed.state.wm_notice(Notice::Started);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert_eq!(heard(&mut bed), [(keyboard, 0, true)]);
        destroy(&mut bed, w);
        assert!(bed.state.late_keyboards.clients.is_empty());
        key(&mut bed, KEY_PRESS, SHIFT_L);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert!(heard(&mut bed).is_empty());
    }

    /// The bridge hears of the keyboards' states only while a client is late, and never of the pointer's buttons, which
    /// are a part of them: a click wakes nobody.
    #[test]
    fn a_click_is_no_change_of_the_keyboards_state_here() {
        let Some(mut bed) = bed() else {
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        select_state(&bed);
        bed.settle();
        late(&mut bed, w, ALL);
        heard(&mut bed);
        let seen = |bed: &mut Bed, type_: u8, detail: u8| {
            bed.settle();
            bed.state
                .x
                .xtest_fake_input(type_, detail, 0, x11rb::NONE, 0, 0, 0)
                .unwrap();
            bed.state.x.sync().unwrap();
            let mut n = 0;
            while let Some(e) = bed.state.x.poll_for_event().unwrap() {
                n += usize::from(matches!(e, Event::XkbStateNotify(_)));
            }
            n
        };
        assert_eq!(seen(&mut bed, 4, 1), 0, "a button press");
        assert_eq!(seen(&mut bed, 5, 1), 0, "its release");
        assert_eq!(seen(&mut bed, KEY_PRESS, SHIFT_L), 1);
        assert_eq!(seen(&mut bed, KEY_RELEASE, SHIFT_L), 1);
        late(&mut bed, w, 0);
        assert_eq!(seen(&mut bed, KEY_PRESS, SHIFT_L), 0, "nobody is late");
        assert_eq!(seen(&mut bed, KEY_RELEASE, SHIFT_L), 0);
    }
}
