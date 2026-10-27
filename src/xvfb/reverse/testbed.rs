//! Tests of the reverse thread's wiring: a [`State`] made by `new_state` on a real X server (`TestXvfb`, skipped
//! where there is none) and a Wayland connection whose other end is a fake mutter ([`FakeMutter`]). The fake keeps
//! the books mutter keeps on what a client's surfaces may do, and answers as mutter does where `surfaces`' rules
//! and the window state are concerned:
//! - its Xwayland's surface association: a `wl_surface` created with a number GNOME's Xwayland waits on has the
//!   Xwayland role, so a role request on it is the protocol error "already has a different role";
//! - a popup's parent destroyed while the popup is up is "destroyed popup not top most popup";
//! - each `set_maximized`/`set_fullscreen` asked before a toplevel's first commit is answered by a configure of its
//!   own at that commit, and one asked later by a configure when it changes the state (mutter answers none for a
//!   request that changes nothing).
//!
//! Every error mutter would send ends the one connection every shown window is on; the fake only records it. The
//! tests drive the real paths: the registry, `consider` from a MapNotify, `x_event`, `hide`, `client_message`, the
//! configure handlers and `after_dispatch`, as the reverse thread's loop does ([`Bed::turn`]).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use wayland_client::{Connection as WlConnection, EventQueue, QueueHandle};
use x11rb::connection::Connection as _;
use x11rb::protocol::xinput::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{Pinger, Role, State, create_master, new_state, surfaces};

/// What kind of object a number is, as far as the fake needs to know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Registry,
    Compositor,
    Subcompositor,
    WmBase,
    Surface,
    Region,
    Positioner,
    XdgSurface,
    Toplevel,
    Popup,
    /// Bound or made, and nothing the fake looks at (wl_shm, wl_subsurface, ...).
    Other,
}

/// A toplevel's state as the fake mutter keeps it.
#[derive(Debug, Default)]
struct Top {
    xdg: u32,
    surface: u32,
    committed: bool,
    max: bool,
    full: bool,
    /// The state requests asked before the first commit (their opcodes), answered at it.
    pending: Vec<u16>,
}

/// The fake mutter's books.
#[derive(Debug, Default)]
pub(super) struct Books {
    /// Every `wl_surface`'s number, in the order they were made.
    pub surfaces: Vec<u32>,
    /// The protocol errors mutter would have sent (each one ends the connection).
    pub errors: Vec<String>,
    /// The numbers GNOME's Xwayland waits on (mutter's scheduled surface associations).
    pub waiting: HashSet<u32>,
    /// Surfaces of ours that got the Xwayland role that way.
    pub taken: HashSet<u32>,
    /// How many `xdg_surface.get_popup` came.
    pub popups_made: u32,
    objects: HashMap<u32, Kind>,
    /// Each xdg_surface's wl_surface.
    xdg_surface_of: HashMap<u32, u32>,
    /// Each live popup's xdg_surface, and its parent's.
    popup_parent: HashMap<u32, u32>,
    /// Each role object's (xdg_toplevel, xdg_popup) xdg_surface.
    role_xdg: HashMap<u32, u32>,
    toplevels: HashMap<u32, Top>,
    serial: u32,
}

/// The globals the fake announces: (name, interface, version, kind).
const GLOBALS: [(u32, &str, u32, Kind); 5] = [
    (1, "wl_compositor", 6, Kind::Compositor),
    (2, "wl_subcompositor", 1, Kind::Subcompositor),
    (3, "wl_shm", 1, Kind::Other),
    (4, "xdg_wm_base", 6, Kind::WmBase),
    // mutter's: the bridge does not bind it, it only says that this is mutter
    (5, "gtk_shell1", 6, Kind::Other),
];

/// A Wayland message: object, opcode, arguments.
fn message(object: u32, opcode: u16, args: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(8 + args.len());
    m.extend_from_slice(&object.to_ne_bytes());
    m.extend_from_slice(&((((8 + args.len()) as u32) << 16) | u32::from(opcode)).to_ne_bytes());
    m.extend_from_slice(args);
    m
}

/// A string argument: its length with the NUL, the bytes, padded to 4.
fn string(s: &str) -> Vec<u8> {
    let mut a = ((s.len() + 1) as u32).to_ne_bytes().to_vec();
    a.extend_from_slice(s.as_bytes());
    a.push(0);
    while !a.len().is_multiple_of(4) {
        a.push(0);
    }
    a
}

impl Books {
    /// The live popups whose parent is the xdg_surface `xdg`.
    fn has_popups(&self, xdg: u32) -> bool {
        self.popup_parent.values().any(|p| *p == xdg)
    }

    /// `object` is destroyed: mutter frees its number (`wl_display.delete_id`).
    fn destroyed(&mut self, object: u32, out: &mut Vec<u8>) {
        self.objects.remove(&object);
        out.extend(message(1, 1, &object.to_ne_bytes()));
    }

    /// A popup's parent going while the popup is up (mutter's `on_parent_surface_unmapped`).
    fn parent_goes(&mut self, xdg: u32, what: &str) {
        if self.has_popups(xdg) {
            self.errors.push(format!(
                "xdg_wm_base: destroyed popup not top most popup ({what} of xdg_surface@{xdg} went with a popup on it)"
            ));
        }
    }

    /// The configure mutter sends toplevel `id` for its state now.
    fn configure(&mut self, id: u32, out: &mut Vec<u8>) {
        let t = &self.toplevels[&id];
        let (w, h) = if t.full {
            (1280i32, 720i32)
        } else if t.max {
            (1280, 688)
        } else {
            (0, 0)
        };
        let mut states = Vec::new();
        if t.max {
            states.push(1u32);
        }
        if t.full {
            states.push(2u32);
        }
        let mut args = w.to_ne_bytes().to_vec();
        args.extend_from_slice(&h.to_ne_bytes());
        args.extend_from_slice(&((states.len() * 4) as u32).to_ne_bytes());
        for s in states {
            args.extend_from_slice(&s.to_ne_bytes());
        }
        let xdg = t.xdg;
        out.extend(message(id, 0, &args));
        self.serial += 1;
        out.extend(message(xdg, 0, &self.serial.to_ne_bytes()));
    }

    /// Applies a state request (xdg_toplevel opcode) to `t`; whether it changed the state.
    fn apply(t: &mut Top, opcode: u16) -> bool {
        let (field, on) = match opcode {
            9 => (&mut t.max, true),
            10 => (&mut t.max, false),
            11 => (&mut t.full, true),
            _ => (&mut t.full, false),
        };
        std::mem::replace(field, on) != on
    }

    /// Handles the complete messages at the start of `data`; returns how many bytes it used and what to send.
    fn handle(&mut self, data: &[u8], mutter: bool) -> (usize, Vec<u8>) {
        let word = |at: usize| u32::from_ne_bytes(data[at..at + 4].try_into().unwrap());
        let mut out = Vec::new();
        let mut at = 0;
        while at + 8 <= data.len() {
            let (id, w) = (word(at), word(at + 4));
            let (size, opcode) = ((w >> 16) as usize, (w & 0xffff) as u16);
            if size < 8 || at + size > data.len() {
                break;
            }
            let arg = |i: usize| word(at + 8 + 4 * i);
            match (id, self.objects.get(&id).copied(), opcode) {
                // wl_display.sync, get_registry
                (1, _, 0) => {
                    self.serial += 1;
                    out.extend(message(arg(0), 0, &self.serial.to_ne_bytes()));
                    out.extend(message(1, 1, &arg(0).to_ne_bytes()));
                }
                (1, _, 1) => {
                    let registry = arg(0);
                    self.objects.insert(registry, Kind::Registry);
                    for (name, interface, version, _) in GLOBALS {
                        if interface == "gtk_shell1" && !mutter {
                            continue;
                        }
                        let mut a = name.to_ne_bytes().to_vec();
                        a.extend(string(interface));
                        a.extend_from_slice(&version.to_ne_bytes());
                        out.extend(message(registry, 0, &a));
                    }
                }
                // wl_registry.bind(name, interface, version, new_id)
                (_, Some(Kind::Registry), 0) => {
                    let name = arg(0);
                    let len = arg(1) as usize;
                    let new = word(at + 8 + 4 + len.div_ceil(4) * 4 + 4 + 4);
                    let kind = GLOBALS
                        .iter()
                        .find(|g| g.0 == name)
                        .map_or(Kind::Other, |g| g.3);
                    self.objects.insert(new, kind);
                }
                (_, Some(Kind::Compositor), 0) => {
                    let new = arg(0);
                    self.objects.insert(new, Kind::Surface);
                    self.surfaces.push(new);
                    if self.waiting.remove(&new) {
                        self.taken.insert(new);
                    }
                }
                (_, Some(Kind::Compositor), 1) => {
                    self.objects.insert(arg(0), Kind::Region);
                }
                // wl_subcompositor.get_subsurface(new_id, surface, parent)
                (_, Some(Kind::Subcompositor), 1) => {
                    if self.taken.contains(&arg(1)) {
                        self.errors.push(format!(
                            "wl_surface@{} already has a different role",
                            arg(1)
                        ));
                    }
                    self.objects.insert(arg(0), Kind::Other);
                }
                (_, Some(Kind::WmBase), 1) => {
                    self.objects.insert(arg(0), Kind::Positioner);
                }
                // xdg_wm_base.get_xdg_surface(new_id, surface)
                (_, Some(Kind::WmBase), 2) => {
                    if self.taken.contains(&arg(1)) {
                        self.errors.push(format!(
                            "wl_surface@{} already has a different role",
                            arg(1)
                        ));
                    }
                    self.objects.insert(arg(0), Kind::XdgSurface);
                    self.xdg_surface_of.insert(arg(0), arg(1));
                }
                (_, Some(Kind::XdgSurface), 0) => {
                    self.parent_goes(id, "the xdg_surface");
                    self.xdg_surface_of.remove(&id);
                    self.destroyed(id, &mut out);
                }
                (_, Some(Kind::XdgSurface), 1) => {
                    let new = arg(0);
                    self.objects.insert(new, Kind::Toplevel);
                    self.role_xdg.insert(new, id);
                    let surface = self.xdg_surface_of.get(&id).copied().unwrap_or(0);
                    self.toplevels.insert(
                        new,
                        Top {
                            xdg: id,
                            surface,
                            ..Top::default()
                        },
                    );
                }
                // xdg_surface.get_popup(new_id, parent, positioner)
                (_, Some(Kind::XdgSurface), 2) => {
                    let (new, parent) = (arg(0), arg(1));
                    if parent != 0 && self.objects.get(&parent) != Some(&Kind::XdgSurface) {
                        self.errors.push(format!(
                            "xdg_wm_base: Invalid popup parent window (xdg_surface@{parent})"
                        ));
                    }
                    self.objects.insert(new, Kind::Popup);
                    self.role_xdg.insert(new, id);
                    self.popup_parent.insert(id, parent);
                    self.popups_made += 1;
                }
                (_, Some(Kind::Toplevel), 0) => {
                    let xdg = self.role_xdg.remove(&id).unwrap_or(0);
                    self.parent_goes(xdg, "the xdg_toplevel");
                    self.toplevels.remove(&id);
                    self.destroyed(id, &mut out);
                }
                (_, Some(Kind::Toplevel), op @ 9..=12) => {
                    let t = self.toplevels.get_mut(&id).expect("a toplevel");
                    if !t.committed {
                        t.pending.push(op);
                    } else if Self::apply(t, op) {
                        self.configure(id, &mut out);
                    }
                }
                (_, Some(Kind::Popup), 0) => {
                    let xdg = self.role_xdg.remove(&id).unwrap_or(0);
                    self.parent_goes(xdg, "the xdg_popup");
                    self.popup_parent.remove(&xdg);
                    self.destroyed(id, &mut out);
                }
                (_, Some(Kind::Surface), 0) => {
                    let xdg = self
                        .xdg_surface_of
                        .iter()
                        .find(|(_, s)| **s == id)
                        .map(|(x, _)| *x);
                    if let Some(xdg) = xdg {
                        self.parent_goes(xdg, "the wl_surface");
                    }
                    self.destroyed(id, &mut out);
                }
                // wl_surface.commit: a toplevel's first commit is answered
                (_, Some(Kind::Surface), 6) => {
                    let first = self
                        .toplevels
                        .iter()
                        .find(|(_, t)| t.surface == id && !t.committed)
                        .map(|(i, _)| *i);
                    if let Some(top) = first {
                        let t = self.toplevels.get_mut(&top).unwrap();
                        t.committed = true;
                        let pending = std::mem::take(&mut t.pending);
                        if pending.is_empty() {
                            self.configure(top, &mut out);
                        }
                        for op in pending {
                            Self::apply(self.toplevels.get_mut(&top).unwrap(), op);
                            self.configure(top, &mut out);
                        }
                    }
                }
                (_, Some(Kind::Region | Kind::Positioner), 0) => self.destroyed(id, &mut out),
                _ => {}
            }
            at += size;
        }
        (at, out)
    }
}

/// The compositor end of a Wayland connection, on a thread of its own, acting as mutter as far as [`Books`] goes.
pub(super) struct FakeMutter {
    books: Arc<Mutex<Books>>,
    sock: UnixStream,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeMutter {
    /// A fake mutter (`mutter`: it announces `gtk_shell1`) whose Xwayland waits on the numbers `waiting`, and the
    /// client end of its connection.
    pub(super) fn start(
        mutter: bool,
        waiting: impl IntoIterator<Item = u32>,
    ) -> (FakeMutter, UnixStream) {
        let (client, server) = UnixStream::pair().unwrap();
        let books = Arc::new(Mutex::new(Books {
            waiting: waiting.into_iter().collect(),
            ..Books::default()
        }));
        let (b, mut sock) = (books.clone(), server.try_clone().unwrap());
        let thread = std::thread::spawn(move || {
            let mut pending = Vec::new();
            let mut buf = vec![0u8; 1 << 16];
            loop {
                let n = match sock.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                pending.extend_from_slice(&buf[..n]);
                let (used, out) = b.lock().unwrap().handle(&pending, mutter);
                pending.drain(..used);
                if !out.is_empty() && sock.write_all(&out).is_err() {
                    return;
                }
            }
        });
        (
            FakeMutter {
                books,
                sock: server,
                thread: Some(thread),
            },
            client,
        )
    }

    pub(super) fn books(&self) -> MutexGuard<'_, Books> {
        self.books.lock().unwrap()
    }
}

impl Drop for FakeMutter {
    fn drop(&mut self) {
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A reverse thread's state on a real X server and a fake mutter, and an X client whose windows it shows.
pub(super) struct Bed {
    pub state: State,
    pub queue: EventQueue<State>,
    pub qh: QueueHandle<State>,
    _pings: EventQueue<Pinger>,
    pub wl: WlConnection,
    pub mutter: FakeMutter,
    /// The client whose windows are shown.
    pub client: RustConnection,
    pub root: Window,
    _xvfb: crate::xvfb::tests::TestXvfb,
}

impl Bed {
    /// `mutter`: the fake announces `gtk_shell1`; GNOME's Xwayland waits on the numbers `waiting`. None where
    /// there is no Xvfb.
    pub(super) fn new(mutter: bool, waiting: impl IntoIterator<Item = u32>) -> Option<Bed> {
        let xvfb = crate::xvfb::tests::TestXvfb::start()?;
        let x = xvfb.connect();
        x.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        let devs = create_master(&x).expect("the reverse master");
        let (fake, sock) = FakeMutter::start(mutter, waiting);
        let wl = WlConnection::from_socket(sock).unwrap();
        let mut queue = wl.new_event_queue::<State>();
        let qh = queue.handle();
        // (nobody reads the ping queue: the fake sends no ping)
        let pings = wl.new_event_queue::<Pinger>();
        wl.display().get_registry(&qh, ());
        let display = xvfb.display.trim_start_matches(':').parse().unwrap();
        let mut state = new_state(
            x,
            0,
            qh.clone(),
            pings.handle(),
            wl.display(),
            display,
            devs,
            PathBuf::from("/nonexistent/Xauthority"),
            false,
            None,
            false,
            Box::new(|_| {}),
        )
        .expect("the reverse thread's state");
        queue.roundtrip(&mut state).unwrap();
        queue.roundtrip(&mut state).unwrap();
        let client = xvfb.connect();
        let root = client.setup().roots[0].root;
        Some(Bed {
            state,
            queue,
            qh,
            _pings: pings,
            wl,
            mutter: fake,
            client,
            root,
            _xvfb: xvfb,
        })
    }

    /// One pass of the reverse thread's loop (`run`): the X events, the compositor's, and what they leave to do.
    pub(super) fn turn(&mut self) {
        while let Some((ev, seq)) = self.state.x.poll_for_event_with_sequence().unwrap() {
            self.state.x_event(ev, seq, &self.qh);
        }
        self.queue.dispatch_pending(&mut self.state).unwrap();
        self.state.after_dispatch(&self.qh);
        while let Some((ev, seq)) = self.state.x.poll_for_event_with_sequence().unwrap() {
            self.state.x_event(ev, seq, &self.qh);
        }
        self.state.first_frames_sized();
        self.state.x.flush().unwrap();
        self.wl.flush().unwrap();
    }

    /// Until the client's requests are done, the bridge has worked their events, and the fake mutter has handled
    /// what the bridge sent and the bridge has worked its answers.
    pub(super) fn settle(&mut self) {
        self.client.sync().unwrap();
        // the bridge's own events: its X connection has read them once it waited for a reply
        self.state.x.sync().unwrap();
        for _ in 0..3 {
            self.turn();
            self.queue.roundtrip(&mut self.state).unwrap();
        }
        self.turn();
    }

    /// A window of the client at `x`,`y` (outer size `w`x`h`), mapped; override-redirect if `or`; with the
    /// `_NET_WM_STATE` atoms `state` before the map.
    pub(super) fn window(
        &self,
        (x, y, w, h): (i16, i16, u16, u16),
        or: bool,
        state: &[u32],
    ) -> Window {
        let c = &self.client;
        let id = c.generate_id().unwrap();
        c.create_window(
            0,
            id,
            self.root,
            x,
            y,
            w,
            h,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(u32::from(or)),
        )
        .unwrap();
        if !state.is_empty() {
            let net_wm_state = self.atom(b"_NET_WM_STATE");
            c.change_property32(
                PropMode::REPLACE,
                id,
                net_wm_state,
                x11rb::protocol::xproto::AtomEnum::ATOM,
                state,
            )
            .unwrap();
        }
        c.map_window(id).unwrap();
        id
    }

    pub(super) fn atom(&self, name: &[u8]) -> u32 {
        self.client
            .intern_atom(false, name)
            .unwrap()
            .reply()
            .unwrap()
            .atom
    }

    /// The client's `_NET_WM_STATE` request for `w` (EWMH: to the root), as GTK and Qt send it.
    pub(super) fn ask_state(&self, w: Window, action: u32, first: u32, second: u32) {
        let ev = ClientMessageEvent::new(
            32,
            w,
            self.atom(b"_NET_WM_STATE"),
            [action, first, second, 1, 0],
        );
        self.client
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .unwrap();
    }

    /// The window has painted its first frame (a popup's parent must have one).
    pub(super) fn painted(&mut self, w: Window) {
        self.state.windows.get_mut(&w).expect("shown").frames = 1;
    }

    /// The window `w` is shown on: its popup parent, or None for a toplevel; panics if it is not shown.
    pub(super) fn parent_of(&self, w: Window) -> Option<Window> {
        match &self.state.windows.get(&w).expect("shown").role {
            Role::Popup { parent, .. } => Some(*parent),
            _ => None,
        }
    }

    /// Whether every shown popup touches its parent where its positioner put it (mutter keeps no other).
    pub(super) fn popups_touch_their_parents(&self) -> bool {
        let s = &self.state;
        s.popups.iter().all(|p| {
            let shown = &s.windows[p];
            let Role::Popup { parent, at, .. } = shown.role else {
                return true;
            };
            let (lw, lh) = s.logical_size(i32::from(shown.width), i32::from(shown.height));
            surfaces::popup_touches_parent(
                (at.0, at.1, lw, lh),
                s.surface_logical(&s.windows[&parent]),
            )
        })
    }

    /// Resizes the client's window `w`.
    pub(super) fn resize(&self, w: Window, width: u32, height: u32) {
        self.client
            .configure_window(w, &ConfigureWindowAux::new().width(width).height(height))
            .unwrap();
    }
}

mod tests {
    use super::*;
    use surfaces::SURFACE_ID_FLOOR;

    macro_rules! bed {
        ($mutter:expr, $waiting:expr) => {
            match Bed::new($mutter, $waiting) {
                Some(b) => b,
                None => {
                    eprintln!("skipped: no Xvfb here");
                    return;
                }
            }
        };
    }

    #[test]
    fn mutters_globals_put_every_surface_of_a_shown_window_above_the_floor() {
        // GNOME's Xwayland waits on every number below the floor: the registry's gtk_shell1 is all that tells the
        // bridge to keep its surfaces above them
        let mut bed = bed!(true, 1..SURFACE_ID_FLOOR);
        assert_eq!(bed.state.surfaces.floor(), SURFACE_ID_FLOOR);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        assert!(matches!(bed.state.windows[&w].role, Role::Toplevel(_)));
        let books = bed.mutter.books();
        assert!(!books.surfaces.is_empty());
        assert!(
            books.surfaces.iter().all(|n| *n >= SURFACE_ID_FLOOR),
            "{:?}",
            books.surfaces
        );
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn without_mutters_globals_there_is_no_floor_and_the_fake_shows_why_it_is_needed() {
        // the same window on a compositor that is not mutter: numbered from the bottom; were this mutter with its
        // Xwayland waiting on those numbers, the window would end the connection (the fake can fail)
        let mut bed = bed!(false, 1..64);
        assert_eq!(bed.state.surfaces.floor(), 0);
        let _w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let books = bed.mutter.books();
        assert!(
            books.surfaces.iter().all(|n| *n < 64),
            "{:?}",
            books.surfaces
        );
        assert_eq!(books.errors.len(), 1, "{:?}", books.errors);
        assert!(books.errors[0].ends_with("already has a different role"));
    }

    #[test]
    fn an_override_redirect_window_is_shown_only_on_a_window_of_its_client_it_touches() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.painted(w);
        // apart from its client's only window (both on the screen): mutter would dismiss it at its first commit
        let far = bed.window((400, 300, 100, 60), true, &[]);
        bed.settle();
        assert!(
            !bed.state.windows.contains_key(&far),
            "a popup touching no window"
        );
        assert_eq!(bed.mutter.books().popups_made, 0);
        // over its right edge: a popup of it
        let near = bed.window((200, 60, 100, 60), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(near), Some(w));
        assert!(bed.popups_touch_their_parents());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_window_with_a_menu_and_a_submenu_goes_before_they_come_back() {
        let mut bed = bed!(true, []);
        // two windows of one client in the same place, and a menu on the first with a submenu on the menu
        let w = bed.window((20, 20, 300, 200), false, &[]);
        let w2 = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        bed.painted(w);
        bed.painted(w2);
        let menu = bed.window((100, 60, 100, 80), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(w));
        bed.painted(menu);
        let sub = bed.window((190, 80, 100, 80), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(sub), Some(menu));
        // the first window goes: the menus go first, and come back only once it is gone (shown again while it
        // was still up, the submenu would be put on it, and its destruction would leave a popup under it)
        bed.client.unmap_window(w).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w));
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        assert_eq!(bed.parent_of(menu), Some(w2));
        assert_ne!(bed.parent_of(sub), Some(w));
        assert!(bed.popups_touch_their_parents());
    }

    /// Every `_NET_WM_STATE` the bridge wrote on `w` after the log line that has `after`, in `lines` (`-verbose`).
    fn writes_after(lines: &[(u8, String)], w: Window, after: &str) -> Vec<String> {
        let tag = format!("{w:#x}'s _NET_WM_STATE: [");
        lines
            .iter()
            .map(|(_, l)| l.as_str())
            .skip_while(|l| !l.contains(after))
            .filter(|l| l.contains(&tag))
            .map(|l| {
                l[l.find(&tag).unwrap() + tag.len()..]
                    .trim_end_matches(']')
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn a_fullscreen_request_right_after_the_map_is_never_undone_in_the_property() {
        // S3 review 2 S-A: a window maximised before its map whose client asks for fullscreen right after the map,
        // in the same flush; the fake mutter answers as mutter does: the at-map maximise at the first commit, then
        // the request. On mutter FULLSCREEN never leaves the property once it is in
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (vert, horz, full) = (
            bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT"),
            bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ"),
            bed.atom(b"_NET_WM_STATE_FULLSCREEN"),
        );
        let (w, lines) = crate::logcap::capture(|| {
            let w = bed.window((20, 20, 220, 140), false, &[vert, horz]);
            bed.ask_state(w, 1, full, 0);
            bed.settle();
            w
        });
        let writes = writes_after(&lines, w, &format!("{w:#x} asks for fullscreen true"));
        assert!(!writes.is_empty(), "{lines:?}");
        assert!(
            writes.iter().all(|v| v.contains("FULLSCREEN")),
            "every write after the request: {writes:?}"
        );
        assert_eq!(
            writes.last().unwrap(),
            "MAXIMIZED_HORZ MAXIMIZED_VERT FULLSCREEN"
        );
        assert!(
            bed.state.windows[&w].fullscreen_due.is_empty(),
            "read by now"
        );

        // the run-time case: a normal window asks for a maximise and a fullscreen back to back
        let (w, lines) = crate::logcap::capture(|| {
            let w = bed.window((40, 40, 220, 140), false, &[]);
            bed.settle();
            bed.ask_state(w, 1, vert, horz);
            bed.ask_state(w, 1, full, 0);
            bed.settle();
            w
        });
        let writes = writes_after(&lines, w, &format!("{w:#x} asks for fullscreen true"));
        assert!(
            writes.iter().all(|v| v.contains("FULLSCREEN")),
            "every write after the request: {writes:?}"
        );
        assert_eq!(
            writes.last().unwrap(),
            "MAXIMIZED_HORZ MAXIMIZED_VERT FULLSCREEN"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_popup_its_window_shrinks_away_from_goes_before_the_next_commit() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        bed.painted(w);
        // over the window's right part
        let menu = bed.window((300, 60, 100, 80), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(w));
        // the window shrinks to 150 px: the menu touches none of it now, and mutter would dismiss it at the
        // window's next commit; with no other window of its client to go on, it is not shown
        bed.resize(w, 150, 200);
        bed.settle();
        assert!(bed.popups_touch_their_parents());
        assert!(!bed.state.windows.contains_key(&menu));
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }
}
