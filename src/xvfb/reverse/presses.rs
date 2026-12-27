//! The X server's time of each of the desktop's presses.
//!
//! mutter's rules for the focus compare times (`activation`): a window's `_NET_WM_USER_TIME` and a request's time are
//! the X server's, the desktop's last input has the compositor's. The bridge pairs the two clocks at every press: the
//! raw event of the press it sent (XTest, or the seat) brings the X server's time of it.
//!
//! The pair must be of one and the same press. A press is noted when it is sent to X, with the master device its raw
//! event comes from, and taken when that event comes. A press that makes no raw event of the devices listened to must
//! never be left waiting: from then on every press would be paired with the time of an older one, a new window's user
//! time would come out older than the last key in the window with the keyboard, and the desktop would open it without
//! the keyboard. The keys typed into a launcher's grab did that: they go to the core keyboard (`coreroute`), whose raw
//! presses are followed while they do.

use super::State;

/// A press sent to X, waiting for its raw event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SentPress {
    /// The master device its raw event comes from.
    device: u16,
    /// The keycode or button number.
    detail: u8,
    /// The compositor time it came with.
    c_ms: u32,
}

/// Presses kept waiting at most.
const MAX_WAITING: usize = 8;

impl State {
    /// The desktop's press of `input_time` went to X as key or button `detail` of master device `device`.
    pub(super) fn press_sent(&mut self, device: u16, detail: u8) {
        if self.pending_x.len() >= MAX_WAITING {
            self.pending_x.pop_front();
        }
        self.pending_x.push_back(SentPress {
            device,
            detail,
            c_ms: self.input_time,
        });
    }

    /// The raw press of `detail` on master device `device` came, stamped `x_ms`: the oldest such press sent is that
    /// one. What was sent before it has no raw event to come any more. A press that was not noted (a wheel's step, the
    /// Escape for a menu left open) has no compositor time and pairs nothing.
    pub(super) fn note_x_press(&mut self, device: u16, detail: u32, x_ms: u32) {
        let Some(i) = self
            .pending_x
            .iter()
            .position(|p| p.device == device && u32::from(p.detail) == detail)
        else {
            return;
        };
        let c_ms = self.pending_x[i].c_ms;
        self.pending_x.drain(..=i);
        self.press_time(c_ms, x_ms);
    }

    /// The press of compositor time `c_ms` has X server time `x_ms`.
    pub(super) fn press_time(&mut self, c_ms: u32, x_ms: u32) {
        self.x_offset = Some(c_ms.wrapping_sub(x_ms));
        if let Some(i) = self.last_input.as_mut()
            && i.c_ms == c_ms
        {
            i.x_ms = x_ms;
        }
    }
}

#[cfg(all(test, feature = "gnome"))]
mod tests {
    use std::time::{Duration, Instant};

    use wayland_client::Proxy as _;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
        GrabMode, GrabStatus, PropMode, Window, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::super::testbed::Bed;
    use super::super::testbed::tests::set_sync_scale;
    use crate::xvfb::activation::Input;
    use crate::xvfb::winsync::Request;

    /// evdev keys and a mouse button above the ten of the X server's XTest pointer.
    const KEY_A: u32 = 30;
    const KEY_N: u32 = 49;
    const KEY_ENTER: u32 = 28;
    const KEY_MICMUTE: u32 = 248;
    const BTN_LEFT: u32 = 0x110;
    const BTN_BACK: u32 = 0x116;

    /// A shown window with the desktop's keyboard and pointer, another one of another program, and a client without a
    /// window (a launcher).
    struct Desk {
        bed: Bed,
        a: Window,
        b: Window,
        _other: RustConnection,
        /// Watches `a` for the input the bridge sends.
        watch: RustConnection,
        launcher: RustConnection,
        /// The compositor's clock: its times are far from the X server's, and every press is 1 s after the last while
        /// the X server sees them a few ms apart, so the wrong pair is off by a second at least.
        c_ms: u32,
    }

    impl Desk {
        fn on(engine: &str) -> Option<Desk> {
            let bed = match engine {
                "xvfb" => Bed::new(false, []),
                "xvnc" => Bed::on_xvnc(),
                _ => Bed::on_xwayland(),
            };
            let Some(mut bed) = bed else {
                eprintln!("skipped: no {engine} here");
                return None;
            };
            set_sync_scale(&mut bed, 1);
            let sync = bed.state.sync.as_mut().unwrap();
            sync.available = true;
            sync.on = true;
            sync.features = ["initial-state", "map-focus", "state"]
                .map(str::to_owned)
                .to_vec();
            bed.state.announce_wm().unwrap();
            let a = bed.window((20, 20, 300, 200), false, &[]);
            bed.settle();
            let other = bed.connect();
            let b = new_toplevel(&other, bed.root);
            other.map_window(b).unwrap();
            other.sync().unwrap();
            bed.settle();
            assert!(bed.state.windows.contains_key(&b), "{engine}: shown");
            let (watch, launcher, route) = (bed.connect(), bed.connect(), bed.connect());
            watch
                .change_window_attributes(
                    a,
                    &ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS),
                )
                .unwrap()
                .check()
                .unwrap();
            bed.state.attach_core_route(route);
            bed.state.core_route.set_agent_focus(Box::new(|| None));
            let mut desk = Desk {
                bed,
                a,
                b,
                _other: other,
                watch,
                launcher,
                c_ms: 700_000_000,
            };
            desk.focus();
            Some(desk)
        }

        /// The desktop's keyboard and pointer enter `a`.
        fn focus(&mut self) {
            let surface = self.bed.state.windows[&self.a].surface.id().protocol_id();
            let keyboard = self.bed.state.keyboard.as_ref().unwrap().id().protocol_id();
            let pointer = self.bed.state.pointer.as_ref().unwrap().id().protocol_id();
            let mut e = 5u32.to_ne_bytes().to_vec();
            e.extend_from_slice(&surface.to_ne_bytes());
            let mut k = e.clone();
            k.extend_from_slice(&0u32.to_ne_bytes());
            self.bed.mutter.send_event(keyboard, 1, &k);
            for v in [50i32, 50] {
                e.extend_from_slice(&(v * 256).to_ne_bytes());
            }
            self.bed.mutter.send_event(pointer, 0, &e);
            self.bed.settle();
            assert_eq!(self.bed.state.keyboard_on, Some(self.a));
            assert_eq!(self.bed.state.pointer_on, Some(self.a));
        }

        fn input(&mut self, object: u32, code: u32) {
            self.c_ms += 1_000;
            for (t, down) in [(0, 1u32), (30, 0)] {
                let e: Vec<u8> = [9, self.c_ms + t, code, down]
                    .iter()
                    .flat_map(|v: &u32| v.to_ne_bytes())
                    .collect();
                self.bed.mutter.send_event(object, 3, &e);
                self.bed.settle();
                if let Some(x) = self.bed.state.core_route.connection() {
                    x.sync().unwrap();
                }
                self.bed.settle();
            }
        }

        /// A key pressed and released: its compositor time.
        fn key(&mut self, key: u32) -> u32 {
            let keyboard = self.bed.state.keyboard.as_ref().unwrap().id().protocol_id();
            self.input(keyboard, key);
            self.c_ms
        }

        /// A mouse button pressed and released on `a`: its compositor time.
        fn button(&mut self, button: u32) -> u32 {
            let pointer = self.bed.state.pointer.as_ref().unwrap().id().protocol_id();
            self.input(pointer, button);
            self.c_ms
        }

        /// The launcher grabs the keyboard (dmenu's way) or lets it go; the route follows.
        fn grab(&mut self, on: bool) {
            if on {
                let r = self
                    .launcher
                    .grab_keyboard(
                        true,
                        self.bed.root,
                        x11rb::CURRENT_TIME,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )
                    .unwrap()
                    .reply()
                    .unwrap();
                assert_eq!(r.status, GrabStatus::SUCCESS);
            } else {
                self.launcher.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
                self.launcher.sync().unwrap();
            }
        }

        /// The last input the bridge knows, as `activation` gets it: (compositor time, X time).
        fn last(&self) -> (u32, u32) {
            let Input { c_ms, x_ms, .. } = self.bed.state.last_input.expect("an input");
            (c_ms, x_ms)
        }

        /// The other program asks for its window `b` with the X time `x_ms` (`_NET_ACTIVE_WINDOW`): the time the desktop
        /// is asked to activate it with (None: refused).
        fn ask(&mut self, x_ms: u32) -> Option<u32> {
            self.bed.state.sync.as_mut().unwrap().sent.clear();
            self.bed.activate(self.b, 1, x_ms);
            self.bed.settle();
            let sent = &self.bed.state.sync.as_ref().unwrap().sent;
            sent.iter().find_map(|r| match r {
                Request::Activate { xid, timestamp } if *xid == self.b => Some(*timestamp),
                _ => None,
            })
        }

        /// `a`'s program opens a window for the press of X time `x_ms` (its `_NET_WM_USER_TIME`): the user time the
        /// desktop is told for it.
        fn new_window(&mut self, x_ms: u32) -> Option<u32> {
            let c = &self.bed.client;
            let w = new_toplevel(c, self.bed.root);
            let prop = self.bed.atom(b"_NET_WM_USER_TIME");
            c.change_property32(PropMode::REPLACE, w, prop, AtomEnum::CARDINAL, &[x_ms])
                .unwrap();
            c.map_window(w).unwrap();
            self.bed.settle();
            let sent = &self.bed.state.sync.as_ref().unwrap().sent;
            sent.iter()
                .find_map(|r| match r {
                    Request::SetInitialState { xid, user_time, .. } if *xid == w => {
                        Some(*user_time)
                    }
                    _ => None,
                })
                .expect("the new window's initial state")
        }
    }

    fn new_toplevel(c: &RustConnection, root: Window) -> Window {
        let w = c.generate_id().unwrap();
        c.create_window(
            0,
            w,
            root,
            40,
            40,
            200,
            150,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap();
        w
    }

    /// The X times of the presses `c` got since the last look (it waits for one, 5 s at most).
    fn press_times(c: &RustConnection) -> Vec<u32> {
        let (mut got, end) = (Vec::new(), Instant::now() + Duration::from_secs(5));
        while got.is_empty() && Instant::now() < end {
            c.sync().unwrap();
            while let Some(ev) = c.poll_for_event().unwrap() {
                match ev {
                    Event::KeyPress(e) => got.push(e.time),
                    Event::ButtonPress(e) => got.push(e.time),
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        got
    }

    /// The X time of the press `a` just got.
    fn x_time(d: &Desk) -> u32 {
        *press_times(&d.watch)
            .last()
            .expect("the window got the press")
    }

    #[test]
    fn a_window_opened_after_a_launcher_has_the_time_of_the_key_that_opened_it() {
        for engine in ["xvfb", "xvnc", "xwayland"] {
            let Some(mut d) = Desk::on(engine) else {
                continue;
            };
            let c = d.key(KEY_N);
            let x = x_time(&d);
            assert_eq!(d.last(), (c, x), "{engine}: before the launcher");
            assert_eq!(d.new_window(x), Some(c), "{engine}: before the launcher");

            for round in 0..3 {
                d.grab(true);
                for key in [KEY_A, KEY_N, KEY_A, KEY_N, KEY_ENTER] {
                    d.key(key);
                }
                assert_eq!(
                    press_times(&d.launcher).len(),
                    5,
                    "{engine}: the launcher got the keys"
                );
                d.grab(false);

                // the same keys as the launcher got, then another one
                for key in [KEY_A, KEY_N, KEY_N] {
                    let c = d.key(key);
                    let x = x_time(&d);
                    assert_eq!(d.last(), (c, x), "{engine}: after launcher {round}");
                    assert_eq!(
                        d.new_window(x),
                        Some(c),
                        "{engine}: after launcher {round}: a window for this key is not older than it"
                    );
                }
                assert!(d.bed.state.pending_x.is_empty(), "{engine}: none waits");
            }
        }
    }

    #[test]
    fn a_key_typed_into_a_launcher_has_the_x_time_the_launcher_got() {
        // rofi starts a program with the time of the Return it got (_NET_STARTUP_ID, then _NET_ACTIVE_WINDOW): older
        // than the last input by the bridge's reckoning, it would be refused
        for engine in ["xvfb", "xvnc", "xwayland"] {
            let Some(mut d) = Desk::on(engine) else {
                continue;
            };
            d.key(KEY_A);
            x_time(&d);
            d.grab(true);
            for key in [KEY_A, KEY_N, KEY_ENTER] {
                let c = d.key(key);
                let x = *press_times(&d.launcher).last().expect("the launcher's key");
                assert_eq!(d.last(), (c, x), "{engine}");
            }
            d.grab(false);
        }
    }

    #[test]
    fn a_grab_that_ends_with_its_client_leaves_no_press_waiting() {
        let Some(mut d) = Desk::on("xvfb") else {
            return;
        };
        d.grab(true);
        for key in [KEY_A, KEY_N] {
            d.key(key);
        }
        d.launcher = d.bed.connect();
        d.launcher.sync().unwrap();
        let c = d.key(KEY_N);
        let x = x_time(&d);
        assert_eq!(d.last(), (c, x));
        assert_eq!(d.new_window(x), Some(c));
    }

    #[test]
    fn a_press_x_makes_no_raw_event_of_does_not_shift_the_later_ones() {
        let Some(mut d) = Desk::on("xvfb") else {
            return;
        };
        // a mouse button above XTest's ten goes as an event of its own, with its own time
        for _ in 0..3 {
            let c = d.button(BTN_BACK);
            let x = x_time(&d);
            assert_eq!(d.last(), (c, x), "the button's own time");
        }
        // a key without an X keycode never reaches X
        for _ in 0..3 {
            d.key(KEY_MICMUTE);
        }
        let c = d.button(BTN_LEFT);
        let x = x_time(&d);
        assert_eq!(d.last(), (c, x), "a click after them");
        let c = d.key(KEY_N);
        let x = x_time(&d);
        assert_eq!(d.last(), (c, x), "a key after them");
        assert_eq!(d.new_window(x), Some(c));
    }

    #[test]
    fn a_raw_press_pairs_only_with_the_press_it_is_of() {
        let Some(mut d) = Desk::on("xvfb") else {
            return;
        };
        let s = &mut d.bed.state;
        let (pointer, keyboard) = (s.devs.pointer, s.devs.keyboard);
        s.x_offset = None;
        s.input_time = 10_000;
        s.press_sent(pointer, 1);
        // a wheel's step, sent before the click and not noted: another button, no pair
        s.note_x_press(pointer, 5, 400);
        // a key with the click's number: another device
        s.note_x_press(keyboard, 1, 450);
        assert_eq!((s.x_offset, s.pending_x.len()), (None, 1));
        s.note_x_press(pointer, 1, 500);
        assert_eq!((s.x_offset, s.pending_x.len()), (Some(9_500), 0));
        // a press whose raw event never came goes with the next one's
        s.input_time = 11_000;
        s.press_sent(keyboard, 38);
        s.input_time = 12_000;
        s.press_sent(keyboard, 57);
        s.note_x_press(keyboard, 57, 2_000);
        assert_eq!((s.x_offset, s.pending_x.len()), (Some(10_000), 0));
        // and however many of them there are, only the latest wait
        for i in 0..100 {
            s.input_time = 20_000 + i;
            s.press_sent(keyboard, 38);
        }
        assert_eq!(s.pending_x.len(), super::MAX_WAITING);
    }

    #[test]
    fn a_window_for_an_older_key_stays_older_after_a_launcher() {
        // focus-stealing prevention: the program was started before the user typed on
        let Some(mut d) = Desk::on("xvfb") else {
            return;
        };
        d.grab(true);
        for key in [KEY_A, KEY_ENTER] {
            d.key(key);
        }
        d.grab(false);
        let c = d.key(KEY_ENTER);
        let x = x_time(&d);
        std::thread::sleep(Duration::from_millis(20));
        let later = d.key(KEY_A);
        let told = d.new_window(x).expect("a user time");
        // (the X server saw the two keys 20 ms apart or more)
        assert!(
            told + 20 <= later,
            "the window of the key of {c} is told as {told}, the last key is {later}"
        );
        // and another program's request with the older key's time is refused
        assert_eq!(d.ask(x), None);
    }

    #[test]
    fn another_programs_request_for_the_last_key_is_granted_after_a_launcher() {
        // a file given to a running editor from a terminal: its window comes to the front
        let Some(mut d) = Desk::on("xvfb") else {
            return;
        };
        for round in 0..2 {
            let c = d.key(KEY_ENTER);
            let x = x_time(&d);
            assert_eq!(d.ask(x), Some(c), "round {round}");
            d.grab(true);
            for key in [KEY_A, KEY_N, KEY_ENTER] {
                d.key(key);
            }
            d.grab(false);
        }
    }
}
