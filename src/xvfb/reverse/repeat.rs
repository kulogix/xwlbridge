//! GNOME's key-repeat rate and delay on the reverse keyboards.
//!
//! The bridge stays on `wl_seat` v5, so the compositor does not repeat keys for it: mutter sends
//! `wl_keyboard.repeat_info` (at `get_keyboard` and on every change of the setting), and the reverse thread puts
//! it onto the reverse keyboards as Xwayland does onto its seat keyboard and that keyboard's master
//! (`xwayland-input.c`, `keyboard_handle_repeat_info`): RepeatKeys on with the desktop's delay and interval, or
//! off when the rate is 0. Repeat then stays server-side, so an X client's `XAutoRepeatOff` and detectable
//! auto-repeat keep working, as on GNOME's own Xwayland.
//!
//! The values are the controls Xorg has: `repeat_delay` in milliseconds, and `repeat_interval` in milliseconds
//! (1000 / rate, rounded, at least 1). A keymap load can reset the controls (the X server compiles a whole new
//! keyboard description), so the latest repeat info is applied again after each load (`keymap::desktop_keymap`).

use x11rb::protocol::xkb::{self, BoolCtrl, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use super::State;
use crate::xvfb::AnyError;

/// GNOME's `wl_keyboard.repeat_info`, as the reverse keyboards take it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Repeat {
    /// Whether RepeatKeys is on (the rate is above 0).
    pub enabled: bool,
    /// The delay before the first repeat, in milliseconds.
    pub delay: u16,
    /// The time between repeats, in milliseconds.
    pub interval: u16,
}

impl Repeat {
    /// The controls for `rate` (Hz, 0 or less turns repeat off) and `delay` (ms). A rate of 33 Hz is a 30 ms
    /// interval, as the desktop reports 30 ms for it.
    pub fn new(rate: i32, delay: i32) -> Repeat {
        let enabled = rate > 0;
        let interval = if enabled {
            (1000.0 / f64::from(rate))
                .round()
                .clamp(1.0, f64::from(u16::MAX)) as u16
        } else {
            0
        };
        Repeat {
            enabled,
            delay: delay.clamp(0, i32::from(u16::MAX)) as u16,
            interval,
        }
    }
}

/// XkbSetControls on `device` over `x` (which has done XkbUseExtension): RepeatKeys is enabled or disabled
/// (`affect_enabled_controls`), and the repeat delay and interval are set with it. `change_controls` names the
/// boolean control whose change the request carries: `XkbRepeatKeysMask`, as Xlib's `XkbSetAutoRepeatRate` (and so
/// `xset r rate`) sends it (the delay and interval go with it).
pub(super) fn set_controls(x: &RustConnection, device: u16, r: Repeat) -> Result<(), AnyError> {
    let enabled = if r.enabled {
        BoolCtrl::REPEAT_KEYS
    } else {
        BoolCtrl::default()
    };
    x.xkb_set_controls(
        device,
        0u8.into(),  // affectInternalRealMods
        0u8.into(),  // internalRealMods
        0u8.into(),  // affectIgnoreLockRealMods
        0u8.into(),  // ignoreLockRealMods
        0u16.into(), // affectInternalVirtualMods
        0u16.into(), // internalVirtualMods
        0u16.into(), // affectIgnoreLockVirtualMods
        0u16.into(), // ignoreLockVirtualMods
        0,           // mouseKeysDfltBtn
        0,           // groupsWrap
        0u16.into(), // accessXOptions
        BoolCtrl::REPEAT_KEYS,
        enabled,
        xkb::Control::from(u32::from(BoolCtrl::REPEAT_KEYS)),
        r.delay,
        // X refuses a repeat interval of 0 (BadValue) even when RepeatKeys is being turned off
        r.interval.max(1),
        0, // slowKeysDelay
        0, // debounceDelay
        0, // mouseKeysDelay
        0, // mouseKeysInterval
        0, // mouseKeysTimeToMax
        0, // mouseKeysMaxSpeed
        0, // mouseKeysCurve
        0, // accessXTimeout
        BoolCtrl::default(),
        BoolCtrl::default(),
        0u16.into(),
        0u16.into(),
        &[0u8; 32],
    )?
    .check()?;
    Ok(())
}

impl State {
    /// `wl_keyboard.repeat_info`: the desktop's repeat rate and delay go onto the reverse keyboards, as Xwayland
    /// puts them onto its seat keyboard and that keyboard's master.
    pub(super) fn desktop_repeat(&mut self, rate: i32, delay: i32) {
        let repeat = Repeat::new(rate, delay);
        self.repeat = Some(repeat);
        // and onto the core keyboard while it is the route for another client's grab of it (`coreroute`)
        self.core_route.desktop_repeat(repeat);
        crate::vlog!(
            "-showwindows: the desktop's key repeat is {} (delay {} ms, interval {} ms)",
            if repeat.enabled { "on" } else { "off" },
            repeat.delay,
            repeat.interval
        );
        self.apply_repeat();
    }

    /// Puts the latest repeat info onto the reverse keyboards again (a keymap load may have reset the controls).
    pub(super) fn reapply_repeat(&mut self) {
        if self.repeat.is_some() {
            self.apply_repeat();
        }
    }

    fn apply_repeat(&mut self) {
        let Some(repeat) = self.repeat else {
            return;
        };
        let keyboards = match super::keymap::keyboards_of(&self.x, self.devs.keyboard) {
            Ok(k) => k,
            Err(e) => {
                self.repeat_failed(&e);
                return;
            }
        };
        for kbd in keyboards {
            if let Err(e) = set_controls(&self.x, kbd, repeat) {
                self.repeat_failed(&e);
                return;
            }
        }
        self.repeat_failed = false;
    }

    fn repeat_failed(&mut self, e: &AnyError) {
        if std::mem::replace(&mut self.repeat_failed, true) {
            crate::vlog!("-showwindows: can't set the reverse keyboards' key repeat again: {e}");
        } else {
            crate::warning!(
                "-showwindows: can't put the desktop's key repeat rate onto the reverse keyboards, so shown \
                 windows repeat at the X server's own rate: {e}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xvfb::reverse::keymap::tests::Bed;

    fn controls(x: &RustConnection, kbd: u16) -> xkb::GetControlsReply {
        x.xkb_get_controls(kbd).unwrap().reply().unwrap()
    }

    /// X keycode of the evdev key `r`, held in the end-to-end check.
    const KEY_R: u8 = 19 + 8;

    #[test]
    fn a_real_x_server_takes_the_desktops_repeat_rate_on_the_reverse_keyboards() {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        // GNOME's 500 ms delay and 33 Hz: the reverse master and its XTest keyboard repeat as the desktop does
        let on = Repeat::new(33, 500);
        for &kbd in &bed.keyboards {
            set_controls(&bed.reverse, kbd, on).unwrap();
        }
        for &kbd in &bed.keyboards {
            let c = controls(&bed.agent, kbd);
            assert_eq!(
                (
                    c.enabled_controls & BoolCtrl::REPEAT_KEYS,
                    c.repeat_delay,
                    c.repeat_interval
                ),
                (BoolCtrl::REPEAT_KEYS, 500, 30),
                "keyboard {kbd}"
            );
        }
        // what a shown client sees as well: hold r for 1 s through the reverse master; at 33 Hz after 500 ms
        // that is the press and about 16 repeats ("Xwayland's model", the report's parity case)
        let count = bed.hold_key_count(KEY_R, std::time::Duration::from_secs(1));
        assert!(
            (16..=20).contains(&count),
            "1 s of r gave {count} KeyPress events, not the desktop's ~17"
        );
        // repeat turned off in Settings: RepeatKeys goes off on both, and the held key does not repeat
        let off = Repeat::new(0, 500);
        for &kbd in &bed.keyboards {
            set_controls(&bed.reverse, kbd, off).unwrap();
        }
        for &kbd in &bed.keyboards {
            let c = controls(&bed.agent, kbd);
            assert_eq!(
                c.enabled_controls & BoolCtrl::REPEAT_KEYS,
                BoolCtrl::default()
            );
            assert_eq!(c.repeat_delay, on.delay, "the delay is left as it was");
        }
        assert_eq!(
            bed.hold_key_count(KEY_R, std::time::Duration::from_secs(1)),
            1,
            "repeat is off"
        );
    }

    #[test]
    fn the_desktops_rate_and_delay_become_repeat_controls() {
        // GNOME's 500 ms delay and 33 Hz (a 30 ms interval)
        assert_eq!(
            Repeat::new(33, 500),
            Repeat {
                enabled: true,
                delay: 500,
                interval: 30
            }
        );
        // 30 Hz rounds to 33 ms; 25 Hz is Xorg's default interval
        assert_eq!(Repeat::new(30, 660).interval, 33);
        assert_eq!(Repeat::new(25, 660).interval, 40);
        // a very fast rate still has a 1 ms interval (X cannot repeat sooner)
        assert_eq!(Repeat::new(2000, 500).interval, 1);
        // zero (or a negative rate, which the protocol allows) turns RepeatKeys off
        for rate in [0, -1] {
            let r = Repeat::new(rate, 500);
            assert!(!r.enabled, "{rate}");
            assert_eq!(r.interval, 0);
            assert_eq!(r.delay, 500);
        }
        // a delay outside the protocol's field is clamped, not wrapped
        assert_eq!(Repeat::new(33, -1).delay, 0);
        assert_eq!(Repeat::new(33, i32::MAX).delay, u16::MAX);
    }
}
