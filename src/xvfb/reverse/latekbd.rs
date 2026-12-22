//! The desktop's keyboard state for the clients that asked for it before the bridge gave them the reverse keyboard.
//!
//! A client is given the reverse master at the CreateNotify of its first top-level window (`adopt_at_create`), which
//! is a race with what the client does next. GDK (GTK 2 and 3) opens a display by creating its leader window and, a
//! few round trips later, selecting XkbStateNotify, XkbMapNotify and XkbNewKeyboardNotify of XkbUseCoreKbd, once and
//! for all. The X server turns that name into a device when the selection is made. A bridge that is a few round trips
//! late (a loaded host, a busy moment) leaves the selection on the core keyboard, which never gets the desktop's keys
//! nor its locks: GDK reads the state once (by then the reverse keyboard's) and never hears of a change, so
//! `gdk_keymap_get_modifier_state` keeps the Shift that was down then for ever, and a password entry's Caps Lock
//! warning stays as it was. On GNOME's own Xwayland there is one seat keyboard and no such race. No request of ours
//! moves another client's selection, and no window a client creates later repairs it.
//!
//! RECORD has the X server's own order of the three requests (the client's CreateWindow, its XkbSelectEvents, our
//! XISetClientPointer), so the clients that lost the race are known ([`What::LateKeyboard`]). That is true only of
//! clients whose window came after this thread began to take the facts and after the present RECORD context began: the
//! facts are read only while `wmfacts::subscribed()`, the windows that are already up are adopted before
//! `wmfacts::subscribe()`, and a new context knows nothing of an old one's requests. Such a client (one started
//! together with the bridge) can be late and is not known to be.
//!
//! The bridge sends the late ones the events they miss: each XkbStateNotify of the reverse keyboard's modifiers and
//! group, with SendEvent to their first top-level window (no event mask: the X server gives it to the window's
//! client), as the server sent it. Xlib takes a sent XKB event like the server's own. A client that selected before it
//! had any window (Qt, Java) is not one of them: it has the core keyboard's keymap too, with one layout, and this
//! group would be wrong in it. The keymap changes need nothing: the X server keeps the XkbNewKeyboardNotify and
//! XkbMapNotify selections per client, not per keyboard (`newKeyboardNotifyMask` and `mapNotifyMask` of its
//! `ClientRec`), so the client hears the reverse keyboard's own load and reads that keymap again. (From the server's
//! source; a late client across a keymap change was not tested.)

use std::collections::HashMap;

use x11rb::connection::RequestConnection as _;
use x11rb::protocol::xkb::{self, ConnectionExt as _, StatePart};
use x11rb::protocol::xproto::{ConnectionExt as _, EventMask, Window};

use super::State;
use crate::xvfb::AnyError;
use crate::xvfb::wmfacts::{Fact, What};

/// The parts of the keyboard's state that go to the late clients: the modifiers and the group (the rest are derived
/// from them, or are the pointer's buttons).
const PARTS: u16 = 0xff;

/// The clients whose XKB state events come from the core keyboard, by resource base, each with its window.
pub(super) type LateKeyboards = HashMap<u32, Window>;

impl State {
    /// A client lost the race, or selected its state events again since, or is gone.
    pub(super) fn late_keyboard_fact(&mut self, f: &Fact) {
        match f.what {
            What::LateKeyboard { window, late: true } => {
                crate::vlog!(
                    "-showwindows: the X client of {window:#x} asked for its keyboard's state before it had the reverse keyboard: it is sent"
                );
                self.late_keyboards.insert(f.client, window);
                // (what it may have read before was the core keyboard's too)
                if let Err(e) = self.hear_keyboard_state(true).and_then(|()| {
                    let state = self.keyboard_state(f.time)?;
                    self.send_keyboard_state(&state, window)
                }) {
                    crate::vlog!("-showwindows: can't send {window:#x} its keyboard's state: {e}");
                }
            }
            What::LateKeyboard { late: false, .. } | What::ClientGone => {
                let was_late = self.late_keyboards.remove(&f.client).is_some();
                if was_late && self.late_keyboards.is_empty() {
                    let _ = self.hear_keyboard_state(false);
                }
            }
            _ => {}
        }
    }

    /// RECORD began or stopped following the clients: their ends may have been missed, and their windows' ids be
    /// another client's by now.
    pub(super) fn late_keyboards_clear(&mut self) {
        if !std::mem::take(&mut self.late_keyboards).is_empty() {
            let _ = self.hear_keyboard_state(false);
        }
    }

    /// The reverse keyboard's state changed.
    pub(super) fn keyboard_state_event(&mut self, e: &xkb::StateNotifyEvent) {
        if u16::from(e.device_id) != self.devs.keyboard || u16::from(e.changed) & PARTS == 0 {
            return;
        }
        for &w in self.late_keyboards.values() {
            if let Err(err) = self.send_keyboard_state(e, w) {
                crate::vlog!("-showwindows: can't send {w:#x} its keyboard's state: {err}");
            }
        }
    }

    /// Whether the reverse keyboard's state changes come to this thread (only while a client needs them).
    fn hear_keyboard_state(&self, on: bool) -> Result<(), AnyError> {
        let (all, none) = (xkb::EventType::STATE_NOTIFY, xkb::EventType::from(0u16));
        let (clear, select) = if on { (none, all) } else { (all, none) };
        self.x
            .xkb_select_events(
                self.devs.keyboard,
                clear,
                select,
                xkb::MapPart::from(0u16),
                xkb::MapPart::from(0u16),
                &xkb::SelectEventsAux::new(),
            )?
            .ignore_error();
        Ok(())
    }

    /// The reverse keyboard's state now, as the event that says it all changed at server time `time`.
    fn keyboard_state(&self, time: u32) -> Result<xkb::StateNotifyEvent, AnyError> {
        let first = self
            .x
            .extension_information(xkb::X11_EXTENSION_NAME)?
            .ok_or("no XKEYBOARD")?
            .first_event;
        let s = self.x.xkb_get_state(self.devs.keyboard)?.reply()?;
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

    /// Sends `e` to the client of `w`. A window that is gone (its client is ending) is no error to tell of.
    fn send_keyboard_state(&self, e: &xkb::StateNotifyEvent, w: Window) -> Result<(), AnyError> {
        self.x
            .send_event(false, w, EventMask::NO_EVENT, e)?
            .ignore_error();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testbed::Bed;
    use crate::bridge::input::{KEY_PRESS, KEY_RELEASE};
    use crate::xvfb::wmfacts::{Fact, What};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xkb::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::Window;
    use x11rb::protocol::xtest::ConnectionExt as _;

    /// The keycode of Shift_L in Xvfb's default keymap (and every evdev one).
    const SHIFT_L: u8 = 50;
    const SHIFT: u16 = 1;

    /// The client asks for its core keyboard's state events, as GDK does.
    fn select_state(bed: &Bed) {
        bed.client.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        bed.client
            .xkb_select_events(
                xkb::ID::USE_CORE_KBD.into(),
                xkb::EventType::from(0u16),
                xkb::EventType::STATE_NOTIFY,
                xkb::MapPart::from(0u16),
                xkb::MapPart::from(0u16),
                &xkb::SelectEventsAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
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
        {
            use x11rb::wrapper::ConnectionExt as _;
            bed.client.sync().unwrap();
        }
        let mut out = Vec::new();
        while let Some(e) = bed.client.poll_for_event().unwrap() {
            if let Event::XkbStateNotify(e) = e {
                out.push((e.device_id, u16::from(e.mods), e.response_type & 0x80 != 0));
            }
        }
        out
    }

    fn fact(bed: &Bed, window: Window, what: What) -> Fact {
        Fact {
            client: bed.state.client_of(window),
            time: 1,
            what,
        }
    }

    #[test]
    fn a_client_that_asked_too_early_is_sent_the_reverse_keyboards_state() {
        let Some(mut bed) = Bed::new(false, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        bed.state
            .x
            .xkb_use_extension(1, 0)
            .unwrap()
            .reply()
            .unwrap();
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
        let late = fact(
            &bed,
            w,
            What::LateKeyboard {
                window: w,
                late: true,
            },
        );
        bed.state.late_keyboard_fact(&late);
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
        let again = fact(
            &bed,
            w,
            What::LateKeyboard {
                window: w,
                late: false,
            },
        );
        bed.state.late_keyboard_fact(&again);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert_eq!(heard(&mut bed), [(keyboard, SHIFT, false)]);
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert!(bed.state.late_keyboards.is_empty());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_client_that_is_gone_is_sent_nothing_more() {
        let Some(mut bed) = Bed::new(false, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        bed.state
            .x
            .xkb_use_extension(1, 0)
            .unwrap()
            .reply()
            .unwrap();
        let w = bed.window((20, 20, 120, 90), false, &[]);
        select_state(&bed);
        bed.settle();
        let late = fact(
            &bed,
            w,
            What::LateKeyboard {
                window: w,
                late: true,
            },
        );
        bed.state.late_keyboard_fact(&late);
        assert_eq!(heard(&mut bed).len(), 1);
        let gone = fact(&bed, w, What::ClientGone);
        bed.state.late_keyboard_fact(&gone);
        key(&mut bed, KEY_PRESS, SHIFT_L);
        assert!(heard(&mut bed).is_empty());
        // nor when RECORD can no longer say who is there
        bed.state.late_keyboard_fact(&late);
        assert_eq!(heard(&mut bed).len(), 1);
        bed.state.late_keyboards_clear();
        key(&mut bed, KEY_RELEASE, SHIFT_L);
        assert!(heard(&mut bed).is_empty());
    }
}
