use std::sync::{Arc, Mutex};

use crate::bridge::capture::Framebuffer;
use crate::bridge::clipboard::{Clipboard, Sel};
use crate::bridge::cursor::CursorState;
use crate::bridge::damage::DamageSink;
use crate::bridge::dynres::DynRes;
use crate::bridge::event::EventSink;
use crate::bridge::input::Input;
use crate::bridge::keymap::KeyTable;
use crate::bridge::x11::atom::{Atoms, XA_PRIMARY};
use crate::bridge::x11::randr::Screen;
use crate::config::Config;
use crate::util::Geometry;

/// Shared, connection-independent server state.
pub(crate) struct Server {
    pub config: Config,
    /// Interned atoms, shared by every connection as X shares them.
    pub atoms: Mutex<Atoms>,
    pub screen: Mutex<Screen>,
    pub input: Arc<Input>,
    pub events: EventSink,
    pub clipboard: Clipboard,
    pub framebuffer: Arc<Framebuffer>,
    pub damage: DamageSink,
    pub cursor: CursorState,
    /// Resolution changes an X client asked for, for the Wayland thread to carry
    /// to the compositor (`-dynres`).
    pub dynres: DynRes,
    /// X keysym and modifier tables built from the compositor keymap (`None`
    /// until received). Set with the two below by [`set_keymap`](Self::set_keymap).
    pub keymap: Mutex<Option<KeyTable>>,
    /// The compositor keymap itself (xkb text), and a counter bumped on each
    /// change, for consumers that need the source (the Xvfb engine uploads it).
    pub keymap_text: Mutex<Option<Arc<str>>>,
    pub keymap_gen: std::sync::atomic::AtomicU64,
    /// Which of the keymap's layouts (xkb groups, from 0) the compositor has
    /// active; the X keyboard is that one alone. Changes bump `keymap_gen`.
    pub keymap_group: std::sync::atomic::AtomicU32,
    /// Called after each bump of `keymap_gen` (the stock engines' agent, which
    /// uploads the keymap, is woken at once instead of at its next round).
    pub keymap_notify: Notify,
    /// The layout the desktop has active, as the `-showwindows` reverse thread
    /// hears it (for the backend, see [`DesktopGroup`]).
    #[cfg_attr(not(any(feature = "gnome", feature = "xvfb")), allow(dead_code))]
    pub desktop_group: DesktopGroup,
    /// The desktop's Xwayland, when the stock engine's clipboard is relayed
    /// with it (`-clipboard xwayland`) instead of going through the backend's
    /// session clipboard. Decided before anything starts, so a session never
    /// enables the other.
    #[cfg_attr(not(feature = "gnome"), allow(dead_code))] // only the gnome backend reads it
    pub xwayland_clip: Option<crate::uidisplay::UiDisplay>,
    /// Whether an X client turning keyboard auto-repeat off has been logged:
    /// once per bridge, it is a fact about the desktop, not about the client.
    pub auto_repeat_noted: std::sync::atomic::AtomicBool,
}

/// A function a consumer on another thread installs to be woken (an eventfd
/// write), replacing any; nothing while none is installed.
#[derive(Default)]
pub struct Notify(Mutex<Option<Box<dyn Fn() + Send>>>);

impl Notify {
    #[allow(dead_code)] // the stock engines' agent installs one
    pub fn set(&self, f: Box<dyn Fn() + Send>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(f);
    }

    /// Removes the function (its consumer is gone); no call of it is in
    /// progress once this returns.
    #[allow(dead_code)]
    pub fn clear(&self) {
        let f = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(f);
    }

    pub fn call(&self) {
        if let Some(f) = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            f();
        }
    }
}

/// The layout (xkb group) the desktop has active, as the `-showwindows` reverse
/// thread last heard it: mutter tells it in `wl_keyboard.modifiers` while a
/// shown window has the keyboard, and when one gets it. A fact of the same
/// kind as the one a remote-desktop session's keyboard reports, which the GNOME
/// backend takes the same way (`take`, woken by `notify`), so the X keyboard
/// follows GNOME's input-source switches also while no session runs. Unread by
/// other backends.
#[derive(Default)]
pub struct DesktopGroup {
    latest: Mutex<Option<u32>>,
    pub notify: Notify,
}

impl DesktopGroup {
    /// The desktop's layout is `group` (from 0) now.
    #[allow(dead_code)] // the reverse thread reports (xvfb feature)
    pub fn report(&self, group: u32) {
        *self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(group);
        self.notify.call();
    }

    /// The layout reported since the last call, if any.
    #[allow(dead_code)] // the gnome backend reads it
    pub fn take(&self) -> Option<u32> {
        self.latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl Server {
    /// The server for `config`, its screen and input at the configured
    /// geometry, before any connection or backend.
    pub fn new(
        config: Config,
        input: Arc<Input>,
        xwayland_clip: Option<crate::uidisplay::UiDisplay>,
    ) -> Server {
        let geom = config.geometry.unwrap_or_default();
        let atoms = Atoms::new(config.xkb());
        Server {
            config,
            atoms: Mutex::new(atoms),
            screen: Mutex::new(Screen::new(geom.width, geom.height)),
            input,
            events: EventSink::default(),
            clipboard: Clipboard::default(),
            framebuffer: Arc::new(Framebuffer::default()),
            damage: DamageSink::default(),
            cursor: CursorState::default(),
            dynres: DynRes::default(),
            keymap: Mutex::new(None),
            keymap_text: Mutex::new(None),
            keymap_gen: std::sync::atomic::AtomicU64::new(0),
            keymap_group: std::sync::atomic::AtomicU32::new(0),
            keymap_notify: Notify::default(),
            desktop_group: DesktopGroup::default(),
            xwayland_clip,
            auto_repeat_noted: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Records the X keyboard a backend made of the compositor keymap: `table`,
    /// the X tables built from it (`None`: none could be built, the previous
    /// stay), `text`, the keymap itself when it is new, and `group`, the layout
    /// of it that is active (`None`: the backend does not tell layouts apart).
    /// If the text or the layout changed, bumps `keymap_gen` and wakes the
    /// agent.
    ///
    /// The table goes first: the agent, woken here (or at its next round),
    /// uploads the text's active layout and then names it in
    /// `_XKB_RULES_NAMES` from the table, which must be that same layout's.
    pub fn set_keymap(&self, table: Option<KeyTable>, text: Option<&str>, group: Option<u32>) {
        use std::sync::atomic::Ordering;
        if let Some(t) = table {
            *self.keymap.lock().unwrap() = Some(t);
        }
        let mut changed = false;
        if let Some(text) = text {
            *self.keymap_text.lock().unwrap() = Some(Arc::from(text));
            changed = true;
        }
        if let Some(g) = group {
            changed |= self.keymap_group.swap(g, Ordering::AcqRel) != g;
        }
        if changed {
            self.keymap_gen.fetch_add(1, Ordering::Release);
            self.keymap_notify.call();
        }
    }

    /// The atom naming a bridged selection. Every connection sees the same
    /// number for it, so it is also the one to put in an event.
    pub fn selection_atom(&self, sel: Sel) -> u32 {
        match sel {
            Sel::Primary => XA_PRIMARY,
            // interning is idempotent: whoever asks first fixes the number
            Sel::Clipboard => self.atoms.lock().unwrap().intern(b"CLIPBOARD", false),
        }
    }

    pub fn geometry(&self) -> Geometry {
        let s = self.screen.lock().unwrap();
        Geometry {
            width: s.width,
            height: s.height,
        }
    }

    /// Pushes the screen model out to everything derived from it (the
    /// framebuffer size, and the input geometry and output layout), and with
    /// `notify`, tells the X clients that asked. Call after any change to
    /// `screen`, whether the compositor's outputs moved or an X client
    /// reconfigured a CRTC. Returns the resulting screen size.
    pub fn sync_screen(&self, notify: bool) -> Geometry {
        let (geom, timestamp, config_timestamp, rects) = {
            let s = self.screen.lock().unwrap();
            (
                Geometry {
                    width: s.width,
                    height: s.height,
                },
                s.timestamp,
                s.config_timestamp,
                s.layout_rects(),
            )
        };
        self.framebuffer
            .ensure(u32::from(geom.width), u32::from(geom.height));
        self.input.set_layout(rects);
        self.input.set_geometry(geom.width, geom.height);
        if notify {
            self.events
                .screen_changed(geom.width, geom.height, timestamp, config_timestamp);
        }
        geom
    }
}

#[cfg(test)]
impl Server {
    /// The server `main` builds for these command-line options (none: the
    /// built-in engine), through [`Server::new`], with its own input and no
    /// desktop Xwayland (the gnome backend's tests make one): for tests that
    /// drive a [`Connection`](crate::bridge::x11::conn::Connection) or a
    /// backend.
    pub fn for_test(args: &[&str]) -> Arc<Self> {
        let argv: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        let (config, _) = Config::parse_args("xwlbridge", &argv).expect("test options");
        let geom = config.geometry.unwrap_or_default();
        let input = Arc::new(Input::new(geom.width, geom.height, config.input_policy()));
        Arc::new(Server::new(config, input, None))
    }
}

#[cfg(test)]
mod notify_tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn counter() -> (Arc<AtomicU32>, Box<dyn Fn() + Send>) {
        let n = Arc::new(AtomicU32::new(0));
        let m = n.clone();
        (
            n,
            Box::new(move || {
                m.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    #[test]
    fn a_layout_the_reverse_thread_heard_wakes_the_backend_and_is_taken_once() {
        let g = DesktopGroup::default();
        // no backend listening: kept, nothing called
        g.report(1);
        assert_eq!(g.take(), Some(1));
        assert_eq!(g.take(), None);
        let (n, f) = counter();
        g.notify.set(f);
        g.report(0);
        g.report(1);
        assert_eq!(n.load(Ordering::SeqCst), 2);
        // the latest counts
        assert_eq!(g.take(), Some(1));
        assert_eq!(g.take(), None);
        g.notify.clear();
        g.report(0);
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_keymap_or_layout_change_wakes_the_agent() {
        let server = Server::for_test(&[]);
        let (n, f) = counter();
        server.keymap_notify.set(f);
        let gen0 = server.keymap_gen.load(Ordering::Acquire);
        server.set_keymap(None, Some("xkb_keymap {};"), None);
        assert_eq!(n.load(Ordering::SeqCst), 1);
        server.set_keymap(None, None, Some(1));
        assert_eq!(n.load(Ordering::SeqCst), 2);
        // the same layout again is no change: no upload to wake for
        server.set_keymap(None, None, Some(1));
        assert_eq!(n.load(Ordering::SeqCst), 2);
        // a new keymap and its layout at once: one change
        server.set_keymap(None, Some("xkb_keymap { };"), Some(0));
        assert_eq!(n.load(Ordering::SeqCst), 3);
        assert_eq!(server.keymap_gen.load(Ordering::Acquire), gen0 + 3);
        server.keymap_notify.clear();
        server.set_keymap(None, None, Some(1));
        assert_eq!(n.load(Ordering::SeqCst), 3);
    }

    /// The agent, woken by a new keymap or layout, uploads the text's active layout and names it in
    /// `_XKB_RULES_NAMES` from the table: by then the table is that layout's (it named the previous one when the
    /// table was stored after the wake).
    #[test]
    fn the_agent_woken_for_a_layout_finds_that_layouts_table() {
        use crate::bridge::keymap::build_layout;
        const US_DE: &str = include_str!("testdata/xkbcommon113_us_de.xkb");
        let server = Server::for_test(&[]);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (log, weak) = (seen.clone(), Arc::downgrade(&server));
        // what the agent reads when it wakes: the text and layout it uploads, the table it names
        server.keymap_notify.set(Box::new(move || {
            let server = weak.upgrade().unwrap();
            let rules = server.keymap.lock().unwrap().as_ref().map(|t| {
                let r = t.xkb.rules.as_ref().unwrap();
                r.layout.clone()
            });
            let text = server.keymap_text.lock().unwrap().is_some();
            let group = server.keymap_group.load(Ordering::Acquire);
            log.lock().unwrap().push((text, group, rules));
        }));
        // a new keymap ([us, de], us active), then switches to de and back
        server.set_keymap(build_layout(US_DE, 0), Some(US_DE), Some(0));
        server.set_keymap(build_layout(US_DE, 1), None, Some(1));
        server.set_keymap(build_layout(US_DE, 0), None, Some(0));
        let us = (true, 0, Some("us".to_string()));
        let de = (true, 1, Some("de".to_string()));
        assert_eq!(*seen.lock().unwrap(), [us.clone(), de, us]);
        server.keymap_notify.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::Server;
    use crate::util::Geometry;

    #[test]
    fn a_new_server_has_no_keymap_yet_and_has_noted_nothing() {
        let s = Server::for_test(&[]);
        assert!(s.keymap.lock().unwrap().is_none());
        assert!(s.keymap_text.lock().unwrap().is_none());
        assert_eq!(s.keymap_gen.load(Ordering::Acquire), 0);
        assert_eq!(s.keymap_group.load(Ordering::Acquire), 0);
        // the once-per-bridge auto-repeat line is still to come
        assert!(!s.auto_repeat_noted.load(Ordering::Acquire));
        assert!(s.xwayland_clip.is_none());
        // and no layout heard from the reverse thread
        assert_eq!(s.desktop_group.take(), None);
    }

    #[test]
    fn the_test_server_is_the_one_main_builds_for_its_options() {
        let s = Server::for_test(&["-geometry", "800x600"]);
        let want = Geometry {
            width: 800,
            height: 600,
        };
        assert_eq!(s.geometry(), want);
        assert_eq!(s.config.geometry, Some(want));
        // a keymap text bumps the generation, as the backends rely on
        s.set_keymap(None, Some("xkb_keymap {};"), None);
        assert_eq!(s.keymap_gen.load(Ordering::Acquire), 1);
        assert_eq!(
            s.keymap_text.lock().unwrap().as_deref(),
            Some("xkb_keymap {};")
        );
    }
}
