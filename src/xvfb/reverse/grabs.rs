//! Keyboard grabs of shown windows, by mutter's policy (`grabpolicy`): the
//! rules in force, the `_XWAYLAND_MAY_GRAB_KEYBOARD` announcements, and what
//! an active grab of a shown window would be granted.

use std::time::Duration;

use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

use super::super::grabpolicy::{self, Rules, Verdict, WmClass};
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
}
