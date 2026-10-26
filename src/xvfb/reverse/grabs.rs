//! Keyboard grabs of shown windows, by mutter's policy (`grabpolicy`): the
//! rules in force, the `_XWAYLAND_MAY_GRAB_KEYBOARD` announcements, and what
//! an active grab of a shown window would be granted.

use std::time::Duration;

use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

use super::super::grabpolicy::{self, Rules, Verdict, WmClass};
use super::State;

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

    /// Records the announcement for the shown window `w`. Like mutter's
    /// `xwayland-may-grab-keyboard` property it lives as long as the window
    /// is shown (mutter's MetaWindow is managed), so it is gone once the
    /// client unmaps the window. mutter takes it for the window the message
    /// names (`handle_other_xevent`, `src/x11/events.c`) and nothing else:
    /// not for a window it does not manage (one not mapped yet), not for a
    /// managed window's `_NET_WM_USER_TIME_WINDOW` (set aside there for all
    /// but its property changes; measured on GNOME 50.1: no grant), not for
    /// the root. Neither does the bridge.
    pub(super) fn set_may_grab(&mut self, w: Window, value: bool) {
        let flag = if w == self.root {
            None
        } else if let Some(s) = self.windows.get_mut(&w) {
            Some(&mut s.may_grab_keyboard)
        } else {
            self.canvas
                .as_mut()
                .and_then(|c| c.members.get_mut(&w))
                .map(|m| &mut m.may_grab_keyboard)
        };
        let Some(flag) = flag else {
            crate::vlog!(
                "-showwindows: {w:#x} _XWAYLAND_MAY_GRAB_KEYBOARD {}: not a shown window, ignored",
                u8::from(value)
            );
            return;
        };
        let was = std::mem::replace(flag, value);
        let Some((class, verdict)) = self.grab_verdict(w) else {
            return;
        };
        let effect = effect(&verdict);
        if was != value {
            crate::log!(
                "-showwindows: {w:#x} ({class}) announces keyboard grabs: _XWAYLAND_MAY_GRAB_KEYBOARD {}; {effect} ({verdict})",
                u8::from(value)
            );
        } else {
            crate::vlog!(
                "-showwindows: {w:#x} announces keyboard grabs again: _XWAYLAND_MAY_GRAB_KEYBOARD {}; {effect} ({verdict})",
                u8::from(value)
            );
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
        let may_grab = if w == self.root {
            return None;
        } else if let Some(s) = self.windows.get(&w) {
            s.may_grab_keyboard
        } else {
            self.canvas.as_ref()?.members.get(&w)?.may_grab_keyboard
        };
        let class = read_wm_class(&self.x, w);
        let mode = self.grab_mode;
        let verdict = grabpolicy::verdict(self.grab_rules(), &class, may_grab, mode);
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
                    "-showwindows: xwayland-grab-access-rules not read yet: keyboard grabs follow mutter's system list alone for now"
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

    fn apply_grab_rules(&mut self, r: Rules) {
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
        self.grab_rules = Some(r);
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

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        ChangeWindowAttributesAux, CreateWindowAux, EventMask, PropMode, WindowClass,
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
        let mut byte = [0u8; 20];
        byte[5] = 1;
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
}
