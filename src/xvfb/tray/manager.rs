//! The tray manager: `_NET_SYSTEM_TRAY_S<screen>` on the engine display.
//!
//! One thread owns a connection of its own to the engine's X server (x11rb, like the rest of the agent). It
//! takes the tray selection, docks the icons that ask for it, and follows them: their DAMAGE (new pixels),
//! their `_XEMBED_INFO`, their names, their balloon messages and their menus. What the desktop shows goes to
//! the bus thread as an [`Event`]; what the desktop does to an icon comes back as a [`clicks::Command`],
//! which this thread turns into XTest on the icon ([`clicks`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::damage;
use x11rb::protocol::res;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xfixes::{self, SaveSetMapping, SaveSetMode, SaveSetTarget};
use x11rb::protocol::xinput::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
    ConnectionExt as _, CreateWindowAux, EventMask, ImageFormat, PropMode, StackMode, WindowClass,
};
use x11rb::protocol::{Event as XEvent, xtest};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::balloons::Balloons;
use super::clicks::{self, Command, Step};
use super::dock::{self, CONTAINER, Icon, PARK};
use super::pixels::Image;
use super::{ICON_SIZE, Look, MAX_ICON_UPDATES, selection_name};
use crate::bridge::input::{BUTTON_PRESS, BUTTON_RELEASE, MOTION_NOTIFY};
use crate::xvfb::{self, AnyError, Auth, attrib};

/// The property of the tray's own window that says whose it is (the tests find the tray that runs).
const PID_ATOM: &str = "_XWLBridge_TRAY_PID";

/// How long to wait before connecting to the X server again (the tray lost its connection).
const RETRY: Duration = Duration::from_secs(2);

/// How often an icon's name and pixels are checked without a DAMAGE (a rename sends none).
const POLL: Duration = Duration::from_secs(1);

/// The longest the tray sleeps with nothing on its X connection (the bus thread's commands and the stop
/// flag do not wake it).
const IDLE: Duration = Duration::from_millis(100);

/// How long a clicked icon stays where the click was, below everything else, before it goes back to [`PARK`]:
/// an app that hears of the click asks where its icon is, and opens its menu there (GTK's
/// `gtk_status_icon_position_menu`).
const STAY: Duration = Duration::from_secs(2);

/// The shortest time between two reads of one icon's pixels (see [`MAX_ICON_UPDATES`]).
const READ_INTERVAL: Duration = Duration::from_millis(1000 / MAX_ICON_UPDATES as u64);

// `_NET_SYSTEM_TRAY_OPCODE`'s opcodes (the freedesktop.org system tray protocol; GNOME Shell's
// na-tray-manager.c has the same three).
const REQUEST_DOCK: u32 = 0;
const BEGIN_MESSAGE: u32 = 1;
const CANCEL_MESSAGE: u32 = 2;

/// `_NET_SYSTEM_TRAY_COLORS`, what an icon that is a symbol is drawn in (GTK's): the text colour, and those for an
/// error, a warning and a success. These are the values of GNOME Shell's own tray, for its dark top bar.
const COLORS: [u32; 12] = [
    0xffff, 0xffff, 0xffff, 0xf5f5, 0x7979, 0x3e3e, 0xcccc, 0, 0, 0x4e4e, 0x9a9a, 0x0606,
];

/// The `_XEMBED` message to an icon that is in its container now, and the protocol's version.
const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
const XEMBED_VERSION: u32 = 1;

/// What the tray tells the bus thread.
#[derive(Clone, Debug)]
pub enum Event {
    /// An icon was docked, with its first look.
    Docked { container: u32, look: Look },
    /// The icon's look changed (new pixels, a new name, a menu or not).
    Look { container: u32, look: Box<Look> },
    /// The icon is gone.
    Undocked { container: u32 },
    /// A balloon message (`SYSTEM_TRAY_BEGIN_MESSAGE`), whole. The icon may cancel it by its `id`.
    /// `classes` says whose it is ([`Manager::classes`]); the first `shown` of them are of windows that the
    /// desktop shows.
    Notify {
        container: u32,
        client: u32,
        id: u32,
        classes: Vec<(String, String)>,
        shown: usize,
        title: String,
        text: String,
        timeout: i32,
    },
    /// The icon takes its balloon message `id` back (`SYSTEM_TRAY_CANCEL_MESSAGE`).
    Cancel { container: u32, id: u32 },
    /// An X client that sent balloon messages has ended.
    Ended { client: u32 },
}

/// Starts the tray on `display` (the agent's X server), for `screen`, its icons on the session bus at
/// `bus` (`None`: the session's own).
pub fn spawn(
    display: u32,
    auth: Auth,
    screen: u32,
    bus: Option<String>,
    pointer: Option<u16>,
) -> std::io::Result<Running> {
    let (tx, commands) = channel();
    let (ready, started) = channel();
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || {
                // the one thread that talks to the X server: every request of the tray is made here
                let previous = std::panic::take_hook();
                std::panic::set_hook(Box::new(move |info| {
                    let here = format!("{:?}", std::thread::current().id());
                    crate::warning!("-showwindows: tray: panicked in {here}: {info}");
                    previous(info);
                }));
                // The tray's own connection to the X server. Should its thread ever end (it does not on a
                // lost connection: it reconnects, see `run`), another connection takes the selection back.
                let mut first = true;
                while !stop.load(Ordering::SeqCst) {
                    if !first {
                        crate::log!(
                            "-showwindows: tray: connecting again in {} s",
                            RETRY.as_secs()
                        );
                        let until = Instant::now() + RETRY;
                        while Instant::now() < until && !stop.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(200));
                        }
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                    }
                    let manager = match Manager::connect(display, &auth, screen, pointer)
                        .and_then(|mut m| m.take_selection().map(|()| m))
                    {
                        Ok(m) => Rc::new(RefCell::new(m)),
                        Err(e) if !first => {
                            crate::vlog!("-showwindows: tray: {e}");
                            continue;
                        }
                        Err(e) => {
                            let _ = ready.send(Err(format!("{e}")));
                            return;
                        }
                    };
                    let events = manager.borrow_mut().start_bus();
                    let _bus = super::session::start(events, bus.clone(), tx.clone());
                    if first && ready.send(Ok(())).is_err() {
                        manager.borrow_mut().release();
                        return;
                    }
                    first = false;
                    Manager::run(manager.clone(), &commands, &stop);
                    manager.borrow_mut().release();
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    crate::log!("-showwindows: tray: lost the X connection; the tray reconnects");
                }
            })?
    };
    match started.recv() {
        Ok(Ok(())) => Ok(Running {
            stop,
            thread: Some(thread),
        }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(std::io::Error::other(e))
        }
        Err(_) => Err(std::io::Error::other("the tray thread stopped")),
    }
}

/// A running tray: the icons' events go to the session bus (`-showwindows`), for as long as it runs.
pub struct Running {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // it notices within its wait, or as soon as it is at its next event
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The atoms the tray uses.
struct Atoms {
    manager: u32,
    selection: u32,
    opcode: u32,
    /// `_NET_SYSTEM_TRAY_MESSAGE_DATA`: the message type balloon text is sent with.
    message_data: u32,
    orientation: u32,
    icon_size: u32,
    visual: u32,
    colors: u32,
    xembed: u32,
    xembed_info: u32,
    net_wm_name: u32,
    wm_name: u32,
    wm_class: u32,
    net_client_list_stacking: u32,
    net_active_window: u32,
    container: u32,
    /// findable by the tests (a tray that starts again must not depend on an earlier one's atoms)
    pid: u32,
}

impl Atoms {
    fn new(conn: &RustConnection, screen: u32) -> Result<Atoms, AnyError> {
        let atom = |name: &[u8]| -> Result<u32, AnyError> {
            Ok(conn.intern_atom(false, name)?.reply()?.atom)
        };
        let atoms = Atoms {
            manager: atom(b"MANAGER")?,
            selection: atom(selection_name(screen).as_bytes())?,
            opcode: atom(b"_NET_SYSTEM_TRAY_OPCODE")?,
            message_data: atom(b"_NET_SYSTEM_TRAY_MESSAGE_DATA")?,
            orientation: atom(b"_NET_SYSTEM_TRAY_ORIENTATION")?,
            icon_size: atom(b"_NET_SYSTEM_TRAY_ICON_SIZE")?,
            visual: atom(b"_NET_SYSTEM_TRAY_VISUAL")?,
            colors: atom(b"_NET_SYSTEM_TRAY_COLORS")?,
            xembed: atom(b"_XEMBED")?,
            xembed_info: atom(b"_XEMBED_INFO")?,
            net_wm_name: atom(b"_NET_WM_NAME")?,
            wm_name: atom(b"WM_NAME")?,
            wm_class: atom(b"WM_CLASS")?,
            net_client_list_stacking: atom(b"_NET_CLIENT_LIST_STACKING")?,
            net_active_window: atom(b"_NET_ACTIVE_WINDOW")?,
            container: atom(CONTAINER.as_bytes())?,
            pid: atom(PID_ATOM.as_bytes())?,
        };
        // (the requests are queued: this waits until the server has them all)
        conn.get_input_focus()?.reply()?;
        Ok(atoms)
    }
}

struct Manager {
    conn: RustConnection,
    /// -engine xwayland: the Wayland seat the reverse pointer moves by.
    seat: Option<crate::xvfb::wlhost::Seat>,
    screen: u32,
    root: u32,
    window: u32,
    atoms: Atoms,
    icons: HashMap<u32, Icon>,
    balloons: Balloons,
    /// The clients that sent balloons, each with its process, until they end ([`Manager::look_for_ended`]).
    senders: HashMap<u32, Option<u32>>,
    /// The container the last click has moved, where it belongs, and when it goes back there ([`STAY`]).
    parking: Option<(u32, i16, i16, Instant)>,
    /// Where the desktop's pointer is, in its logical pixels (`pointer::point`; a test may say).
    desktop_pointer: fn() -> (i32, i32),
    events: Option<Sender<Event>>,
    /// What the desktop has been told of each icon's look, by container.
    told: HashMap<u32, Look>,
    last_poll: Instant,
    /// When each icon's pixels last reached the desktop (see [`MAX_ICON_UPDATES`]).
    read: HashMap<u32, Instant>,
    /// Icons whose DAMAGE came too soon for a read: read once [`READ_INTERVAL`] has passed since the last
    /// one ([`Manager::sleep`]). Their DAMAGE is not emptied before, so they send no more events until then.
    pending: Vec<u32>,
    /// Events already read from the server that are not handled yet (see [`Manager::undock`]).
    waiting: Vec<XEvent>,
    /// How many times the loop woke up (tests).
    #[cfg(test)]
    turns: usize,
    /// The 32-bit ARGB visual with a colormap for it, and the screen's default one.
    argb: Option<(u32, u32)>,
    default_visual: u32,
}

impl Manager {
    fn connect(
        display: u32,
        auth: &Auth,
        screen: u32,
        pointer: Option<u16>,
    ) -> Result<Manager, AnyError> {
        let (conn, screen_num) = xvfb::connect(display, auth)?;
        super::set_connection_base(conn.setup().resource_id_base);
        Manager::on(conn, screen_num, screen, pointer)
    }

    /// The tray on its connection `conn` (the tests' trays are not the process's one tray, whose connection
    /// [`super::is_tray_client`] knows).
    fn on(
        conn: RustConnection,
        screen_num: usize,
        screen: u32,
        pointer: Option<u16>,
    ) -> Result<Manager, AnyError> {
        // the server refuses every other DAMAGE request (BadRequest) of a client that has not asked for its
        // version: without this no icon ever had a DAMAGE object
        damage::query_version(&conn, 1, 1)?.reply()?;
        xfixes::query_version(&conn, 5, 0)?.reply()?; // (as for DAMAGE)
        // Our XTest goes through the reverse master's XTest devices (as the reverse path's own does):
        // the core pointer is held by the agent's grab, and events injected on it from another client
        // reach no X window. With this connection's ClientPointer on the reverse master, the icons get
        // the clicks, and they are still the bridge's own input (`attrib`: the connection is ours).
        if let Some(device) = pointer {
            let set = (|| -> Result<(), AnyError> {
                conn.xinput_xi_query_version(2, 2)?.reply()?;
                conn.xinput_xi_set_client_pointer(x11rb::NONE, device)?
                    .check()?;
                Ok(())
            })();
            if let Err(e) = set {
                crate::warning!(
                    "-showwindows: tray: the reverse pointer {device} can't be the tray's ({e}): clicks may not reach the icons"
                );
            }
        }
        let root = conn.setup().roots[screen_num].root;
        let atoms = Atoms::new(&conn, screen)?;
        let (default_visual, argb) = {
            let root = &conn.setup().roots[screen_num];
            let argb = root
                .allowed_depths
                .iter()
                .find(|d| d.depth == 32)
                .and_then(|d| d.visuals.first())
                .map(|v| v.visual_id);
            (root.root_visual, argb)
        };
        let argb = match argb {
            Some(visual) => {
                let colormap = conn.generate_id()?;
                conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual)?;
                Some((visual, colormap))
            }
            None => None,
        };
        Ok(Manager {
            conn,
            seat: xvfb::engine_seat(),
            screen,
            root,
            window: 0,
            atoms,
            icons: HashMap::new(),
            balloons: Balloons::new(),
            senders: HashMap::new(),
            parking: None,
            desktop_pointer: crate::xvfb::tray::pointer::point,
            events: None,
            told: HashMap::new(),
            last_poll: Instant::now(),
            read: HashMap::new(),
            pending: Vec::new(),
            waiting: Vec::new(),
            #[cfg(test)]
            turns: 0,
            argb,
            default_visual,
        })
    }

    fn send(&self, event: Event) {
        if let Some(tx) = &self.events {
            let _ = tx.send(event);
        }
    }

    fn start_bus(&mut self) -> Option<Receiver<Event>> {
        let (tx, rx) = channel();
        self.events = Some(tx);
        Some(rx)
    }

    // ------------------------------------------------------------------ selection

    /// Takes the selection, whoever has it, and announces the tray. `Err` if another tray took it in turn.
    fn take_selection(&mut self) -> Result<(), AnyError> {
        // an earlier tray may have gone with the display this one starts on (a restarted X server keeps
        // the numbers), so every atom is interned again: x11rb interns them without waiting for the reply,
        // and a round trip first makes sure the server knows them all
        self.atoms = Atoms::new(&self.conn, self.screen)?;
        let window = self.conn.generate_id()?;
        self.conn.create_window(
            0,
            window,
            self.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )?;
        // whose tray it is (the tests find the tray that runs)
        self.conn.change_property32(
            PropMode::REPLACE,
            window,
            self.atoms.pid,
            AtomEnum::CARDINAL,
            &[std::process::id()],
        )?;
        self.conn
            .set_selection_owner(window, self.atoms.selection, x11rb::CURRENT_TIME)?;
        let owner = self
            .conn
            .get_selection_owner(self.atoms.selection)?
            .reply()?
            .owner;
        if owner != window {
            return Err("another system tray owns the selection".into());
        }
        self.window = window;
        self.conn.change_property32(
            PropMode::REPLACE,
            window,
            self.atoms.orientation,
            AtomEnum::CARDINAL,
            &[0], // _NET_SYSTEM_TRAY_ORIENTATION_HORZ
        )?;
        self.conn.change_property32(
            PropMode::REPLACE,
            window,
            self.atoms.icon_size,
            AtomEnum::CARDINAL,
            &[u32::from(ICON_SIZE)],
        )?;
        self.conn.change_property32(
            PropMode::REPLACE,
            window,
            self.atoms.colors,
            AtomEnum::CARDINAL,
            &COLORS,
        )?;
        if let Some((visual, _)) = self.argb {
            self.conn.change_property32(
                PropMode::REPLACE,
                window,
                self.atoms.visual,
                AtomEnum::VISUALID,
                &[visual],
            )?;
        }
        // tell every current client there is a tray (ICCCM: MANAGER, SelectionTime, owner)
        let mut data = [0u32; 5];
        data[..3].copy_from_slice(&[x11rb::CURRENT_TIME, self.atoms.selection, window]);
        let announce = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: self.root,
            type_: self.atoms.manager,
            data: data.into(),
        };
        self.conn
            .send_event(false, self.root, EventMask::STRUCTURE_NOTIFY, announce)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Gives the selection back: every icon is undocked and the desktop told.
    fn release(&mut self) {
        let containers: Vec<u32> = self.icons.values().map(|i| i.container).collect();
        for container in containers {
            self.send(Event::Undocked { container });
        }
        self.icons.clear();
        if self.window != 0 {
            self.conn
                .set_selection_owner(x11rb::NONE, self.atoms.selection, x11rb::CURRENT_TIME)
                .ok();
            self.conn.destroy_window(self.window).ok();
            self.conn.flush().ok();
            self.window = 0;
        }
    }

    // ------------------------------------------------------------------ the loop

    /// Runs until stopped.
    ///
    /// Every request of the tray is made from here (the thread that owns the connection): the bus thread
    /// only queues its commands, so nothing it does can hold up the X server's replies to the tray.
    fn run(manager: Rc<RefCell<Manager>>, commands: &Receiver<Command>, stop: &AtomicBool) {
        while !stop.load(Ordering::SeqCst) {
            let fd = manager.borrow().conn.stream().as_raw_fd();
            let pumped = manager.borrow_mut().pump(commands);
            if let Err(e) = pumped {
                // the X connection is gone (the engine restarted): a new one takes the selection back
                crate::log!("-showwindows: tray: lost the X connection ({e})");
                // (and with the X server its clients)
                let mut m = manager.borrow_mut();
                for (client, _) in std::mem::take(&mut m.senders) {
                    m.send(Event::Ended { client });
                }
                break;
            }
            let sleep = manager.borrow().sleep(Instant::now());
            wait(fd, sleep);
        }
        manager.borrow_mut().release();
    }

    /// How long the loop may wait for the X connection: until the first icon held back by
    /// [`READ_INTERVAL`] may be read, at most [`IDLE`].
    fn sleep(&self, now: Instant) -> Duration {
        self.pending
            .iter()
            .map(|w| {
                self.read.get(w).map_or(Duration::ZERO, |t| {
                    READ_INTERVAL.saturating_sub(now.saturating_duration_since(*t))
                })
            })
            .fold(IDLE, Duration::min)
    }

    /// Handles what is there, and the commands.
    fn pump(&mut self, commands: &Receiver<Command>) -> Result<(), AnyError> {
        #[cfg(test)]
        {
            self.turns += 1;
        }
        loop {
            loop {
                let event = match self.waiting.pop() {
                    Some(event) => Ok(Some(event)),
                    None => self.conn.poll_for_event(),
                };
                match event {
                    Ok(Some(event)) => {
                        if let Err(e) = self.event(event) {
                            crate::vlog!("-showwindows: tray: {e}");
                        }
                    }
                    Ok(None) => break,
                    Err(e) => return Err(e.into()),
                }
            }
            self.flush_pending();
            self.park(Instant::now())?;
            if self.last_poll.elapsed() >= POLL {
                self.last_poll = Instant::now();
                if let Err(e) = self.poll() {
                    crate::vlog!("-showwindows: tray: {e}");
                }
            }
            while let Ok(command) = commands.try_recv() {
                if let Err(e) = self.command(command) {
                    crate::vlog!("-showwindows: tray: {e}");
                }
            }
            self.conn.flush()?;
            // the replies read since the events above pulled in the events queued around them: those wait in
            // the connection's queue, where the caller's poll of the socket does not see them
            match self.conn.poll_for_event()? {
                Some(event) => self.waiting.push(event),
                None => return Ok(()),
            }
        }
    }

    // ------------------------------------------------------------------ events

    fn event(&mut self, event: XEvent) -> Result<(), AnyError> {
        match event {
            XEvent::ClientMessage(e) if e.type_ == self.atoms.opcode => self.client_message(&e)?,
            XEvent::ClientMessage(e) if e.type_ == self.atoms.message_data => {
                // the text of a balloon: the icon it belongs to is the message's window, the text its data
                let bytes = e.data.as_data8();
                self.message_data(e.window, &bytes);
            }
            XEvent::DestroyNotify(e) => self.undock(e.window),
            XEvent::MapNotify(e) => self.mapped(e.window, true),
            XEvent::UnmapNotify(e) => self.mapped(e.window, false),
            XEvent::ReparentNotify(e) => {
                if let Some(icon) = self.icons.get(&e.window)
                    && e.parent != icon.container
                {
                    self.save(e.window, SaveSetMode::DELETE)?;
                    self.undock(e.window);
                }
            }
            XEvent::ConfigureNotify(e) => {
                if let Some(icon) = self.icons.get_mut(&e.window)
                    && (e.width, e.height) != (0, 0)
                {
                    icon.size = (e.width, e.height);
                }
            }
            XEvent::PropertyNotify(e)
                if e.atom == self.atoms.xembed_info && self.icons.contains_key(&e.window) =>
            {
                // (a property that no longer says changes nothing, as in GNOME Shell's na-xembed.c)
                match self.read_info(e.window)?.and_then(|i| dock::wanted(&i)) {
                    Some(true) => self.conn.map_window(e.window)?.ignore_error(),
                    Some(false) => self.conn.unmap_window(e.window)?.ignore_error(),
                    None => {}
                }
            }
            XEvent::DamageNotify(e) => self.damaged(e.drawable, e.damage),
            XEvent::Error(e) => crate::vlog!("-showwindows: tray: X error {e:?}"),
            _ => {}
        }
        Ok(())
    }

    fn client_message(&mut self, e: &ClientMessageEvent) -> Result<(), AnyError> {
        // An opcode message has 32-bit data. Bytes are a balloon's text from a client that sends it with
        // this type instead of _NET_SYSTEM_TRAY_MESSAGE_DATA: no opcode can be read out of them.
        if e.format == 8 {
            let bytes = e.data.as_data8();
            self.message_data(e.window, &bytes);
            return Ok(());
        }
        let data = e.data.as_data32();
        match data[1] {
            REQUEST_DOCK => self.dock(data[2])?,
            BEGIN_MESSAGE => {
                // data[2] is the timeout, data[3] the length, data[4] the id; the icon is the message's
                // window (as GTK's and Tk's tray code sends it), not the manager's
                let mut header = [0u8; 40];
                for (at, value) in data[2..].iter().enumerate() {
                    header[at * 4..at * 4 + 4].copy_from_slice(&value.to_ne_bytes());
                }
                self.balloons.begin(e.window, &header);
            }
            // data[2] is the balloon's id, not an icon: the icon is the message's window. The balloon may
            // still be on its way or shown already
            CANCEL_MESSAGE => {
                self.balloons.cancel(e.window, data[2]);
                if let Some(icon) = self.icons.get(&e.window) {
                    self.send(Event::Cancel {
                        container: icon.container,
                        id: data[2],
                    });
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Text of a balloon: one 20-byte segment. The message goes out as a notification once the length
    /// announced is there.
    fn message_data(&mut self, icon: u32, bytes: &[u8]) {
        if !self.icons.contains_key(&icon) {
            return;
        }
        let Some((header, text)) = self.balloons.data(icon, bytes) else {
            return;
        };
        let container = self.icons.get(&icon).map(|i| i.container);
        let title = container
            .and_then(|c| self.told.get(&c))
            .map(|l| l.title.clone())
            .unwrap_or_default();
        if let Some(container) = container {
            let client = self.client(icon);
            let process = attrib::client_pid(&self.conn, client);
            let before = self.senders.insert(client, process);
            if before.is_some_and(|before| before != process) {
                self.send(Event::Ended { client }); // (the one that had this number)
            }
            let (classes, shown) = self.classes(icon);
            self.send(Event::Notify {
                container,
                client,
                id: header.id,
                classes,
                shown,
                title,
                text,
                timeout: header.timeout,
            });
        }
    }

    // ------------------------------------------------------------------ docking

    fn dock(&mut self, w: u32) -> Result<(), AnyError> {
        if self.icons.contains_key(&w) {
            return Ok(());
        }
        let geometry = self.conn.get_geometry(w)?.reply()?;
        // an ARGB icon gets an ARGB container (its transparency is what makes it look right on the desktop)
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0)
            .event_mask(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE);
        let (depth, visual, aux) = match (geometry.depth, self.argb) {
            // (a window of another depth than its parent's must have a border and a colormap of its own)
            (32, Some((visual, colormap))) => (32, visual, aux.border_pixel(0).colormap(colormap)),
            _ => (
                self.conn.setup().roots[0].root_depth,
                self.default_visual,
                aux,
            ),
        };
        let container = self.conn.generate_id()?;
        // (without its container the icon is left alone: mapped where it is, it would be a window on the desktop)
        self.conn
            .create_window(
                depth,
                container,
                self.root,
                PARK.0,
                PARK.1,
                ICON_SIZE,
                ICON_SIZE,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &aux,
            )?
            .check()?;
        self.conn.change_property32(
            PropMode::REPLACE,
            container,
            self.atoms.container,
            AtomEnum::WINDOW,
            &[w],
        )?;
        self.save(w, SaveSetMode::INSERT)?;
        self.conn.change_window_attributes(
            w,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        let info = self.read_info(w)?.unwrap_or_default();
        let shown = dock::wanted(&info).unwrap_or(true);
        if !shown {
            self.conn.unmap_window(w)?;
        }
        self.conn.reparent_window(w, container, 0, 0)?;
        self.conn.configure_window(
            w,
            &ConfigureWindowAux::new()
                .x(0)
                .y(0)
                .width(u32::from(ICON_SIZE))
                .height(u32::from(ICON_SIZE)),
        )?;
        self.conn.map_window(container)?;
        let damage = self.conn.generate_id()?;
        damage::create(&self.conn, damage, w, damage::ReportLevel::NON_EMPTY)?;
        let mut icon = Icon::new(w, container, damage);
        icon.size = (ICON_SIZE, ICON_SIZE);
        icon.mapped = shown;
        self.icons.insert(w, icon);
        // (Wine's and Qt's icons wait for this)
        let version = info.first().map_or(0, |v| (*v).min(XEMBED_VERSION));
        let data = [
            x11rb::CURRENT_TIME,
            XEMBED_EMBEDDED_NOTIFY,
            0,
            container,
            version,
        ];
        let told = ClientMessageEvent::new(32, w, self.atoms.xembed, data);
        self.conn.send_event(false, w, EventMask::NO_EVENT, told)?;
        if shown {
            self.conn.map_window(w)?;
        }
        self.conn.flush()?;
        let look = self.look(w);
        crate::log!(
            "-showwindows: tray icon {w:#x} docked ({}x{} {}, id {:?})",
            look.image.as_ref().map_or(0, |i| i.width),
            look.image.as_ref().map_or(0, |i| i.height),
            if depth == 32 { "ARGB" } else { "opaque" },
            look.id(w)
        );
        self.told.insert(container, look.clone());
        self.send(Event::Docked { container, look });
        Ok(())
    }

    /// Whether the icon `w` outlives the tray: when the tray's connection ends, the X server puts it back on
    /// the root window, and does not map it (GNOME Shell's na-xembed.c asks for the same). The core request
    /// would map it, also one that its app hides, and it would be a window of the desktop.
    fn save(&self, w: u32, mode: SaveSetMode) -> Result<(), AnyError> {
        let (root, unmapped) = (SaveSetTarget::ROOT, SaveSetMapping::UNMAP);
        xfixes::change_save_set(&self.conn, mode, root, unmapped, w)?.ignore_error();
        Ok(())
    }

    fn undock(&mut self, w: u32) {
        let Some(icon) = self.icons.remove(&w) else {
            return;
        };
        self.balloons.forget(w);
        self.parking.take_if(|(c, ..)| *c == icon.container);
        self.read.remove(&w);
        self.pending.retain(|p| *p != w);
        // the icon's client may have destroyed it, and its Damage with it
        crate::xvfb::destroy_damage(&self.conn, icon.damage);
        self.conn.destroy_window(icon.container).ok();
        self.conn.flush().ok();
        self.told.remove(&icon.container);
        // the server still owes us this window's events: they are not the next icon's (a window number is
        // used again soon), and neither are the ones for the container that went with them
        let mut below: Vec<XEvent> = Vec::new();
        while let Ok(Some(event)) = self.conn.poll_for_event() {
            match &event {
                XEvent::DestroyNotify(e) if e.window == w || e.window == icon.container => {}
                XEvent::UnmapNotify(e) if e.window == w || e.window == icon.container => {}
                XEvent::ReparentNotify(e) if e.window == w || e.window == icon.container => {}
                _ => below.push(event),
            }
        }
        below.reverse();
        self.waiting.extend(below);
        crate::log!(
            "-showwindows: tray icon {w:#x} undocked (its window is gone or was taken away)"
        );
        self.send(Event::Undocked {
            container: icon.container,
        });
        if let Err(e) = self.look_for_ended() {
            crate::vlog!("-showwindows: tray: {e}");
        }
    }

    /// Tells the desktop which of the clients that sent balloons have ended. The X server gives the number of one
    /// that has to the next that connects, so one with another process is another one.
    fn look_for_ended(&mut self) -> Result<(), AnyError> {
        if self.senders.is_empty() {
            return Ok(());
        }
        let clients = res::query_clients(&self.conn)?.reply()?.clients;
        let mut senders = std::mem::take(&mut self.senders);
        senders.retain(|client, process| {
            let runs = clients.iter().any(|c| c.resource_base == *client)
                && attrib::client_pid(&self.conn, *client) == *process;
            if !runs {
                self.send(Event::Ended { client: *client });
            }
            runs
        });
        self.senders = senders;
        Ok(())
    }

    /// The icon `w` was mapped or unmapped, by the tray for the app or by the app itself.
    fn mapped(&mut self, w: u32, mapped: bool) {
        let Some(icon) = self.icons.get_mut(&w) else {
            return;
        };
        icon.mapped = mapped;
        let look = self.look(w);
        self.change(w, look);
    }

    // ------------------------------------------------------------------ looks

    /// What the icon in `w` looks like now: its name, its class, its pixels.
    fn look(&self, w: u32) -> Look {
        let title = self.title(w).unwrap_or_default();
        let class = self.class(w);
        let icon = self.icons.get(&w);
        let hidden = icon.is_some_and(|i| !i.mapped);
        // (a window that is not mapped has no pixels: it keeps those it had)
        let image = if hidden {
            icon.and_then(|i| self.told.get(&i.container)?.image.clone())
        } else {
            self.read_pixels(w)
        };
        Look {
            client: self.client(w),
            title,
            class,
            image,
            hidden,
            menu: true,
        }
    }

    /// Tells the desktop about `look` if that is news.
    fn change(&mut self, w: u32, look: Look) {
        let Some(icon) = self.icons.get(&w) else {
            return;
        };
        let container = icon.container;
        if self.told.get(&container) == Some(&look) {
            return;
        }
        self.told.insert(container, look.clone());
        self.send(Event::Look {
            container,
            look: Box::new(look),
        });
    }

    fn title(&self, w: u32) -> Option<String> {
        for atom in [self.atoms.net_wm_name, self.atoms.wm_name] {
            let r = self
                .conn
                .get_property(false, w, atom, AtomEnum::ANY, 0, 1024)
                .ok()?
                .reply()
                .ok()?;
            let s = String::from_utf8_lossy(&r.value).into_owned();
            if !s.trim().is_empty() {
                return Some(s.trim_end_matches('\0').to_string());
            }
        }
        None
    }

    /// `WM_CLASS`'s class (the second of its two strings), then its instance.
    fn class(&self, w: u32) -> Option<String> {
        let r = self
            .conn
            .get_property(false, w, self.atoms.wm_class, AtomEnum::STRING, 0, 1024)
            .ok()?
            .reply()
            .ok()?;
        let (instance, class) = wm_class(&r.value);
        match (class.is_empty(), instance.is_empty()) {
            (false, _) => Some(class),
            (true, false) => Some(instance),
            (true, true) => None,
        }
    }

    /// The windows of the X client `client` that the desktop shows, the topmost first.
    fn shown(&self, client: u32) -> Vec<u32> {
        let list = self.atoms.net_client_list_stacking;
        let reply = self
            .conn
            .get_property(false, self.root, list, AtomEnum::WINDOW, 0, 4096)
            .ok()
            .and_then(|c| c.reply().ok());
        let windows = reply.iter().filter_map(|r| r.value32()).flatten();
        let mut shown: Vec<u32> = windows.filter(|x| self.client(*x) == client).collect();
        shown.reverse();
        shown
    }

    /// The X client `w` belongs to (its resource base).
    fn client(&self, w: u32) -> u32 {
        w & !self.conn.setup().resource_id_mask
    }

    /// The `WM_CLASS`es (instance, class) that say which app the icon `w` is of: those of the windows of its
    /// client that the desktop shows, of its other top-level windows (the main window of an app that is in
    /// the tray only), and the icon's own, which can be a name that its toolkit gives every icon. And how many
    /// of them are of shown windows.
    fn classes(&self, w: u32) -> (Vec<(String, String)>, usize) {
        let mut windows = self.shown(self.client(w));
        let mut shown = windows.len();
        let tree = self.conn.query_tree(self.root).ok();
        if let Some(tree) = tree.and_then(|c| c.reply().ok()) {
            let of_client = |x: &u32| self.client(*x) == self.client(w);
            windows.extend(tree.children.into_iter().rev().filter(of_client));
        }
        windows.push(w);
        // (all are asked for before the first answer is read)
        let class = self.atoms.wm_class;
        let asked: Vec<_> = windows
            .into_iter()
            .filter_map(|w| {
                self.conn
                    .get_property(false, w, class, AtomEnum::STRING, 0, 1024)
                    .ok()
            })
            .collect();
        let mut classes: Vec<(String, String)> = asked
            .into_iter()
            .map(|c| {
                c.reply()
                    .map_or_else(|_| Default::default(), |r| wm_class(&r.value))
            })
            .collect();
        let named =
            |(instance, class): &(String, String)| !(instance.is_empty() && class.is_empty());
        shown = classes.iter().take(shown).filter(|c| named(c)).count();
        classes.retain(named);
        (classes, shown)
    }

    /// The icon's pixels, unless they are still those the desktop has.
    fn read_pixels(&self, w: u32) -> Option<Image> {
        let icon = self.icons.get(&w)?;
        let (width, height) = icon.size;
        if width == 0 || height == 0 {
            return None;
        }
        let reply = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, w, 0, 0, width, height, !0)
            .ok()?
            .reply()
            .ok()?;
        Some(Image {
            width,
            height,
            depth: reply.depth,
            data: reply.data,
        })
    }

    /// The icon's `_XEMBED_INFO`, whose type is its own name (one of another type is none).
    fn read_info(&self, w: u32) -> Result<Option<Vec<u32>>, AnyError> {
        let atom = self.atoms.xembed_info;
        let r = self
            .conn
            .get_property(false, w, atom, atom, 0, 2)?
            .reply()?;
        Ok(r.value32().map(|v| v.collect()))
    }

    /// The names and pixels change without a DAMAGE too: once a second.
    fn poll(&mut self) -> Result<(), AnyError> {
        for w in self.icons.keys().copied().collect::<Vec<_>>() {
            let look = self.look(w);
            self.change(w, look);
        }
        // (one can end after its icon)
        self.look_for_ended()
    }

    /// The icon `w` drew (its DAMAGE object `damage` is not empty any more): read now, or when it is due.
    fn damaged(&mut self, w: u32, damage: u32) {
        // (an event of an earlier icon with this window's number names that icon's DAMAGE)
        if self.icons.get(&w).is_none_or(|i| i.damage != damage) {
            return;
        }
        if self.due(w, Instant::now()) {
            self.redrawn(w, damage);
        } else if !self.pending.contains(&w) {
            self.pending.push(w);
        }
    }

    /// Tells the desktop the pixels an icon drew. Its DAMAGE is emptied first: the server reports the next
    /// drawing only from empty to not empty (`NonEmpty`), and what the icon draws after this is a new report,
    /// so nothing drawn while the pixels are read is missed.
    fn redrawn(&mut self, w: u32, damage: u32) {
        if let Ok(cookie) = damage::subtract(&self.conn, damage, x11rb::NONE, x11rb::NONE) {
            // (the icon's client may have destroyed it, and its Damage with it)
            cookie.ignore_error();
        }
        let look = self.look(w);
        self.change(w, look);
    }

    /// Whether an icon may be read now; if so, its read is marked.
    fn due(&mut self, w: u32, now: Instant) -> bool {
        if self
            .read
            .get(&w)
            .is_some_and(|t| now.saturating_duration_since(*t) < READ_INTERVAL)
        {
            return false;
        }
        self.read.insert(w, now);
        true
    }

    /// The reads that came too soon, once they are due.
    fn flush_pending(&mut self) {
        let now = Instant::now();
        for w in std::mem::take(&mut self.pending) {
            let Some(damage) = self.icons.get(&w).map(|i| i.damage) else {
                continue;
            };
            if self.due(w, now) {
                self.redrawn(w, damage);
            } else {
                self.pending.push(w);
            }
        }
    }

    // ------------------------------------------------------------------ clicks

    /// A click or a wheel notch on the desktop's icon in `container`, at the desktop position `(x, y)`.
    ///
    /// The container goes to that position (the middle of the icon under the pointer when the call had no
    /// position: the session's pointer, or the top right corner; the screen's top left corner under the top
    /// bar, where no window goes), the container is raised over the agent's window for the length of the
    /// click, lowered again and later put back ([`STAY`]): the icon's menu, if the click opens it, is an
    /// override-redirect window the reverse path shows on the desktop where the app put it (see [`clicks`]).
    fn command(&mut self, command: Command) -> Result<(), AnyError> {
        if let Command::Open { client, .. } = command
            && let Some(&window) = self.shown(client).first()
        {
            return self.activate(window);
        }
        let container = command.container();
        let Some(icon) = self.icons.values().find(|i| i.container == container) else {
            return Ok(());
        };
        let (w, size) = (icon.window, icon.size);
        // (the one before is back in its place before this one leaves it)
        self.park(Instant::now() + STAY)?;
        let target = clicks::target(size);
        // the click's root point for a container at `(ox, oy)`: the icon's click point inside it
        let inside = |ox: i32, oy: i32| {
            (
                (ox + i32::from(target.0)).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                (oy + i32::from(target.1)).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            )
        };
        // where the container goes for a click at the root point `(x, y)`
        let under = |(x, y): (i32, i32)| (x - i32::from(target.0), y - i32::from(target.1));
        let parked = clicks::Restore::Window(container, PARK.0, PARK.1);
        #[allow(clippy::type_complexity)]
        let (steps, at, restore): (Vec<Step>, (i32, i32), Option<clicks::Restore>) = match command {
            Command::Click {
                button,
                x: Some(x),
                y: Some(y),
                ..
            } => match clicks::origin(x, y, target, super::scale()) {
                // the click's X point is the desktop's point: the container moves under it
                clicks::Origin::Container(ox, oy) => {
                    let (px, py) = inside(ox, oy);
                    (clicks::click(px, py, button), (ox, oy), Some(parked))
                }
                // under the top bar: the icon stays parked, the click goes to the point itself
                clicks::Origin::Asked(x, y) => (
                    clicks::click(x, y, button),
                    (PARK.0.into(), PARK.1.into()),
                    Some(clicks::Restore::Pointer(x, y, w)),
                ),
            },
            Command::Scroll {
                steps,
                horizontal,
                x: Some(x),
                y: Some(y),
                ..
            } => match clicks::origin(x, y, target, super::scale()) {
                clicks::Origin::Container(ox, oy) => {
                    let (px, py) = inside(ox, oy);
                    (
                        clicks::scroll(px, py, steps, horizontal),
                        (ox, oy),
                        Some(parked),
                    )
                }
                clicks::Origin::Asked(x, y) => (
                    clicks::scroll(x, y, steps, horizontal),
                    (PARK.0.into(), PARK.1.into()),
                    Some(clicks::Restore::Pointer(x, y, w)),
                ),
            },
            // no position in the call: the middle of the icon goes under the desktop's pointer, so the click
            // leaves the X pointer where the desktop's is
            Command::Click { .. } | Command::Open { .. } => {
                let button = match command {
                    Command::Click { button, .. } => button,
                    _ => 1,
                };
                let at = under(self.pointer());
                let (px, py) = inside(at.0, at.1);
                (clicks::click(px, py, button), at, Some(parked))
            }
            Command::Scroll {
                steps, horizontal, ..
            } => {
                let at = under(self.pointer());
                let (px, py) = inside(at.0, at.1);
                (clicks::scroll(px, py, steps, horizontal), at, Some(parked))
            }
        };
        let _ = w;
        crate::vlog!(
            "-showwindows: tray: click {:?}: container to {:?}, {} step(s)",
            command_kind(&command),
            at,
            steps.len()
        );
        // (it takes the pointer for the length of the click: the whole of it, none after that)
        shape::mask(&self.conn, SO::SET, SK::INPUT, container, 0, 0, x11rb::NONE)?;
        self.conn.configure_window(
            container,
            &ConfigureWindowAux::new()
                .x(at.0)
                .y(at.1)
                .stack_mode(StackMode::ABOVE),
        )?;
        self.conn.flush()?;
        // -engine xwayland: the desktop's pointer is on the top bar, not on a
        // shown window, and Xwayland takes the click for the icon only with
        // its pointer back on the X screen (once the icon is in place there)
        let first = steps.iter().find_map(|s| match *s {
            Step::Move(x, y) => Some((x, y)),
            _ => None,
        });
        let mut lent = match (self.seat.as_ref(), first) {
            (Some(seat), Some((x, y))) => {
                if xvfb::wlhost::enter_looks_back(self.conn.setup().release_number) {
                    self.conn
                        .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, x, y)?;
                }
                self.conn.get_input_focus()?.reply()?;
                Some(seat.lend(x.into(), y.into()))
            }
            _ => None,
        };
        let result = self.play(&steps);
        if !matches!(restore, Some(clicks::Restore::Pointer(..))) {
            // (before the icon goes: no window below it gets the pointer)
            lent = None;
        }
        // the icon goes back out of the way (and so does the pointer)
        if let Some(restore) = restore {
            match restore {
                clicks::Restore::Window(w, x, y) => {
                    let below = ConfigureWindowAux::new().stack_mode(StackMode::BELOW);
                    self.conn.configure_window(w, &below)?;
                    // where no window is over it, the pointer would stay in the icon and its app show a
                    // tooltip (GNOME Shell's tray keeps the pointer out of its icons, too: na-xembed.c)
                    let (order, none) = (ClipOrdering::UNSORTED, &[]);
                    shape::rectangles(&self.conn, SO::SET, SK::INPUT, order, w, 0, 0, none)?;
                    self.conn.flush()?;
                    self.parking = Some((w, x, y, Instant::now() + STAY));
                }
                clicks::Restore::Pointer(x, y, icon) => {
                    // the pointer cannot be put back where no window is: a 1x1 click-through window
                    // on the point for the length of the motion
                    if let Err(e) = self.point_at(icon, x, y) {
                        crate::vlog!(
                            "-showwindows: tray: the pointer stays where it was clicked: {e}"
                        );
                    }
                }
            }
        }
        drop(lent);
        if self.seat.is_some() {
            // (Xwayland looks where its pointer is at a map or an unmap:
            // the tray's own InputOnly window)
            self.conn.map_window(self.window)?;
            self.conn.unmap_window(self.window)?;
            self.conn.flush()?;
        }
        result
    }

    /// Puts the container of the last click back in its place, if that is due at `now`.
    fn park(&mut self, now: Instant) -> Result<(), AnyError> {
        if let Some((w, x, y, _)) = self.parking.take_if(|(.., due)| *due <= now) {
            let place = ConfigureWindowAux::new().x(i32::from(x)).y(i32::from(y));
            self.conn.configure_window(w, &place)?;
        }
        Ok(())
    }

    /// Asks the window manager (the reverse path) to activate `window`, as a pager does. It uses the desktop's
    /// activation token of the click ([`super::tokens`]).
    fn activate(&self, window: u32) -> Result<(), AnyError> {
        let data = [2, x11rb::CURRENT_TIME, 0, 0, 0];
        let ask = ClientMessageEvent::new(32, window, self.atoms.net_active_window, data);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        self.conn.send_event(false, self.root, mask, ask)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Puts the X pointer at root `(x, y)`, under the top bar included: a 1x1 window over the point takes
    /// the motion (XTest's absolute motion is confined to the windows there are: a point no window covers,
    /// such as the desktop's top bar, takes none) and is gone again before the button goes down.
    fn point_at(&self, icon: u32, x: i16, y: i16) -> Result<(), AnyError> {
        let point = self.conn.generate_id()?;
        self.conn.create_window(
            x11rb::COPY_FROM_PARENT as u8,
            point,
            self.root,
            x,
            y,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE),
        )?;
        self.conn.map_window(point)?;
        self.conn.flush()?;
        for _ in 0..50 {
            if self.conn.query_pointer(self.root)?.reply()?.child == point {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = icon;
        let result = xtest::fake_input(
            &self.conn,
            MOTION_NOTIFY,
            0,
            x11rb::CURRENT_TIME,
            self.root,
            x,
            y,
            0,
        );
        self.conn.destroy_window(point)?;
        self.conn.flush()?;
        result?;
        Ok(())
    }

    /// The desktop's pointer, where the session shows it, or the top right corner of the primary monitor
    /// (the status icons' end) without the extension.
    fn pointer(&self) -> (i32, i32) {
        // the extension (and the fallback) answer in the desktop's logical
        // pixels; the XTest click is X pixels
        let (x, y) = (self.desktop_pointer)();
        let s = super::scale() as i32;
        (x.saturating_mul(s), y.saturating_mul(s))
    }

    /// The XTest events of a click: this connection's XTest devices, which are the reverse master's when
    /// the tray has one (see [`Manager::connect`]) — never sent to the desktop, which has its own device
    /// (`xvfb::attrib`: the agent's own input stays on this display).
    fn play(&self, steps: &[Step]) -> Result<(), AnyError> {
        for step in steps {
            let (type_, detail, x, y) = match *step {
                Step::Move(x, y) => (MOTION_NOTIFY, 0, x, y),
                Step::Press(b) => (BUTTON_PRESS, b, 0, 0),
                Step::Release(b) => (BUTTON_RELEASE, b, 0, 0),
            };
            // a motion is absolute (the root window given): to the step's root point
            let root = if type_ == MOTION_NOTIFY { self.root } else { 0 };
            xtest::fake_input(
                &self.conn,
                type_,
                detail,
                x11rb::CURRENT_TIME,
                root,
                x,
                y,
                0,
            )?;
        }
        self.conn.flush()?;
        std::thread::sleep(Duration::from_millis(20));
        Ok(())
    }
}

/// Waits until `fd` is readable or `timeout` passes (in whole milliseconds, rounded up: rounded down, the
/// last part of one would be spent polling).
fn wait(fd: std::os::fd::RawFd, timeout: Duration) {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd
    unsafe { libc::poll(&mut pfd, 1, timeout.as_micros().div_ceil(1000) as i32) };
}

/// The two strings of a `WM_CLASS`: the instance and the class.
fn wm_class(value: &[u8]) -> (String, String) {
    let mut parts = value
        .split(|&b| b == 0)
        .map(|p| String::from_utf8_lossy(p).trim().to_string());
    let mut next = || parts.next().unwrap_or_default();
    (next(), next())
}

/// A short name of a command, for the log.
fn command_kind(command: &Command) -> String {
    match command {
        Command::Click { button, x, y, .. } => format!("button {button} at {x:?},{y:?}"),
        Command::Scroll { steps, x, y, .. } => format!("scroll {steps} at {x:?},{y:?}"),
        Command::Open { .. } => "button 1 (a notification's click)".to_string(),
    }
}

/// The tray on a real X server (`TestXvfb`, skipped where there is none), with an X client's icon that
/// draws itself.
#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::xvfb::tests::TestXvfb;
    use x11rb::protocol::composite::{self, Redirect};
    use x11rb::protocol::xproto::{ClientMessageData, CreateGCAux, MapState, Rectangle};

    /// How long a test waits for what must come (a loaded machine is slow, a missing event never comes).
    pub const PATIENCE: Duration = Duration::from_secs(20);

    /// A tray that runs on `xvfb`'s display. Its once-a-second poll is off: what its icons draw reaches
    /// [`Tray::events`] through their DAMAGE or not at all.
    pub struct Tray {
        pub events: Option<Receiver<Event>>,
        commands: Sender<Command>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<usize>>,
    }

    impl Tray {
        pub fn start(xvfb: &TestXvfb) -> Tray {
            Tray::polls_after(xvfb, Duration::from_secs(3600))
        }

        /// A tray whose poll starts after `quiet`.
        fn polls_after(xvfb: &TestXvfb, quiet: Duration) -> Tray {
            let display = xvfb.display.trim_start_matches(':').parse().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (tx, rx) = channel();
            let (commands, asked) = channel();
            let stopped = stop.clone();
            let thread = std::thread::spawn(move || {
                let mut m = connect(display);
                m.take_selection().unwrap();
                m.last_poll = Instant::now() + quiet;
                tx.send(m.start_bus()).unwrap();
                let m = Rc::new(RefCell::new(m));
                Manager::run(m.clone(), &asked, &stopped);
                m.borrow().turns
            });
            Tray {
                events: rx.recv_timeout(PATIENCE).expect("the tray starts"),
                commands,
                stop,
                thread: Some(thread),
            }
        }

        /// Waits until the desktop is told of an icon that is all `rgb`: how many looks that took.
        fn shows(&self, rgb: u32) -> usize {
            let events = self.events.as_ref().unwrap();
            for n in 1.. {
                let look = match events.recv_timeout(PATIENCE) {
                    Ok(Event::Docked { look, .. }) => look,
                    Ok(Event::Look { look, .. }) => *look,
                    other => panic!("the icon's {rgb:06x} never reached the desktop: {other:?}"),
                };
                if look.pixmaps() == [solid(rgb)] {
                    return n;
                }
            }
            unreachable!()
        }

        /// Waits until the desktop is told that an icon is hidden, or that it is not; the icon's container.
        fn told(&self, hidden: bool) -> u32 {
            let events = self.events.as_ref().unwrap();
            loop {
                let (container, look) = match events.recv_timeout(PATIENCE) {
                    Ok(Event::Docked { container, look }) => (container, look),
                    Ok(Event::Look { container, look }) => (container, *look),
                    other => panic!("not told that hidden is {hidden}: {other:?}"),
                };
                if look.hidden == hidden {
                    return container;
                }
            }
        }

        /// Waits until the desktop is told that an icon is gone.
        fn undocked(&self) {
            let events = self.events.as_ref().unwrap();
            while !matches!(
                events.recv_timeout(PATIENCE).expect("an icon is gone"),
                Event::Undocked { .. }
            ) {}
        }

        /// The next thing the desktop is told of a balloon: its id, and its text (`None`: it is cancelled).
        fn balloon(&self) -> (u32, Option<String>) {
            let events = self.events.as_ref().unwrap();
            loop {
                match events.recv_timeout(PATIENCE).expect("news of a balloon") {
                    Event::Notify { id, text, .. } => return (id, Some(text)),
                    Event::Cancel { id, .. } => return (id, None),
                    _ => {}
                }
            }
        }

        /// Ends the tray: how many times its loop woke up.
        fn stop(mut self) -> usize {
            self.stop.store(true, Ordering::SeqCst);
            self.thread.take().unwrap().join().unwrap()
        }
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    fn connect(display: u32) -> Manager {
        let auth = Auth {
            cookie: [0; 16],
            file: std::path::PathBuf::new(),
        };
        let (conn, screen_num) = xvfb::connect(display, &auth).unwrap();
        Manager::on(conn, screen_num, 0, None).unwrap()
    }

    /// The `IconPixmap` of an icon that is all `rgb`.
    pub fn solid(rgb: u32) -> crate::xvfb::tray::pixels::Pixmap {
        let side = usize::from(ICON_SIZE);
        let argb = (0xff00_0000 | rgb).to_be_bytes();
        (side as i32, side as i32, argb.repeat(side * side))
    }

    /// An X application with one tray icon.
    pub struct TestIcon {
        conn: RustConnection,
        window: u32,
        gc: u32,
        /// The tray's window.
        tray: u32,
    }

    impl TestIcon {
        /// Docks an icon in the tray that runs on `xvfb`'s display.
        pub fn dock(xvfb: &TestXvfb) -> TestIcon {
            let icon = TestIcon::new(xvfb);
            icon.request_dock();
            icon
        }

        /// An icon for the tray that runs on `xvfb`'s display: a window that is not mapped.
        fn new(xvfb: &TestXvfb) -> TestIcon {
            TestIcon::with_visual(xvfb, false)
        }

        /// [`TestIcon::new`], with the visual that the tray offers (`argb`) or the screen's.
        fn with_visual(xvfb: &TestXvfb, argb: bool) -> TestIcon {
            TestIcon::on(xvfb.connect(), argb)
        }

        fn on(conn: RustConnection, argb: bool) -> TestIcon {
            let screen = &conn.setup().roots[0];
            let aux = CreateWindowAux::new().background_pixel(screen.black_pixel);
            let (depth, visual, aux) = if argb {
                let deep = screen.allowed_depths.iter().find(|d| d.depth == 32);
                let visual = deep.unwrap().visuals[0].visual_id;
                let colormap = conn.generate_id().unwrap();
                conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual)
                    .unwrap();
                (32, visual, aux.border_pixel(0).colormap(colormap))
            } else {
                (x11rb::COPY_FROM_PARENT as u8, x11rb::COPY_FROM_PARENT, aux)
            };
            let root = screen.root;
            let tray = TestIcon::owner(&conn);
            // the reverse path redirects every top-level: a container parked off screen has its own pixels
            composite::query_version(&conn, 0, 4)
                .unwrap()
                .reply()
                .unwrap();
            // (one client does it for all: the X server refuses the next)
            let _ = composite::redirect_subwindows(&conn, root, Redirect::MANUAL)
                .unwrap()
                .check();
            let (window, gc) = (conn.generate_id().unwrap(), conn.generate_id().unwrap());
            conn.create_window(
                depth,
                window,
                root,
                0,
                0,
                ICON_SIZE,
                ICON_SIZE,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &aux,
            )
            .unwrap();
            conn.create_gc(gc, window, &CreateGCAux::new()).unwrap();
            TestIcon {
                conn,
                window,
                gc,
                tray,
            }
        }

        /// The window of the tray that runs.
        fn owner(conn: &RustConnection) -> u32 {
            let name = selection_name(0);
            let selection = conn.intern_atom(false, name.as_bytes()).unwrap();
            let selection = selection.reply().unwrap().atom;
            let owner = conn.get_selection_owner(selection).unwrap();
            let owner = owner.reply().unwrap().owner;
            assert_ne!(owner, x11rb::NONE, "a tray runs");
            owner
        }

        /// The window its own window is in.
        fn parent(&self) -> u32 {
            let tree = self.conn.query_tree(self.window).unwrap();
            tree.reply().unwrap().parent
        }

        /// Its X client's resource base.
        fn client(&self) -> u32 {
            self.window & !self.conn.setup().resource_id_mask
        }

        fn atom(&self, name: &str) -> u32 {
            let atom = self.conn.intern_atom(false, name.as_bytes()).unwrap();
            atom.reply().unwrap().atom
        }

        fn request_dock(&self) {
            let opcode = self.atom("_NET_SYSTEM_TRAY_OPCODE");
            let data = [x11rb::CURRENT_TIME, REQUEST_DOCK, self.window, 0, 0];
            let dock = ClientMessageEvent::new(32, self.tray, opcode, data);
            self.conn
                .send_event(false, self.tray, EventMask::NO_EVENT, dock)
                .unwrap();
            self.conn.flush().unwrap();
        }

        /// Sets the icon's `_XEMBED_INFO`, with the type `type_`.
        pub fn info(&self, type_: &str, words: &[u32]) {
            let (name, type_) = (self.atom("_XEMBED_INFO"), self.atom(type_));
            self.conn
                .change_property32(PropMode::REPLACE, self.window, name, type_, words)
                .unwrap();
            self.conn.flush().unwrap();
        }

        /// Whether its window is mapped.
        fn mapped(&self) -> bool {
            let attributes = self.conn.get_window_attributes(self.window).unwrap();
            attributes.reply().unwrap().map_state != MapState::UNMAPPED
        }

        /// Sends the tray a message about this icon, of the type `atom` (what GTK's and Tk's tray code does
        /// for a balloon: the message's window is the icon, and it goes to the tray's window).
        fn send(&self, atom: &str, format: u8, data: impl Into<ClientMessageData>) {
            let event = ClientMessageEvent {
                response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                format,
                sequence: 0,
                window: self.window,
                type_: self.atom(atom),
                data: data.into(),
            };
            self.conn
                .send_event(false, self.tray, EventMask::NO_EVENT, event)
                .unwrap();
            self.conn.flush().unwrap();
        }

        /// Announces the balloon `id` with `length` bytes of text.
        fn begin(&self, id: u32, length: usize) {
            let data = [x11rb::CURRENT_TIME, 1, 5000, length as u32, id];
            self.send("_NET_SYSTEM_TRAY_OPCODE", 32, data);
        }

        /// Text of the announced balloon, in messages of the type `atom`.
        fn text(&self, atom: &str, text: &str) {
            for part in text.as_bytes().chunks(20) {
                let mut data = [0u8; 20];
                data[..part.len()].copy_from_slice(part);
                self.send(atom, 8, data);
            }
        }

        /// Gives the icon a `WM_CLASS`.
        fn class(&self, class: &[u8]) {
            let (name, string) = (AtomEnum::WM_CLASS, AtomEnum::STRING);
            self.conn
                .change_property8(PropMode::REPLACE, self.window, name, string, class)
                .unwrap();
        }

        fn cancel(&self, id: u32) {
            let data = [x11rb::CURRENT_TIME, 2, id, 0, 0];
            self.send("_NET_SYSTEM_TRAY_OPCODE", 32, data);
        }

        /// The application draws its icon again: all `rgb`. Nothing else changes (no property).
        pub fn paint(&self, rgb: u32) {
            let gc = x11rb::protocol::xproto::ChangeGCAux::new().foreground(rgb);
            self.conn.change_gc(self.gc, &gc).unwrap();
            let all = Rectangle {
                x: 0,
                y: 0,
                width: ICON_SIZE,
                height: ICON_SIZE,
            };
            self.conn
                .poly_fill_rectangle(self.window, self.gc, &[all])
                .unwrap();
            self.conn.flush().unwrap();
        }
    }

    #[test]
    fn an_icon_that_redraws_itself_reaches_the_desktop_without_the_poll() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let icon = TestIcon::dock(&xvfb);
        tray.shows(0);
        // each drawing is told before the next one: some come within READ_INTERVAL of the last read, some
        // after it
        for n in 1..=12 {
            icon.paint(n * 0x10_1010);
            tray.shows(n * 0x10_1010);
            std::thread::sleep(Duration::from_millis(u64::from(n % 3) * 70));
        }
    }

    /// The type of `_XEMBED_INFO`: its own name.
    const INFO: &str = "_XEMBED_INFO";

    /// An XEmbed icon leaves it to the tray to map its window, and says so in its `_XEMBED_INFO`.
    #[test]
    fn an_icon_is_mapped_while_its_xembed_info_says_so() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let icon = TestIcon::new(&xvfb);
        icon.info(INFO, &[1, 1]);
        assert!(!icon.mapped());
        icon.request_dock();
        let container = tray.told(false);
        assert!(icon.mapped());
        icon.paint(0x10_2030);
        tray.shows(0x10_2030);
        // it is told that it is in its container
        let (since, xembed) = (Instant::now(), icon.atom("_XEMBED"));
        let embedded = loop {
            match icon.conn.poll_for_event().unwrap() {
                Some(XEvent::ClientMessage(e)) if e.type_ == xembed => break e,
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
            assert!(since.elapsed() < PATIENCE, "no _XEMBED message");
        };
        assert_eq!(embedded.data.as_data32()[1..], [0, 0, container, 1]);

        for hidden in [true, false] {
            icon.info(INFO, &[1, u32::from(!hidden)]);
            assert_eq!(tray.told(hidden), container);
            assert_eq!(icon.mapped(), !hidden);
        }
        // a property that is gone, or is not one of XEmbed, says nothing
        let name = icon.atom(INFO);
        icon.conn.delete_property(icon.window, name).unwrap();
        icon.info("CARDINAL", &[1, 0]);
        icon.paint(0x40_5060);
        tray.shows(0x40_5060);
        assert!(icon.mapped());

        // the app itself hides it, and shows it again: it stays docked
        icon.conn.unmap_window(icon.window).unwrap();
        icon.conn.flush().unwrap();
        assert_eq!(tray.told(true), container);
        icon.conn.map_window(icon.window).unwrap();
        icon.conn.flush().unwrap();
        assert_eq!(tray.told(false), container);
        assert!(icon.mapped());
    }

    /// An icon with the visual that the tray offers in `_NET_SYSTEM_TRAY_VISUAL`, as GTK's and Qt's have it.
    #[test]
    fn an_argb_icon_is_docked() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let icon = TestIcon::with_visual(&xvfb, true);
        icon.info(INFO, &[1, 1]);
        icon.request_dock();
        let container = tray.told(false);
        assert_eq!(icon.parent(), container);
        icon.paint(0xff10_2030);
        tray.shows(0x10_2030);
        icon.conn.destroy_window(icon.window).unwrap();
        icon.conn.flush().unwrap();
        loop {
            let event = tray.events.as_ref().unwrap().recv_timeout(PATIENCE);
            if let Event::Undocked { container: gone } = event.expect("the icon is gone") {
                break assert_eq!(gone, container);
            }
        }
    }

    /// What an icon's `_XEMBED_INFO` makes of it when it docks.
    #[test]
    fn an_icon_docks_as_its_xembed_info_says() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        // (the type, the words, whether the app has mapped the window, whether the tray then has it mapped)
        let cases: [(&str, &[u32], bool, bool); 6] = [
            (INFO, &[1, 0], false, false),
            (INFO, &[1, 0], true, false),
            (INFO, &[0, 1], false, true),
            (INFO, &[1], false, true),
            ("CARDINAL", &[1, 0], false, true),
            ("", &[], false, true),
        ];
        for (type_, words, before, after) in cases {
            let icon = TestIcon::new(&xvfb);
            if !type_.is_empty() {
                icon.info(type_, words);
            }
            if before {
                icon.conn.map_window(icon.window).unwrap();
            }
            icon.request_dock();
            let case = format!("{type_} {words:?}, mapped before: {before}");
            let look = loop {
                let event = tray.events.as_ref().unwrap().recv_timeout(PATIENCE);
                if let Event::Docked { look, .. } = event.expect(&case) {
                    break look;
                }
            };
            assert_eq!(!look.hidden, after, "{case}");
            assert_eq!(icon.mapped(), after, "{case}");
        }
    }

    /// The tray's connection ends and the X server does not (the agent starts again): no icon becomes a window of
    /// the desktop, and the next tray docks them.
    #[test]
    fn the_icons_of_a_tray_that_ends_are_not_mapped_on_the_root_window() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let mut icons = [1, 0, 1].map(|flags| {
            let icon = TestIcon::new(&xvfb);
            icon.info(INFO, &[1, flags]);
            icon.request_dock();
            tray.told(flags == 0);
            assert_eq!(icon.mapped(), flags == 1);
            icon
        });
        // the app of the last one takes it back, into a window of its own
        let taken = &icons[2];
        let (own, root) = (
            taken.conn.generate_id().unwrap(),
            taken.conn.setup().roots[0].root,
        );
        let (io, aux) = (WindowClass::INPUT_OUTPUT, CreateWindowAux::new());
        let conn = &taken.conn;
        conn.create_window(0, own, root, 0, 0, 9, 9, 0, io, 0, &aux)
            .unwrap();
        conn.reparent_window(taken.window, own, 0, 0).unwrap();
        conn.flush().unwrap();
        tray.undocked();
        tray.stop();
        let since = Instant::now();
        while icons[..2].iter().any(|icon| icon.parent() != root) {
            assert!(since.elapsed() < PATIENCE, "the tray's connection is there");
            std::thread::sleep(Duration::from_millis(5));
        }
        let places = icons.each_ref().map(|i| (i.parent(), i.mapped()));
        assert_eq!(places, [(root, false), (root, false), (own, true)]);

        let tray = Tray::start(&xvfb);
        for (icon, hidden) in icons.iter_mut().zip([false, true]) {
            icon.tray = TestIcon::owner(&icon.conn);
            icon.request_dock();
            let container = tray.told(hidden);
            assert_eq!((icon.parent(), icon.mapped()), (container, !hidden));
        }
    }

    const TEXT: &str = "_NET_SYSTEM_TRAY_MESSAGE_DATA";

    #[test]
    fn a_balloon_is_cancelled_by_its_id() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let icon = TestIcon::dock(&xvfb);
        let whole = |id, text: &str| (id, Some(text.to_string()));
        icon.begin(1, 28);
        icon.text(TEXT, "hello world, how are you the");
        assert_eq!(tray.balloon(), whole(1, "hello world, how are you the"));
        // the one that is shown, while the next one is on its way: that one still arrives whole
        icon.begin(2, 30);
        icon.text(TEXT, "twenty bytes of text");
        icon.cancel(1);
        icon.text(TEXT, " and ten  ");
        assert_eq!(tray.balloon(), (1, None));
        assert_eq!(tray.balloon(), whole(2, "twenty bytes of text and ten  "));
        // the one on its way: its text never arrives, and the next one does
        icon.begin(3, 40);
        icon.text(TEXT, "twenty bytes of text");
        icon.cancel(3);
        icon.text(TEXT, "twenty more, too late");
        icon.begin(4, 5);
        icon.text(TEXT, "after");
        assert_eq!(tray.balloon(), (3, None));
        assert_eq!(tray.balloon(), whole(4, "after"));
    }

    /// What the desktop shows of an app, as its window manager lists it.
    const SHOWN: &str = "_NET_CLIENT_LIST_STACKING";

    /// Whose balloon it is, and what a click on it does, without a shown window of its app and with one
    /// (another app's windows are neither).
    #[test]
    fn a_balloon_is_of_its_clients_app_and_a_click_on_it_brings_that_app_up() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let (icon, other) = (TestIcon::dock(&xvfb), xvfb.connect());
        let root = other.setup().roots[0].root;
        let atom = |name: &str| {
            let atom = other.intern_atom(false, name.as_bytes()).unwrap();
            atom.reply().unwrap().atom
        };
        let window = |conn: &RustConnection, class: &[u8]| {
            let (w, aux) = (conn.generate_id().unwrap(), CreateWindowAux::new());
            let io = WindowClass::INPUT_OUTPUT;
            conn.create_window(0, w, root, 0, 0, 9, 9, 0, io, 0, &aux)
                .unwrap();
            let string = AtomEnum::STRING;
            conn.change_property8(PropMode::REPLACE, w, AtomEnum::WM_CLASS, string, class)
                .unwrap();
            conn.sync().unwrap();
            w
        };
        let name = |s: &str| (s.to_string(), s.to_uppercase());
        icon.class(b"icon\0ICON\0");
        let events = tray.events.as_ref().unwrap();
        let balloon = |id| {
            icon.begin(id, 4);
            icon.text(TEXT, "text");
            loop {
                let event = events.recv_timeout(PATIENCE).expect("the balloon");
                if let Event::Notify {
                    container,
                    classes,
                    shown,
                    ..
                } = event
                {
                    return (container, classes, shown);
                }
            }
        };
        assert_eq!(balloon(1).1, [name("icon")]);
        let hidden = window(&icon.conn, b"hidden\0HIDDEN\0");
        let shown = window(&icon.conn, b"shown\0SHOWN\0");
        window(&icon.conn, b"above\0ABOVE\0");
        let foreign = window(&other, b"other\0OTHER\0");
        let all = ["above", "shown", "hidden", "icon"].map(name);
        assert_eq!(balloon(2).1, all, "nothing is shown");

        // a click without a window that is shown is one on the icon (which goes to the pointer for it), with
        // one it activates the topmost of its own: which it was is seen from the root window
        let aux = x11rb::protocol::xproto::ChangeWindowAttributesAux::new();
        let aux = aux.event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
        other.change_window_attributes(root, &aux).unwrap();
        let list = |windows: &[u32]| {
            let window = AtomEnum::WINDOW;
            other
                .change_property32(PropMode::REPLACE, root, atom(SHOWN), window, windows)
                .unwrap();
            other.sync().unwrap();
        };
        let ask = atom("_NET_ACTIVE_WINDOW");
        let click = |container| {
            let client = icon.client();
            let open = Command::Open { container, client };
            while other.poll_for_event().unwrap().is_some() {} // (of the click before)
            tray.commands.send(open).unwrap();
            let since = Instant::now();
            loop {
                assert!(since.elapsed() < PATIENCE, "nothing came of the click");
                match other.poll_for_event().unwrap() {
                    Some(XEvent::ConfigureNotify(e)) if e.window == container => return "the icon",
                    Some(XEvent::ClientMessage(e)) if e.type_ == ask => {
                        assert_eq!(e.window, shown);
                        return "the window";
                    }
                    Some(_) => {}
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        };
        list(&[hidden, shown, foreign]);
        let (container, classes, of_shown) = balloon(3);
        assert_eq!(classes[..2], ["shown", "hidden"].map(name));
        assert_eq!(of_shown, 2);
        assert_eq!(click(container), "the window");
        // (had the icon been clicked as well, this would find it: it has not left its place before)
        assert_eq!(click(container), "the window");
        list(&[foreign]);
        assert_eq!(click(container), "the icon");
        // the icon is gone, and the window is still there
        icon.conn.destroy_window(icon.window).unwrap();
        icon.conn.sync().unwrap();
        tray.undocked();
        list(&[hidden, shown, foreign]);
        assert_eq!(click(container), "the window");
    }

    /// Waits until the desktop is told that an X client that sent balloons has ended.
    fn ended(tray: &Tray) -> u32 {
        loop {
            let event = tray.events.as_ref().unwrap().recv_timeout(PATIENCE);
            if let Event::Ended { client } = event.expect("the end of an app") {
                return client;
            }
        }
    }

    #[test]
    fn the_end_of_an_app_that_sent_balloons_is_told() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let [quiet, one, two] = [(); 3].map(|()| TestIcon::dock(&xvfb));
        for icon in [&one, &two] {
            icon.begin(1, 4);
            icon.text(TEXT, "text");
            tray.balloon();
        }
        let clients = [one.client(), two.client()];
        drop(quiet);
        drop(one);
        assert_eq!(ended(&tray), clients[0]);
        // the X server ends, and with it all that are left
        drop(xvfb);
        assert_eq!(ended(&tray), clients[1]);
    }

    /// An app that runs on without its icon has not ended; when it does, no icon tells.
    #[test]
    fn the_end_of_an_app_without_an_icon_is_looked_for() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::polls_after(&xvfb, Duration::ZERO);
        let icon = TestIcon::dock(&xvfb);
        icon.begin(1, 4);
        icon.text(TEXT, "text");
        tray.balloon();
        icon.conn.destroy_window(icon.window).unwrap();
        icon.conn.flush().unwrap();
        tray.undocked();
        std::thread::sleep(POLL * 2);
        let early: Vec<Event> = tray.events.as_ref().unwrap().try_iter().collect();
        assert!(early.is_empty(), "the app still runs: {early:?}");
        let client = icon.client();
        drop(icon);
        assert_eq!(ended(&tray), client);
    }

    /// The X server gives the number of an app that has ended to the next that connects, which can be before the
    /// tray looks: that one's process is another.
    #[cfg(feature = "gnome")]
    #[test]
    fn an_app_with_the_number_of_one_that_ended_is_not_that_one() {
        use crate::xvfb::tray::notify::connect_apart;
        use x11rb::rust_connection::DefaultStream;
        use zbus::address::transport::UnixSocket;
        for has_a_balloon in [false, true] {
            let Some(xvfb) = TestXvfb::start() else {
                return;
            };
            let tray = Tray::start(&xvfb);
            let icon = TestIcon::dock(&xvfb);
            icon.begin(1, 4);
            icon.text(TEXT, "text");
            tray.balloon();
            icon.conn.destroy_window(icon.window).unwrap();
            icon.conn.flush().unwrap();
            tray.undocked();
            // (once this one is there, the tray has looked who has ended)
            let quiet = TestIcon::dock(&xvfb);
            tray.told(false);
            let number = icon.client();
            drop(icon);
            // (the X server hears of that end a little later: those that come too early keep their numbers)
            let (since, mut early) = (Instant::now(), Vec::new());
            let socket = format!("/tmp/.X11-unix/X{}", xvfb.display.trim_start_matches(':'));
            let socket = UnixSocket::File(socket.into());
            let (conn, _process) = loop {
                let (stream, process) = connect_apart(&socket).unwrap();
                let (stream, _) = DefaultStream::from_unix_stream(stream).unwrap();
                let conn = RustConnection::connect_to_stream(stream, 0).unwrap();
                if conn.setup().resource_id_base == number {
                    break (conn, process);
                }
                early.push(conn);
                assert!(since.elapsed() < PATIENCE, "{number:#x} is not free");
                std::thread::sleep(Duration::from_millis(5));
            };
            let new = TestIcon::on(conn, false);
            new.request_dock();
            if has_a_balloon {
                new.begin(1, 4);
                new.text(TEXT, "text");
            } else {
                drop(quiet); // (the tray looks when an icon goes)
            }
            assert_eq!(ended(&tray), number);
            if has_a_balloon {
                assert_eq!(tray.balloon().0, 1, "its own comes after that");
            }
        }
    }

    /// A click without a position goes to the desktop's pointer. The icon's container is below everything
    /// else as soon as the click is made, and stays where it was made until the app has opened its menu there.
    #[test]
    fn a_clicked_icon_goes_back_to_its_place() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let (icon, other) = (TestIcon::dock(&xvfb), xvfb.connect());
        let container = tray.told(false);
        let root = other.setup().roots[0].root;
        let above = other.generate_id().unwrap();
        let io = WindowClass::INPUT_OUTPUT;
        other
            .create_window(
                0,
                above,
                root,
                0,
                0,
                9,
                9,
                0,
                io,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        let aux = x11rb::protocol::xproto::ChangeWindowAttributesAux::new();
        let aux = aux.event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
        other.change_window_attributes(root, &aux).unwrap();
        other.sync().unwrap();
        let commands: [fn(u32) -> Command; 3] = [
            |container| Command::Click {
                container,
                button: 1,
                x: None,
                y: None,
            },
            |container| Command::Scroll {
                container,
                steps: 120,
                horizontal: false,
                x: None,
                y: None,
            },
            |container| Command::Click {
                container,
                button: 1,
                x: Some(100),
                y: Some(50),
            },
        ];
        for command in commands {
            let command = command(container);
            tray.commands.send(command).unwrap();
            let since = Instant::now();
            let mut places: Vec<((i16, i16), u32, Duration)> = Vec::new();
            while places.last().is_none_or(|(at, ..)| *at != PARK) {
                assert!(since.elapsed() < PATIENCE, "{command:?}: {places:?}");
                match other.poll_for_event().unwrap() {
                    Some(XEvent::ConfigureNotify(e)) if e.window == container => {
                        places.push(((e.x, e.y), e.above_sibling, since.elapsed()));
                    }
                    Some(_) => {}
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            let [raised, lowered, back] = places[..] else {
                panic!("{command:?}: {places:?}");
            };
            assert_ne!(raised.1, x11rb::NONE, "{command:?}: over the others");
            assert_eq!(
                (lowered.0, lowered.1),
                (raised.0, x11rb::NONE),
                "{command:?}"
            );
            assert!(
                back.2 - lowered.2 > Duration::from_secs(1),
                "{command:?}: {places:?}"
            );
            assert_eq!(back.1, x11rb::NONE, "{command:?}");
        }
        drop(icon);
    }

    /// The pointer is out of a clicked icon at once, also with no window over the icon's place.
    #[test]
    fn a_clicked_icon_hears_the_pointer_leave_at_once() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let icon = TestIcon::dock(&xvfb);
        let container = tray.told(false);
        let root = icon.conn.setup().roots[0].root;
        for (window, mask) in [
            (
                icon.window,
                EventMask::BUTTON_PRESS | EventMask::LEAVE_WINDOW,
            ),
            (root, EventMask::SUBSTRUCTURE_NOTIFY),
        ] {
            let aux = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask);
            icon.conn.change_window_attributes(window, &aux).unwrap();
        }
        icon.conn.sync().unwrap();
        for _ in 0..2 {
            let click = Command::Click {
                container,
                button: 1,
                x: Some(100),
                y: Some(50),
            };
            tray.commands.send(click).unwrap();
            let (since, mut heard) = (Instant::now(), Vec::new());
            while heard.last() != Some(&"back in its place") {
                assert!(since.elapsed() < PATIENCE, "{heard:?}");
                match icon.conn.poll_for_event().unwrap() {
                    Some(XEvent::ButtonPress(_)) => heard.push("pressed"),
                    Some(XEvent::LeaveNotify(_)) => heard.push("left"),
                    Some(XEvent::ConfigureNotify(e))
                        if e.window == container && (e.x, e.y) == PARK =>
                    {
                        heard.push("back in its place");
                    }
                    Some(_) => {}
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            assert_eq!(heard, ["pressed", "left", "back in its place"]);
        }
    }

    #[test]
    fn text_sent_with_the_opcode_type_is_still_text() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let tray = Tray::start(&xvfb);
        let icon = TestIcon::dock(&xvfb);
        icon.begin(1, 28);
        icon.text("_NET_SYSTEM_TRAY_OPCODE", "hello world, how are you the");
        let text = "hello world, how are you the".to_string();
        assert_eq!(tray.balloon(), (1, Some(text)));
    }

    #[test]
    fn an_animated_icon_is_read_once_per_interval_and_its_last_drawing_is_shown() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let start = Instant::now();
        let tray = Tray::start(&xvfb);
        let icon = TestIcon::dock(&xvfb);
        tray.shows(0);
        let animation = Instant::now();
        let mut drawn = 0;
        while animation.elapsed() < Duration::from_millis(1500) {
            drawn += 1;
            icon.paint(drawn);
            std::thread::sleep(Duration::from_millis(1));
        }
        let looks = tray.shows(drawn);
        let intervals = |t: Duration| t.as_millis().div_ceil(READ_INTERVAL.as_millis()) as usize;
        let most = intervals(animation.elapsed()) + 1;
        assert!(
            (3..=most).contains(&looks),
            "{looks} looks of {drawn} drawings, at most {most}"
        );
        // the drawings in between wake nothing: a turn for a read, one for the drawing that came after it,
        // and one per IDLE without either
        let turns = tray.stop();
        let most = 3 * intervals(start.elapsed()) + 20;
        assert!(
            turns <= most,
            "{turns} turns for {drawn} drawings, at most {most}"
        );
    }

    #[test]
    fn the_tray_sleeps_until_the_next_icon_is_due() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let mut m = connect(xvfb.display.trim_start_matches(':').parse().unwrap());
        let now = Instant::now() + Duration::from_secs(10);
        let ms = Duration::from_millis;
        assert_eq!(m.sleep(now), IDLE);
        // two icons whose pixels were read 40 and 70 ms ago, and drew since
        m.read.insert(1, now - ms(40));
        m.read.insert(2, now - ms(70));
        assert_eq!(m.sleep(now), IDLE, "nothing is held back");
        m.pending = vec![1, 2];
        assert_eq!(m.sleep(now), ms(30));
        assert_eq!(m.sleep(now + ms(200)), Duration::ZERO);
    }

    #[test]
    fn a_click_without_a_position_leaves_the_x_pointer_where_the_desktops_is() {
        use x11rb::protocol::Event as XEvent;
        // the menu's Open, Menu and Middle click, a notification's click and a wheel without a position: the
        // icon's middle goes under the desktop's pointer. With its corner there, the X pointer stayed half an
        // icon beside the desktop's, and the next click without a motion landed there
        // (the scale is process-wide)
        let _one = crate::xvfb::tray::TEST_BASE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let mut tray = connect(xvfb.display.trim_start_matches(':').parse().unwrap());
        tray.desktop_pointer = || (200, 150);
        tray.take_selection().unwrap();
        let icon = TestIcon::dock(&xvfb);
        let mask = EventMask::BUTTON_PRESS;
        let aux = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask);
        icon.conn
            .change_window_attributes(icon.window, &aux)
            .unwrap();
        icon.conn.sync().unwrap();
        let (_tx, commands) = channel();
        let end = Instant::now() + PATIENCE;
        while tray.icons.is_empty() && Instant::now() < end {
            tray.pump(&commands).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        let container = tray.icons[&icon.window].container;
        let (mx, my) = clicks::target(tray.icons[&icon.window].size);
        assert!(mx > 0 && my > 0, "the click is inside the icon");
        // (no client of this test is one of the desktop's: Open is a click)
        let client = icon.client();
        let click = |button| Command::Click {
            container,
            button,
            x: None,
            y: None,
        };
        let wheel = Command::Scroll {
            container,
            steps: 1,
            horizontal: false,
            x: None,
            y: None,
        };
        for (command, button) in [
            (click(1), 1),
            (click(3), 3),
            (wheel, 5),
            (Command::Open { container, client }, 1),
        ] {
            let (x, y) = tray.pointer();
            tray.command(command).unwrap();
            tray.conn.sync().unwrap();
            let pointer = tray.conn.query_pointer(tray.root).unwrap().reply().unwrap();
            assert_eq!(
                (i32::from(pointer.root_x), i32::from(pointer.root_y)),
                (x, y),
                "{command:?}: the X pointer is the desktop's"
            );
            icon.conn.sync().unwrap();
            let mut presses = Vec::new();
            while let Some(event) = icon.conn.poll_for_event().unwrap() {
                if let XEvent::ButtonPress(e) = event {
                    presses.push((e.detail, e.event_x, e.event_y));
                }
            }
            assert_eq!(
                presses,
                [(button, mx, my)],
                "{command:?}: in the icon's middle"
            );
        }
    }

    #[test]
    fn a_click_reaches_its_icon_while_the_desktops_pointer_is_off_the_shown_windows() {
        use x11rb::protocol::Event as XEvent;
        use x11rb::protocol::xinput::ConnectionExt as _;
        use x11rb::protocol::xproto::{
            ClientMessageEvent, CreateWindowAux, EventMask, WindowClass,
        };
        // the usual case: the status icon is in the desktop's top bar. On
        // -engine xwayland the Wayland seat has left the X screen then, and
        // Xwayland has the X pointer on the root whatever moves it. The icon
        // gets the click, the window below the point gets nothing, and the
        // pointer is off every window again
        // (the tray's connection base is process-wide: no other test's while
        // this one runs, and a number no client of theirs has, see `pad`.
        // So is its scale, which other tests change: the click is over the
        // window below at each, 1 to 4)
        let _one = crate::xvfb::tray::TEST_BASE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let engines = [
            TestXvfb::start().map(|x| (x, None)),
            TestXvfb::start_xwayland_showwindows().map(|(x, n)| (x, Some(n))),
        ];
        for (x, seat) in engines.into_iter().flatten() {
            let c = x.connect();
            c.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
            let master = crate::xvfb::reverse::create_master(&c).unwrap().pointer;
            let root = c.setup().roots[0].root;
            let seat = seat.map(|n| {
                assert_eq!(crate::xvfb::seatwiring::wire(&c, n, master), 0, "wired");
                let seat = x.seat().expect("the compositor's seat");
                seat.set_wired(true);
                seat.leave();
                assert!(seat.barrier(Duration::from_secs(10)));
                seat
            });
            let mask = EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::ENTER_WINDOW
                | EventMask::LEAVE_WINDOW;
            let window = |x: i16, y: i16, w: u16, h: u16| {
                let id = c.generate_id().unwrap();
                c.create_window(
                    0,
                    id,
                    root,
                    x,
                    y,
                    w,
                    h,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new().event_mask(mask),
                )
                .unwrap();
                id
            };
            let (below, icon) = (window(50, 50, 200, 200), window(0, 0, 22, 22));
            let nudge = window(300, 300, 5, 5);
            c.map_window(below).unwrap();
            // (off the window below: the stock engine's pointer starts at the
            // screen's centre)
            c.sync().unwrap();
            while c.poll_for_event().unwrap().is_some() {}
            let auth = Auth {
                cookie: [0; 16],
                file: std::path::PathBuf::from("/nonexistent/Xauthority"),
            };
            let display = x.display.trim_start_matches(':').parse().unwrap();
            let pad: Vec<_> = (0..24).map(|_| x.connect()).collect();
            let mut tray = Manager::connect(display, &auth, 0, Some(master)).unwrap();
            crate::xvfb::tray::set_connection_base(0);
            drop(pad);
            tray.seat = seat.clone();
            tray.take_selection().unwrap();
            c.send_event(
                false,
                tray.window,
                EventMask::NO_EVENT,
                ClientMessageEvent::new(
                    32,
                    tray.window,
                    tray.atoms.opcode,
                    [x11rb::CURRENT_TIME, REQUEST_DOCK, icon, 0, 0],
                ),
            )
            .unwrap();
            c.sync().unwrap();
            let (_tx, commands) = channel();
            let end = Instant::now() + Duration::from_secs(10);
            while tray.icons.is_empty() && Instant::now() < end {
                tray.pump(&commands).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            let container = tray.icons[&icon].container;
            for round in 0..2 {
                if let Some(seat) = &seat {
                    // the desktop's pointer was on the window below and left it
                    seat.enter(200.0, 200.0);
                    seat.motion(1, 200.0, 200.0);
                    seat.frame();
                    seat.leave();
                    assert!(seat.barrier(Duration::from_secs(10)));
                    // (Xwayland looks where its pointer is then)
                    c.map_window(nudge).unwrap();
                    c.unmap_window(nudge).unwrap();
                    let at = c.xinput_xi_query_pointer(root, master).unwrap();
                    assert_eq!(at.reply().unwrap().child, 0, "off every window");
                    while c.poll_for_event().unwrap().is_some() {}
                }
                tray.command(Command::Click {
                    container,
                    button: 1,
                    x: Some(60),
                    y: Some(60),
                })
                .unwrap();
                tray.conn.sync().unwrap();
                c.sync().unwrap();
                let (mut clicks, mut others) = (Vec::new(), Vec::new());
                while let Some(ev) = c.poll_for_event().unwrap() {
                    match ev {
                        XEvent::ButtonPress(e) if e.event == icon => clicks.push("press"),
                        XEvent::ButtonRelease(e) if e.event == icon => clicks.push("release"),
                        XEvent::EnterNotify(e) if e.event == below => others.push("enter"),
                        XEvent::ButtonPress(e) if e.event == below => others.push("press"),
                        _ => {}
                    }
                }
                let on = if seat.is_some() { "seat" } else { "stock" };
                assert_eq!(clicks, ["press", "release"], "{on}, click {round}");
                if seat.is_some() {
                    assert_eq!(others, [""; 0], "the window below, click {round}");
                    let at = c.xinput_xi_query_pointer(root, master).unwrap();
                    assert_eq!(at.reply().unwrap().child, 0, "off every window again");
                }
            }
        }
    }
}
