//! The desktop's keyboard state on the reverse keyboards: the layout group (GNOME's input-source switch) and the
//! locked and latched modifiers (Caps Lock, Num Lock, sticky keys) shown windows type with.
//!
//! GNOME puts the input sources of a set into one keymap (`keymap`: all of its layouts are on the reverse
//! keyboards). A switch between them changes only the layout group, and mutter tells a client that only in
//! `wl_keyboard.modifiers`, to the focused client. Lock keys toggled while another app had the keyboard reach a
//! client the same way, when it gets the keyboard (mutter sends `modifiers` right after `enter`). The X server has
//! a state of its own, which only follows the keys it is sent: without this, shown windows kept the first layout
//! after Super+Space, and typed lower case after Caps Lock was turned on in another app.
//!
//! Xwayland puts every `modifiers` onto its seat keyboard and that keyboard's master
//! (`xwayland-input.c`, `keyboard_handle_modifiers`): the locked group, and the depressed, latched and locked
//! modifiers, the 8 real ones (`XkbAllModifiersMask`; libxkbcommon keeps them at indices 0-7). The reverse
//! thread does the same on the reverse master keyboard with XkbLatchLockState, which the X server applies to the
//! master and to every keyboard attached to it:
//! - the locked group and the locked modifiers, on every `modifiers`. The values are absolute, so a Caps Lock
//!   press the X server already toggled, followed by mutter's `modifiers` saying so, changes nothing; both go over
//!   the same X connection, in mutter's order (state before the key, the key, state after it).
//! - the latched modifiers, when they changed since the last request (and after `enter` or a keymap load). The X
//!   server latches through its key-action filters, and a latch request also resets those, so it is not repeated
//!   for nothing on every Shift press.
//! - not the depressed modifiers: no request sets them, and the X server has them from the keys it was sent.
//!   Keys and modifiers already held when the keyboard comes are in `wl_keyboard.enter`'s keys; XTest cannot set
//!   them down without a KeyPress (an Alt held across Alt+Tab would open menu mnemonics), so they are latched
//!   instead, as Xwayland's own enter does: the next key or button carries them, and the X server clears the
//!   latch after it. A long hold is honoured only for that first event, unlike Xwayland. The latches are cleared
//!   on leave and after the first key or button (`clear_held`).
//!
//! x11rb's LatchLockState has no `latchMods` (xcb-proto has a pad byte there), so the request is encoded here.
//!
//! A client of a shown window reads this keyboard as its XkbUseCoreKbd: the bridge adopts it when it creates its
//! first top-level window (`adopt_at_create`), before toolkits read their keymap and lock state (GDK does as its
//! display opens, and keeps that device). So GTK 3 sees all of the keymap's layouts (its shortcuts find c and v
//! under a non-Latin layout, as on Xwayland) and its own Caps/Num Lock state follows the desktop's. GDK does not
//! wait for that: one that selected its keyboard's state events first is sent them (`latekbd`).
//!
//! The core keyboard's lock state is left alone: it is the forward path's keyboard (VNC viewers, engine-side
//! XTest tools). Its keymap is the active layout alone (`Agent::upload_keymap`), and the layout the desktop has
//! active goes to the backend too (`report_group`, `Server::desktop_group`), as a session's keyboard reports it,
//! so the core keyboard follows the switch also while no session runs: for engine-side tools, and for a client
//! that read its keyboard before the bridge adopted it (libX11 keeps the device of its first read). Such a client
//! types the active layout, but has that layout alone (no Latin shortcuts under a non-Latin one).

use std::io::IoSlice;

use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use super::State;
use crate::xvfb::AnyError;

/// `wl_keyboard.modifiers`, the parts the reverse keyboards take: modifier masks in the keymap's modifier
/// indices, and the layout group (an index into the keymap's layouts).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Modifiers {
    pub latched: u32,
    pub locked: u32,
    pub group: u32,
}

/// What one XkbLatchLockState sets on a keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LatchLock {
    /// The locked real modifiers (all 8 are set: those not here are unlocked).
    pub locks: u8,
    /// The locked group.
    pub group: u8,
    /// The latched real modifiers (all 8 are set), or `None`: the latches are left as they are.
    pub latches: Option<u8>,
}

/// The real modifiers of a libxkbcommon mask, as Xwayland takes them (`XkbAllModifiersMask`): the bits above are
/// virtual modifiers, which X does not have.
pub(super) fn real(mask: u32) -> u8 {
    (mask & 0xff) as u8
}

/// The XKB group of mutter's layout index. XKB has 4 groups (the X server wraps a locked group past the keymap's
/// count itself); mutter's index is below its keymap's layout count, at most 4 in a keymap X can load. `& 3` is
/// the X server's own wrap for keymaps of 1, 2 or 4 layouts.
fn group(index: u32) -> u8 {
    (index & 3) as u8
}

/// The desktop's state on the reverse keyboards, as far as this thread put it there.
#[derive(Debug, Default)]
pub(super) struct KbdState {
    /// The latched modifiers last set; `None`: none since the keyboard came, or the keymap was loaded.
    latched: Option<u8>,
    /// The real modifiers of the keys held when the keyboard came, latched for the first key or button.
    held: u8,
    /// The locked group and modifiers last set (for the log).
    last: Option<(u8, u8)>,
    /// The desktop's layout last reported to the backend; `None`: none since the keyboard came.
    reported: Option<u32>,
    /// A request failed once (warned; later failures are only logged with -verbose).
    failed: bool,
}

impl KbdState {
    /// The request that puts the desktop's state `m` on the reverse keyboards; remembers what it sets.
    pub fn next(&mut self, m: Modifiers) -> LatchLock {
        let latches = real(m.latched) | self.held;
        let changed = self.latched != Some(latches);
        self.latched = Some(latches);
        LatchLock {
            locks: real(m.locked),
            group: group(m.group),
            latches: changed.then_some(latches),
        }
    }

    /// The modifiers of the keys held when the keyboard came (`wl_keyboard.enter`): latched with the desktop's
    /// own latches for the next key or button.
    pub fn set_held(&mut self, mods: u8) {
        self.held = mods;
        self.latched = None;
    }

    /// The first key or button after the keyboard came has carried the held modifiers, or the keyboard left: the
    /// X server cleared its latches with that event, so the next `next` sets them again (the desktop's own
    /// sticky latches included, if mutter reports them still).
    pub fn clear_held(&mut self) {
        if self.held != 0 {
            self.held = 0;
            self.latched = None;
        }
    }

    /// The latches go onto the reverse keyboards again with the next `next`, whether they changed or not: the
    /// X server may still hold ones this thread no longer means (the latches for the keys held at enter, when the
    /// first key after enter went to the core keyboard instead, `coreroute`).
    pub fn forget_latches(&mut self) {
        self.latched = None;
    }

    /// Whether the desktop's layout `group` (mutter's index) is news to the backend; remembers it.
    pub fn report(&mut self, group: u32) -> bool {
        self.reported.replace(group) != Some(group)
    }

    /// The keyboard came to one of our windows, or the reverse keyboards got a keymap: what the X server has
    /// latched may be anything by now, so the next state sets the latches again; and the backend may have had
    /// another layout from a session's keyboard meanwhile, so the next state reports the layout again (the
    /// backend takes a layout it has as no change).
    pub fn reset(&mut self) {
        self.latched = None;
        self.reported = None;
    }
}

/// XkbLatchLockState on `device` (xkbLatchLockStateReq in XKBproto.h, 16 bytes): lock group `s.group` and
/// exactly the modifiers `s.locks` (affect all 8), latch exactly `s.latches` (affect all 8) when it is there, no
/// group latch. Every mask is a subset of its affect mask, so the X server has no BadMatch for it.
pub(super) fn latch_lock_state(major: u8, device: u16, s: &LatchLock) -> [u8; 16] {
    let mut r = [0u8; 16];
    r[0] = major;
    r[1] = xkb::LATCH_LOCK_STATE_REQUEST;
    // the length in 4-byte units
    r[2..4].copy_from_slice(&4u16.to_ne_bytes());
    r[4..6].copy_from_slice(&device.to_ne_bytes());
    // affectModLocks, modLocks, lockGroup, groupLock
    r[6] = 0xff;
    r[7] = s.locks;
    r[8] = 1;
    r[9] = s.group;
    // affectModLatches, latchMods (then a pad, latchGroup false and groupLatch 0)
    r[10] = if s.latches.is_some() { 0xff } else { 0 };
    r[11] = s.latches.unwrap_or(0);
    r
}

/// Puts `s` onto keyboard `device` (the reverse master: the X server does its attached keyboards too) over `x`,
/// which has done XkbUseExtension. There is no reply: the X server has the state before any key sent after it on
/// the same connection. With `check`, waits for the request's error, if any (else an error comes to the event
/// loop).
pub(super) fn apply(
    x: &RustConnection,
    device: u16,
    s: &LatchLock,
    check: bool,
) -> Result<(), AnyError> {
    let major = x
        .extension_information(xkb::X11_EXTENSION_NAME)?
        .ok_or("no XKB")?
        .major_opcode;
    let request = latch_lock_state(major, device, s);
    let cookie = x.send_request_without_reply(&[IoSlice::new(&request)], Vec::new())?;
    if check {
        cookie.check()?;
    }
    Ok(())
}

/// XkbLatchLockState that locks layout `index` (mutter's, as [`group`] takes it) as the group of `device` and
/// changes nothing else: no modifier is affected. The agent's, under `-reverseinput` without `-showwindows`: it
/// knows the desktop's active layout (`Server::keymap_group`) but not its locks.
pub(super) fn group_lock(major: u8, device: u16, index: u32) -> [u8; 16] {
    let mut r = latch_lock_state(
        major,
        device,
        &LatchLock {
            locks: 0,
            group: group(index),
            latches: None,
        },
    );
    // affectModLocks: none
    r[6] = 0;
    r
}

/// Sends [`group_lock`] over `x` (XKB on) and waits for the X server's answer: a refused one would leave the
/// reverse keyboards on another layout.
pub(super) fn lock_group(x: &RustConnection, device: u16, index: u32) -> Result<(), AnyError> {
    let major = x
        .extension_information(xkb::X11_EXTENSION_NAME)?
        .ok_or("no XKB")?
        .major_opcode;
    let request = group_lock(major, device, index);
    x.send_request_without_reply(&[IoSlice::new(&request)], Vec::new())?
        .check()?;
    Ok(())
}

impl State {
    /// `wl_keyboard.modifiers`: the desktop's layout group and lock state go onto the reverse keyboards, as
    /// Xwayland puts them onto its seat keyboard and that keyboard's master.
    pub(super) fn desktop_modifiers(&mut self, m: Modifiers) {
        // and onto the core keyboard while it is the route for another client's grab of it (`coreroute`)
        self.core_route.desktop_modifiers(m);
        // the core keyboard's layout follows (engine-side tools, clients adopted late), whatever the reverse
        // keyboards can do
        if self.kbd_state.report(m.group) {
            (self.report_group)(m.group);
        }
        if !self.keymap.has_xkb() {
            return;
        }
        let s = self.kbd_state.next(m);
        let was = self.kbd_state.last.replace((s.group, s.locks));
        if was.is_none_or(|(g, _)| g != s.group) {
            crate::log!(
                "-showwindows: keyboard layout {} of the desktop's keymap is active in shown windows",
                s.group
            );
        }
        if was.is_none_or(|(_, l)| l != s.locks) {
            crate::vlog!(
                "-showwindows: the desktop's locked modifiers {:#04x}",
                s.locks
            );
        }
        // the first state after the keyboard came (or after a latch) is checked: a refused request would leave
        // shown windows on the X server's own state
        if let Err(e) = apply(&self.x, self.devs.keyboard, &s, s.latches.is_some()) {
            if std::mem::replace(&mut self.kbd_state.failed, true) {
                crate::vlog!("-showwindows: can't set the reverse keyboard's state again: {e}");
            } else {
                crate::warning!(
                    "-showwindows: can't put the desktop's layout and lock state onto the reverse keyboard, so \
                     shown windows may type another layout or case: {e}"
                );
            }
        }
        // the state leaves at once: the keys of the same input frame go out
        // after it, not with the loop's flush after the repaints
        let _ = self.x.flush();
    }
}

/// The real modifiers the held `keys` (evdev keycodes from `wl_keyboard.enter`) depress, according to the X
/// keyboard's modifier map `modmap` (keycode, real modifiers). Keys with no modifier mapping contribute nothing;
/// so does a keycode the X keymap cannot have.
pub(super) fn latch_mask(keys: &[u32], modmap: &[(u8, u8)]) -> u8 {
    let mods = |kc: u8| {
        modmap
            .iter()
            .find_map(|&(k, m)| (k == kc).then_some(m))
            .unwrap_or(0)
    };
    keys.iter().fold(0, |mask, &key| {
        let kc = key.checked_add(8).and_then(|k| u8::try_from(k).ok());
        kc.map_or(mask, |kc| mask | mods(kc))
    })
}

#[cfg(test)]
thread_local! {
    static MODMAP_QUERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The XKB modifier-map replies this thread waited for (tests: a key or
/// button event must not add one).
#[cfg(test)]
pub(super) fn modmap_queries() -> usize {
    MODMAP_QUERIES.with(|c| c.get())
}

/// The modifier map of keyboard `device` over `x` (XKB on): (keycode, real
/// modifiers) pairs; one XKB round trip.
fn modmap(x: &RustConnection, device: u16) -> Result<Vec<(u8, u8)>, AnyError> {
    #[cfg(test)]
    MODMAP_QUERIES.with(|c| c.set(c.get() + 1));
    let map = x
        .xkb_get_map(
            device,
            xkb::MapPart::MODIFIER_MAP,
            xkb::MapPart::default(),
            0,           // first_type
            0,           // n_types
            0,           // first_key_sym
            0,           // n_key_syms
            0,           // first_key_action
            0,           // n_key_actions
            0,           // first_key_behavior
            0,           // n_key_behaviors
            0u16.into(), // virtual_mods
            0,           // first_key_explicit
            0,           // n_key_explicit
            0,           // first_mod_map_key
            0,           // n_mod_map_keys
            0,           // first_v_mod_map_key
            0,           // n_v_mod_map_keys
        )?
        .reply()?
        .map;
    Ok(map
        .modmap_rtrn
        .unwrap_or_default()
        .iter()
        .map(|m| (m.keycode, u16::from(m.mods) as u8))
        .collect())
}

/// The modifier map of keyboard `device` over `x` (XKB on): (keycode, real
/// modifiers) pairs.
pub(super) fn modifier_map(x: &RustConnection, device: u16) -> Result<Vec<(u8, u8)>, AnyError> {
    modmap(x, device)
}

/// The modifier map of keyboard `device` over `x` (XKB on), and the latches for `keys` ([`latch_mask`]).
#[cfg(test)]
pub(super) fn held_modifiers(
    x: &RustConnection,
    device: u16,
    keys: &[u32],
) -> Result<u8, AnyError> {
    let modmap = modmap(x, device)?;
    Ok(latch_mask(keys, &modmap))
}

/// The first keycode in the cached modifier map `modmap` that depresses one
/// of `mask`'s real modifier bits (used to mirror GNOME's drag action).
pub(super) fn modifier_keycode_in(modmap: &[(u8, u8)], mask: u8) -> Option<u8> {
    modmap
        .iter()
        .find(|(_, m)| m & mask != 0)
        .map(|(kc, _)| *kc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xvfb::reverse::keymap::tests::{Bed, components};
    use x11rb::protocol::xproto::ConnectionExt as _;

    #[test]
    fn the_desktops_locks_and_layout_become_the_reverse_keyboards() {
        let mut k = KbdState::default();
        // [us, de] with de active, Caps Lock and Num Lock on (Lock and Mod2 at libxkbcommon's indices 1 and 4)
        let s = k.next(Modifiers {
            latched: 0,
            locked: 0x12,
            group: 1,
        });
        assert_eq!(
            s,
            LatchLock {
                locks: 0x12,
                group: 1,
                latches: Some(0),
            }
        );
        // a virtual modifier's bit (index 8 and up) is not X's: left out, as Xwayland does
        let s = k.next(Modifiers {
            latched: 0,
            locked: 0x112,
            group: 1,
        });
        assert_eq!((s.locks, s.group), (0x12, 1));
        // the group stays in XKB's four
        for (index, g) in [(0, 0), (3, 3), (4, 0), (5, 1)] {
            let s = k.next(Modifiers {
                group: index,
                ..Modifiers::default()
            });
            assert_eq!(s.group, g, "{index}");
        }
        // the same state again (mutter repeats it with every Shift press): the same request, idempotent
        let a = k.next(Modifiers {
            locked: 2,
            ..Modifiers::default()
        });
        let b = k.next(Modifiers {
            locked: 2,
            ..Modifiers::default()
        });
        assert_eq!(a, b);
    }

    #[test]
    fn held_keys_latch_only_their_modifiers_for_the_first_event() {
        // Shift_L, Control_L and Alt_L (evdev 42, 29, 56; X keycodes 50, 37, 64) in the modifier map
        let modmap = [(50, 1), (62, 1), (37, 4), (105, 4), (64, 8), (108, 8)];
        // Shift held with an ordinary key: only Shift is latched
        assert_eq!(latch_mask(&[42, 38], &modmap), 1);
        // Shift and Control held: both
        assert_eq!(latch_mask(&[42, 29], &modmap), 5);
        // a key with no modifier mapping, and a keycode X cannot have: nothing
        assert_eq!(latch_mask(&[38], &modmap), 0);
        assert_eq!(latch_mask(&[u32::MAX], &modmap), 0);
    }

    #[test]
    fn held_modifiers_are_latched_with_the_desktops_own_and_cleared_after_it() {
        let mut k = KbdState::default();
        let desktop = Modifiers {
            latched: 0x04,
            ..Modifiers::default()
        };
        // the keyboard came with Shift held (1) while the desktop has Control latched (4)
        k.set_held(0x01);
        assert_eq!(k.next(desktop).latches, Some(0x05));
        // mutter repeats its state (every Shift press): the held latch is not sent again
        assert_eq!(k.next(desktop).latches, None);
        // the first key or button carried both; the X server cleared its latches, so the desktop's own go on again
        k.clear_held();
        assert_eq!(k.next(desktop).latches, Some(0x04));
        assert_eq!(k.next(desktop).latches, None);
        // a keymap load resets the tracking but not the keys still held
        k.set_held(0x02);
        k.reset();
        assert_eq!(k.next(Modifiers::default()).latches, Some(0x02));
    }

    #[test]
    fn latches_go_when_they_changed_and_after_the_keyboard_came() {
        let mut k = KbdState::default();
        let m = |latched| Modifiers {
            latched,
            ..Modifiers::default()
        };
        // the first state sets them (even none: the X server may have some of its own)
        assert_eq!(k.next(m(0)).latches, Some(0));
        assert_eq!(k.next(m(0)).latches, None);
        // a sticky Shift, then the key it applied to cleared it
        assert_eq!(k.next(m(1)).latches, Some(1));
        assert_eq!(k.next(m(1)).latches, None);
        assert_eq!(k.next(m(0)).latches, Some(0));
        // the keyboard left and came back (or a keymap was loaded): set again
        k.reset();
        assert_eq!(k.next(m(0)).latches, Some(0));
        // the locks and the group go every time
        let s = k.next(Modifiers {
            locked: 2,
            group: 1,
            latched: 0,
        });
        assert_eq!((s.locks, s.group, s.latches), (2, 1, None));
    }

    #[test]
    fn the_backend_hears_of_each_new_layout_once() {
        let mut k = KbdState::default();
        // the first state the thread hears, whatever it is (the core keyboard may hold another layout)
        assert!(k.report(0));
        // mutter repeats it with every change of modifiers and after every enter
        assert!(!k.report(0));
        // Super+Space, and back
        assert!(k.report(1));
        assert!(!k.report(1));
        assert!(k.report(0));
        // the keyboard left and came back (or a keymap was loaded): reported again, since a session's keyboard
        // may have told the backend another layout meanwhile (a switch made while no shown window had the keyboard)
        k.reset();
        assert!(k.report(0));
        assert!(!k.report(0));
    }

    #[test]
    fn the_agents_group_lock_touches_no_modifier() {
        // x11rb's request with the group locked and no modifier affected, byte for byte
        for (index, g) in [(0, 0), (1, 1), (2, 2), (3, 3), (5, 1)] {
            let theirs = xkb::LatchLockStateRequest {
                device_spec: 9,
                affect_mod_locks: 0u8.into(),
                mod_locks: 0u8.into(),
                lock_group: true,
                group_lock: (g as u8).into(),
                affect_mod_latches: 0u8.into(),
                latch_group: false,
                group_latch: 0,
            }
            .serialize(135)
            .0[0]
                .to_vec();
            assert_eq!(group_lock(135, 9, index).to_vec(), theirs, "{index}");
        }
    }

    #[test]
    fn latch_lock_state_is_x11rbs_request_with_the_latched_modifiers() {
        let s = LatchLock {
            locks: 0x12,
            group: 1,
            latches: None,
        };
        let ours = latch_lock_state(135, 9, &s);
        let theirs = |affect_mod_latches: u8| {
            xkb::LatchLockStateRequest {
                device_spec: 9,
                affect_mod_locks: 0xffu8.into(),
                mod_locks: 0x12u8.into(),
                lock_group: true,
                group_lock: 1u8.into(),
                affect_mod_latches: affect_mod_latches.into(),
                latch_group: false,
                group_latch: 0,
            }
            .serialize(135)
            .0[0]
                .to_vec()
        };
        // without latches: byte for byte x11rb's (header, length 4, device, masks, group)
        assert_eq!(ours.to_vec(), theirs(0));
        assert_eq!(
            usize::from(u16::from_ne_bytes([ours[2], ours[3]])) * 4,
            ours.len()
        );
        // with them: x11rb has no byte for latchMods (byte 11 is a pad in xcb-proto), ours carries them
        let ours = latch_lock_state(
            135,
            9,
            &LatchLock {
                latches: Some(0x01),
                ..s
            },
        );
        let x11rb = theirs(0xff);
        assert_eq!((x11rb[10], x11rb[11]), (0xff, 0));
        assert_eq!((ours[10], ours[11]), (0xff, 0x01));
        assert_eq!(ours[..10], x11rb[..10]);
        assert_eq!(ours[12..], x11rb[12..]);
    }

    /// XkbGetState on keyboard `kbd`: (locked modifiers, locked group, latched modifiers).
    fn state_of(x: &RustConnection, kbd: u16) -> (u8, u8, u8) {
        let st = x.xkb_get_state(kbd).unwrap().reply().unwrap();
        (
            u16::from(st.locked_mods) as u8,
            u8::from(st.locked_group),
            u16::from(st.latched_mods) as u8,
        )
    }

    /// Whether keyboard `kbd`'s indicator `name` ("Caps Lock", "Num Lock") is on.
    fn led(x: &RustConnection, kbd: u16, name: &str) -> bool {
        let atom = x
            .intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let r = x
            .xkb_get_named_indicator(kbd, xkb::LedClass::DFLT_XI_CLASS, xkb::ID::DFLT_XI_ID, atom)
            .unwrap()
            .reply()
            .unwrap();
        assert!(r.found, "{name}");
        r.on
    }

    const KEY_Y: u8 = 21 + 8;
    const KEY_A: u8 = 30 + 8;
    const SHIFT: u16 = 0x01;
    const LOCK: u8 = 0x02;
    const MOD2: u8 = 0x10;

    #[test]
    fn a_real_x_server_maps_the_keys_held_at_enter_to_real_modifiers() {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let set = components("pc+us+inet(evdev)");
        for &k in &bed.keyboards {
            super::super::keymap::load_by_name(&bed.reverse, k, &set).unwrap();
        }
        let master = *bed.keyboards.last().unwrap();
        // Shift_L, Control_L and Alt_L are held when the keyboard enters
        assert_eq!(
            held_modifiers(&bed.reverse, master, &[42, 29, 56]).unwrap(),
            0x01 | 0x04 | 0x08
        );
        // an ordinary key held alone latches nothing
        assert_eq!(held_modifiers(&bed.reverse, master, &[38]).unwrap(), 0);
        // and the latches carry into the next key, which the X server then clears
        let mut k = KbdState::default();
        k.set_held(held_modifiers(&bed.reverse, master, &[42]).unwrap());
        let s = k.next(Modifiers::default());
        apply(&bed.reverse, master, &s, true).unwrap();
        assert_eq!(state_of(&bed.agent, master).2, 0x01);
        let (_, state) = bed.type_key_state(KEY_A);
        assert_eq!(state & SHIFT, SHIFT, "{state:#x}");
        assert_eq!(state_of(&bed.agent, master).2, 0);
    }

    #[test]
    fn a_real_x_server_takes_the_desktops_layout_and_locks_on_the_reverse_keyboards_only() {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        // GNOME's [us, de]: one keymap, de the second layout
        let set = components("pc+us+de:2+inet(evdev)");
        for &k in &bed.keyboards {
            super::super::keymap::load_by_name(&bed.reverse, k, &set).unwrap();
        }
        let master = *bed.keyboards.last().unwrap();
        // the shown client reads XKB state as Xlib's clients do (they say they use XKB)
        bed.shown.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        let core_before = state_of(&bed.agent, bed.core);
        let mut k = KbdState::default();
        // Super+Space to de while Caps Lock and Num Lock are on
        let s = k.next(Modifiers {
            latched: 0,
            locked: u32::from(LOCK | MOD2),
            group: 1,
        });
        apply(&bed.reverse, master, &s, true).unwrap();
        // the master and its XTest keyboard (the X server does the attached keyboards)
        for &kbd in &bed.keyboards {
            assert_eq!(
                state_of(&bed.agent, kbd),
                (LOCK | MOD2, 1, 0),
                "keyboard {kbd}"
            );
            assert!(led(&bed.agent, kbd, "Caps Lock") && led(&bed.agent, kbd, "Num Lock"));
        }
        // the core keyboard (the forward path) is untouched
        assert_eq!(state_of(&bed.agent, bed.core), core_before);
        assert!(!led(&bed.agent, bed.core, "Caps Lock"));
        // a key typed as the reverse thread types: the shown client's KeyPress is in group 2 with the locks
        let (kc, state) = bed.type_key_state(KEY_Y);
        assert_eq!(kc, KEY_Y);
        assert_eq!((state >> 13) & 3, 1, "{state:#x}");
        assert_eq!(
            state & u16::from(LOCK | MOD2),
            u16::from(LOCK | MOD2),
            "{state:#x}"
        );
        // the state is still the desktop's after the key
        assert_eq!(state_of(&bed.agent, master), (LOCK | MOD2, 1, 0));
        // back to us, the locks off
        let s = k.next(Modifiers::default());
        apply(&bed.reverse, master, &s, true).unwrap();
        for &kbd in &bed.keyboards {
            assert_eq!(state_of(&bed.agent, kbd), (0, 0, 0), "keyboard {kbd}");
            assert!(!led(&bed.agent, kbd, "Caps Lock"));
        }
        let (_, state) = bed.type_key_state(KEY_Y);
        assert_eq!(state & 0x6012, 0, "{state:#x}");
        // a sticky Shift (latched on the desktop): the next key is shifted, and the X server clears the latch
        let s = k.next(Modifiers {
            latched: u32::from(SHIFT),
            ..Modifiers::default()
        });
        assert_eq!(s.latches, Some(1));
        apply(&bed.reverse, master, &s, true).unwrap();
        assert_eq!(state_of(&bed.agent, master), (0, 0, 1));
        let (_, state) = bed.type_key_state(KEY_A);
        assert_eq!(state & SHIFT, SHIFT, "{state:#x}");
        assert_eq!(state_of(&bed.agent, master).2, 0);
        // mutter says the latch is gone: nothing is left latched
        let s = k.next(Modifiers::default());
        apply(&bed.reverse, master, &s, true).unwrap();
        assert_eq!(state_of(&bed.agent, master), (0, 0, 0));
        assert_eq!(state_of(&bed.agent, bed.core), core_before);
    }

    #[test]
    fn a_caps_lock_press_and_the_desktops_state_after_it_agree() {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let set = components("pc+us+inet(evdev)");
        for &k in &bed.keyboards {
            super::super::keymap::load_by_name(&bed.reverse, k, &set).unwrap();
        }
        let master = *bed.keyboards.last().unwrap();
        bed.shown.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        let mut k = KbdState::default();
        const CAPS: u8 = 58 + 8;
        // Caps Lock typed in the shown window: the X server locks it itself, then mutter's state says so
        bed.type_key_state(CAPS);
        assert_eq!(state_of(&bed.agent, master).0, LOCK);
        let s = k.next(Modifiers {
            locked: u32::from(LOCK),
            ..Modifiers::default()
        });
        apply(&bed.reverse, master, &s, true).unwrap();
        assert_eq!(state_of(&bed.agent, master).0, LOCK);
        assert_eq!(
            bed.type_key_state(KEY_A).1 & u16::from(LOCK),
            u16::from(LOCK)
        );
        // and off again
        bed.type_key_state(CAPS);
        let s = k.next(Modifiers::default());
        apply(&bed.reverse, master, &s, true).unwrap();
        assert_eq!(state_of(&bed.agent, master).0, 0);
        assert_eq!(bed.type_key_state(KEY_A).1 & u16::from(LOCK), 0);
        // Caps Lock turned on in another app: only mutter's state says so, and the next key is upper case
        let s = k.next(Modifiers {
            locked: u32::from(LOCK),
            ..Modifiers::default()
        });
        apply(&bed.reverse, master, &s, true).unwrap();
        assert_eq!(
            bed.type_key_state(KEY_A).1 & u16::from(LOCK),
            u16::from(LOCK)
        );
        // then pressed in the shown window: off, on both sides
        bed.type_key_state(CAPS);
        assert_eq!(state_of(&bed.agent, master).0, 0);
    }
}
