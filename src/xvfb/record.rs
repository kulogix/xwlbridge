//! Who holds which key or button down, per X client, from the XTest requests
//! themselves (RECORD extension), so that whatever a client leaves held when it
//! goes away can be released — and only that: a key another live client still
//! holds stays down, as with the built-in engine's per-client accounting.
//!
//! Xorg merges every client's XTest into one device and keeps it pressed when
//! the client that pressed it disconnects. A client can come and go in a few
//! milliseconds (`xdotool keydown a` does), far faster than anything could
//! poll for, so this listens on RECORD's own connection, which reports each
//! request with the client that made it and each client's death, in order.
//!
//! What a departed client held goes as the built-in engine's would (see
//! crate::bridge::input): released at once, unless the client was a one-shot
//! injector ([`ONE_SHOT`]: `xdotool keydown shift` then `xdotool key 8`, or
//! RustDesk's connection per key), whose holds linger for a later client to
//! use and release ([`linger_due`]), or `-xtestpersist` keeps them all until
//! some client releases them. The agent releases what is due
//! ([`Holds::expire`]), as XTest input of its own.
//!
//! The same context reports which clients read the root window's pixels
//! (`GetImage`, `ShmGetImage`): a client that polls the screen without a
//! DAMAGE object (xwd, import, scrot, ffmpeg's x11grab, x11vnc -noxdamage) is
//! watching it too. (`CopyArea` from the root would count as well, but every
//! toolkit draws with it, and nothing that captures the screen uses it.)
//!
//! And it says whose each injected event is (see [`attrib`](super::attrib)):
//! every FakeInput goes into the agent's ledger with its client's class, and
//! the agent's own NoOperation requests come back as markers, so the agent
//! knows when everything before one has arrived.
//!
//! And who connects: a client connecting while capture is stopped starts it
//! at once (`-coldconnect start`), so one that reads a moment later gets the
//! desktop; and who leaves after reading the screen, which keeps capture up a
//! while (`-linger`) for the next one-shot screenshot.
//!
//! And whose pointer grabs confine the pointer to a window (core
//! `GrabPointer`/`UngrabPointer`): the -showwindows thread locks the desktop's
//! pointer for relative motion while the cursor is hidden and one is held
//! (SDL2's relative mouse mode; GTK 4's XI2 grabs have no confine-to and do
//! not count), see [`confining_grab`].
//!
//! And what the clients ask of the window manager (grabs, warps, the
//! drag-and-drop messages they send each other, cursor hiding, screen-saver
//! suspension), with the replies to their grabs, as facts for the
//! -showwindows thread: see [`wmfacts`](super::wmfacts). It is all one
//! context ([`ranges`]), whose shape Xorg's limits decide
//! ([`xorg_intervals`]).

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::record::{self, ConnectionExt as _, ExtRange, Range, Range8, Range16};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use super::attrib::{self, Class, Fake, Ledger, Rules, Who};
use super::motion::{Motion, MotionLog};
use super::wmfacts::{
    self, CHANGE_ACTIVE_POINTER_GRAB, CREATE_WINDOW, FORCE_SCREEN_SAVER, GRAB_BUTTON,
    GRAB_KEYBOARD, GRAB_POINTER, SCREEN_SAVER_SUSPEND, SEND_EVENT, SET_INPUT_FOCUS, UNGRAB_KEY,
    UNGRAB_POINTER, WARP_POINTER, XFIXES_HIDE_CURSOR, XFIXES_SHOW_CURSOR, XI_GRAB_DEVICE,
    XI_PASSIVE_GRAB_DEVICE, XI_PASSIVE_UNGRAB_DEVICE, XI_SET_CLIENT_POINTER, XI_UNGRAB_DEVICE,
    XI_WARP_POINTER, XKB_SELECT_EVENTS,
};
use crate::bridge::input::{
    BUTTON_PRESS, BUTTON_RELEASE, InputPolicy, KEY_PRESS, KEY_RELEASE, MOTION_NOTIFY, ONE_SHOT,
    linger_due,
};

/// XTest's FakeInput minor opcode.
const FAKE_INPUT: u8 = 2;
/// The core request that reads a drawable's pixels.
const GET_IMAGE: u8 = 73;
/// MIT-SHM's ShmGetImage minor opcode.
const SHM_GET_IMAGE: u8 = 4;
/// The core NoOperation request: the agent's marker (see `attrib`).
const NO_OPERATION: u8 = 127;

/// RECORD's reply categories (the protocol numbers them; x11rb has no names).
pub(super) const FROM_SERVER: u8 = 0;
pub(super) const FROM_CLIENT: u8 = 1;
pub(super) const CLIENT_STARTED: u8 = 2;
pub(super) const CLIENT_DIED: u8 = 3;
pub(super) const START_OF_DATA: u8 = 4;

/// An input event to inject to undo what a departed client left held:
/// (`KEY_RELEASE` or `BUTTON_RELEASE`, keycode or button).
pub type Release = (u8, u8);

#[derive(Default)]
struct Held {
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
}

/// Who holds what: live clients, and what departed ones left down. Shared by
/// the RECORD thread, which follows the clients, and the agent, which
/// releases what is due.
pub struct Holds {
    /// Clients that have pressed something, until they die (resource bases
    /// are reused only after that).
    clients: HashMap<u32, Held>,
    /// When each live client connected (clients already there when RECORD
    /// started have none, and count as long-lived).
    started: HashMap<u32, Instant>,
    /// What departed clients left down that nobody has released yet (a
    /// [`Release`] undoes it), and when its last holder left. One entry per
    /// key or button, however many clients come and go.
    orphans: HashMap<Release, Instant>,
    /// When a client other than the agent last sent XTest input.
    active: Instant,
    persist: bool,
    linger: Duration,
    /// The agent's resource base: its own releases are no client's input.
    agent: u32,
}

impl Holds {
    pub fn new(policy: &InputPolicy, agent: u32) -> Holds {
        Holds {
            clients: HashMap::new(),
            started: HashMap::new(),
            orphans: HashMap::new(),
            active: Instant::now(),
            persist: policy.persist,
            linger: policy.linger,
            agent,
        }
    }

    /// A client with resource base `client` connected at `now`.
    fn started(&mut self, client: u32, now: Instant) {
        self.started.insert(client, now);
    }

    /// A FakeInput request from the client with resource base `client`, seen
    /// at `now`.
    fn input(&mut self, client: u32, type_: u8, detail: u8, now: Instant) {
        if client != self.agent {
            self.active = now;
        }
        match type_ {
            KEY_PRESS | BUTTON_PRESS => {
                let held = self.clients.entry(client).or_default();
                if type_ == KEY_PRESS {
                    held.keys.insert(detail);
                } else {
                    held.buttons.insert(detail);
                }
            }
            // X has one state per key: a release from anyone releases it, so
            // nobody holds it any more
            KEY_RELEASE => {
                self.clients.values_mut().for_each(|h| {
                    h.keys.remove(&detail);
                });
                self.orphans.remove(&(KEY_RELEASE, detail));
            }
            BUTTON_RELEASE => {
                self.clients.values_mut().for_each(|h| {
                    h.buttons.remove(&detail);
                });
                self.orphans.remove(&(BUTTON_RELEASE, detail));
            }
            _ => {}
        }
    }

    /// Whether a live client holds what `r` releases.
    fn live(&self, (type_, detail): Release) -> bool {
        self.clients.values().any(|h| {
            if type_ == KEY_RELEASE {
                h.keys.contains(&detail)
            } else {
                h.buttons.contains(&detail)
            }
        })
    }

    /// The client went away at `now`: `None` if it held nothing, else what
    /// to release at once (possibly nothing). Its holds become orphans if they
    /// linger or persist; otherwise what nobody else holds goes up (another
    /// client, or an orphan, holding a key keeps it down: X keeps one state
    /// per key, which goes up with its last holder).
    fn died(&mut self, client: u32, now: Instant) -> Option<Vec<Release>> {
        let started = self.started.remove(&client);
        let held = self.clients.remove(&client)?;
        if held.keys.is_empty() && held.buttons.is_empty() {
            return None;
        }
        let lived = started.map(|t| now.saturating_duration_since(t));
        let one_shot = lived.is_some_and(|l| l < ONE_SHOT);
        let keep = self.persist || (!self.linger.is_zero() && one_shot);
        if keep && !self.persist {
            crate::vlog!(
                "xvfb: one-shot X client {client:#x} left after {} ms: its {} key(s)/button(s) stay down \
                 for another client to release",
                lived.unwrap_or_default().as_millis(),
                held.keys.len() + held.buttons.len()
            );
        }
        let mut out = Vec::new();
        let keys = held.keys.into_iter().map(|k| (KEY_RELEASE, k));
        let buttons = held.buttons.into_iter().map(|b| (BUTTON_RELEASE, b));
        for r in keys.chain(buttons) {
            if keep {
                // a lingering hold another one-shot client left is renewed
                self.orphans.insert(r, now);
            } else if !self.orphans.contains_key(&r) && !self.live(r) {
                out.push(r);
            }
        }
        Some(out)
    }

    /// When a departed client's hold left at `left` is due to go up.
    fn due(&self, left: Instant) -> Option<Instant> {
        (!self.persist).then(|| linger_due(left, self.active, self.linger))
    }

    /// Ends the lingering holds due by `now`, returning those to release:
    /// the ones no live client holds too.
    pub fn expire(&mut self, now: Instant) -> Vec<Release> {
        let due: Vec<Release> = self
            .orphans
            .iter()
            .filter(|&(_, &left)| self.due(left).is_some_and(|d| now >= d))
            .map(|(&r, _)| r)
            .collect();
        for r in &due {
            self.orphans.remove(r);
        }
        let mut out: Vec<Release> = due.into_iter().filter(|&r| !self.live(r)).collect();
        out.sort_unstable();
        out
    }

    /// When the next lingering hold is due to go up, if any lingers.
    pub fn next_due(&self) -> Option<Instant> {
        self.orphans
            .values()
            .filter_map(|&left| self.due(left))
            .min()
    }

    /// How many departed clients' holds are down (lingering or persisting).
    #[cfg(test)]
    fn orphans(&self) -> usize {
        self.orphans.len()
    }
}

/// Locks the shared [`Holds`] (the state is plain sets: a panic elsewhere
/// leaves nothing half-done that matters).
pub fn lock(holds: &Mutex<Holds>) -> std::sync::MutexGuard<'_, Holds> {
    holds.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Which clients hold a core pointer grab that confines the pointer to a
/// window (its confine-to window, and the request's time), from the clients'
/// `GrabPointer` and `UngrabPointer` requests, one entry per client. A grab
/// the X server ended by itself goes when the -showwindows thread finds that
/// out ([`confining_grab_over`]). Shared with the
/// -showwindows thread, which locks the desktop's pointer for relative motion
/// while the cursor is hidden and one is held (SDL2's relative mouse mode): a
/// grab without confine-to (GTK 4's XI2 grabs, a pop-up grab) does not count,
/// and with no RECORD thread none is ever seen, so no grab triggers the lock.
/// One RECORD thread at a time runs, and one starts and ends with the map
/// cleared (grabs seen before it started, or after it stopped, are none of
/// its business).
static CONFINES: LazyLock<Mutex<HashMap<u32, Confine>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A confining grab's confine-to window and the X server's time of its request.
type Confine = (u32, u32);

fn confines() -> std::sync::MutexGuard<'static, HashMap<u32, Confine>> {
    CONFINES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether some client holds a pointer grab that confines the pointer to a
/// window: the -showwindows relative-mode trigger, together with a hidden
/// cursor.
pub fn confining_grab() -> bool {
    #[cfg(test)]
    if let Some(held) = THREADS_GRAB.with(std::cell::Cell::get) {
        return held;
    }
    !confines().is_empty()
}

#[cfg(test)]
thread_local! {
    /// Tests only: whether a client holds a confining grab as far as this
    /// thread knows; None: it reads the process-wide grab state.
    /// The tests run in parallel in one process, and one that records a
    /// client's confining grab (or sets the state itself) would make every
    /// hidden-cursor bed test running at that moment lock the desktop's
    /// pointer; a test that is about the shared state opts in
    /// ([`read_shared_grabs`]), and one that needs a grab has its own
    /// ([`with_confining_grab`]).
    static THREADS_GRAB: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(Some(false)) };
}

/// Tests only: this thread reads the process-wide grab state (see
/// `THREADS_GRAB`).
#[cfg(test)]
pub fn read_shared_grabs() {
    THREADS_GRAB.with(|c| c.set(None));
}

/// Tests only: `f`, while a client holds a confining grab as far as this
/// thread knows (see `THREADS_GRAB`).
#[cfg(test)]
pub fn with_confining_grab<T>(f: impl FnOnce() -> T) -> T {
    let before = THREADS_GRAB.with(|c| c.replace(Some(true)));
    let out = f();
    THREADS_GRAB.with(|c| c.set(before));
    out
}

/// Forgets every client's grab, at the start and end of a RECORD thread's
/// run (see [`CONFINES`]).
pub fn clear_grabs() {
    confines().clear();
}

/// A client's `GrabPointer` request: it now holds a grab that confines the
/// pointer to `confine` — or holds none, when `confine` is 0 (None): a grab
/// without confine-to (a pop-up grab), or a grab that failed (RECORD sees
/// the request, not its reply), replaces a held one either way.
fn grab_seen(confines: &mut HashMap<u32, Confine>, client: u32, confine: u32, time: u32) {
    if confine != 0 {
        confines.insert(client, (confine, time));
    } else {
        confines.remove(&client);
    }
}

/// The client's `UngrabPointer` request, or the client itself (a grab ends
/// when its client does): it holds no confining grab.
fn grab_gone(confines: &mut HashMap<u32, Confine>, client: u32) {
    confines.remove(&client);
}

/// The X server ended the confining grab `client` asked for at `time`: it
/// holds none, unless it has asked for another since.
pub fn confining_grab_over(client: u32, time: u32) {
    let mut confines = confines();
    if confines.get(&client).is_some_and(|c| c.1 == time) {
        grab_gone(&mut confines, client);
    }
}

/// Tests only: held while a test puts a grab into the process-wide state or
/// looks at the whole of it.
#[cfg(test)]
pub fn shared_grabs_test() -> std::sync::MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub fn grab_seen_for_test(client: u32, confine: u32, time: u32) {
    grab_seen(&mut confines(), client, confine, time);
}

#[cfg(test)]
pub fn grab_seen_of(client: u32) -> bool {
    confines().contains_key(&client)
}

/// Where root reads are reported: milliseconds on [`super::now_ms`]'s clock
/// of the last one by a client other than the agent (0: none yet).
pub struct RootReads {
    pub root: u32,
    pub agent_base: u32,
    pub last_ms: Arc<AtomicU64>,
    /// For starting capture when a client connects, and keeping it up after
    /// a one-shot client left.
    pub framebuffer: Arc<crate::bridge::capture::Framebuffer>,
    /// `-coldconnect start`.
    pub prefetch: bool,
    /// Set while a client of our own (xkbcomp) runs: its connection starts
    /// nothing.
    pub ours_running: &'static AtomicBool,
}

/// What the RECORD thread needs to say whose input is whose.
pub struct Attrib {
    pub ledger: Arc<Ledger>,
    pub rules: Rules,
    /// The agent's own connection (its releases, and its markers).
    pub agent_base: u32,
    /// A connection of the thread's own for X-Resource lookups (RECORD's is
    /// busy), connected like the agent's.
    pub lookup: Option<RustConnection>,
    /// The reverse master pointer under -showwindows, which that connection
    /// gives a client that asks for its keyboard's state
    /// (`wmfacts::Reader::asking`).
    pub reverse: Option<u16>,
}

/// Classifies clients by their program, once each.
struct Classifier {
    conn: Option<RustConnection>,
    rules: Rules,
    agent_base: u32,
    known: HashMap<u32, Arc<Who>>,
    /// Shared with the -showwindows thread.
    programs: Arc<attrib::Programs>,
}

impl Classifier {
    fn new(a: Attrib) -> Classifier {
        let conn = a.lookup.filter(|c| {
            x11rb::protocol::res::query_version(c, 1, 2)
                .ok()
                .and_then(|r| r.reply().ok())
                .is_some()
        });
        if let (Some(c), Some(_)) = (&conn, a.reverse) {
            // (known by the time the first client is to be adopted)
            let _ = c.extension_information(xinput::X11_EXTENSION_NAME);
        }
        if conn.is_none() {
            crate::warning!(
                "xvfb: can't look up X clients' programs (X-Resource 1.2); no client counts as an engine helper or a desktop driver"
            );
        }
        Classifier {
            conn,
            rules: a.rules,
            agent_base: a.agent_base,
            known: HashMap::new(),
            programs: attrib::Programs::shared(),
        }
    }

    /// The resource base of the lookup connection (0: there is none).
    fn base(&self) -> u32 {
        self.conn.as_ref().map_or(0, |c| c.setup().resource_id_base)
    }

    /// Gives the clients that asked for their keyboard's state
    /// (`wmfacts::Reader::asking`) the reverse master `pointer`, but for a
    /// desktop driver: its XTest goes to the keyboard and pointer it has, and
    /// a VNC viewer's input would go to the shown windows' ones, which is
    /// where the desktop's own ends, and never reach the desktop. (RealVNC's
    /// vncagent asks for that state, and has only override-redirect windows;
    /// it asks before it has one.)
    fn adopt_asking(&mut self, facts: &mut wmfacts::Reader, pointer: Option<u16>) {
        for (client, w) in facts.asking() {
            let who = self.who(client);
            if who.class == Class::Driver && self.rules.names_driver(&who.program) {
                crate::vlog!(
                    "xvfb: X client {client:#x} ({}) asks for its keyboard's state, and keeps the core \
                     keyboard: it drives the desktop",
                    who.name
                );
                continue;
            }
            self.adopt(w, pointer);
        }
    }

    /// Gives the client of `w` the reverse master `pointer`. Not waited for;
    /// a window that has gone is no matter.
    fn adopt(&self, w: u32, pointer: Option<u16>) {
        if let (Some(c), Some(pointer)) = (&self.conn, pointer)
            && let Ok(set) = c.xinput_xi_set_client_pointer(w, pointer)
        {
            set.ignore_error();
            let _ = c.flush();
        }
    }

    fn who(&mut self, base: u32) -> Arc<Who> {
        // The tray's base is known once its thread has connected, which can
        // be after RECORD reported that connection (CLIENT_STARTED): a verdict
        // made before it is not kept.
        let tray = crate::xvfb::tray::is_tray_client(base);
        if let Some(w) = self.known.get(&base)
            && (w.class == Class::Agent || !tray)
        {
            return w.clone();
        }
        let pid = if base == self.agent_base || tray {
            None
        } else {
            self.conn.as_ref().and_then(|c| attrib::client_pid(c, base))
        };
        // The bridge's own connections are the agent's too: the tray's (its
        // clicks are the bridge's own input, never the desktop's), the
        // reverse path's, any of this process (by the pid the X server has
        // for it, known from the moment it connected).
        let who = if base == self.agent_base || tray || pid == Some(std::process::id()) {
            Who {
                base,
                class: Class::Agent,
                name: "xwlbridge".into(),
                program: String::new(),
                pid: None,
            }
        } else {
            let names = pid.map_or_else(Vec::new, |pid| self.programs.names(base, pid));
            let class = self.rules.classify(&names);
            let name = match (names.first(), pid) {
                (Some(n), Some(p)) => format!("{n}, pid {p}"),
                _ => "?".into(),
            };
            crate::vlog!("xvfb: X client {base:#x} is {name}: {class:?}");
            // all its names: an interpreter's script tells it from other
            // scripts of the same interpreter
            let program = names.join("/");
            Who {
                base,
                class,
                name,
                program,
                pid,
            }
        };
        let who = Arc::new(who);
        self.known.insert(base, who.clone());
        who
    }
}

/// Runs on its own thread, on its own connection `conn`, for the life of the
/// agent: who holds what goes to `holds`, what a departed client's leaving
/// releases at once to `tx`, root reads to `reads`, each XTest pointer move to
/// `motions` (see motion.rs), and `wake` is called after a client that held
/// something left (to release it, or to wait for its lingering holds), and on
/// a root read after a pause. Ends quietly once `stop` is set and the
/// connection is shut down (the agent stopping), or once nobody receives on
/// `tx` any more. Each injected event's request goes into `attrib`'s ledger.
// (one more argument than clippy likes since held_keys' shared `holds` met
// `attrib`'s input attribution: each is a different party's state)
#[allow(clippy::too_many_arguments)]
pub fn run(
    conn: RustConnection,
    holds: &Mutex<Holds>,
    tx: Sender<Vec<Release>>,
    reads: RootReads,
    motions: &MotionLog,
    wake: impl Fn(),
    stop: &AtomicBool,
    attrib: Attrib,
) -> Result<(), super::AnyError> {
    // what a RECORD thread of ours saw before, or a dead one left behind
    clear_grabs();
    let ext = Extensions::of(&conn)?;
    let (xtest, shm) = (ext.xtest, ext.shm);
    conn.extension_information(record::X11_EXTENSION_NAME)?
        .ok_or("no RECORD extension")?;
    record::query_version(&conn, 1, 13)?.reply()?;
    // (before the context is enabled: the connection makes no requests after)
    let messages = message_types(&conn)?;
    let ctx = create_context(&conn, &ext)?;
    let agent_base = attrib.agent_base;
    let reverse = attrib.reverse;
    let ledger = attrib.ledger.clone();
    let mut classifier = Classifier::new(attrib);
    // clients that read the root, and that injected input, until they go
    let mut active: std::collections::HashSet<u32> = Default::default();
    let mut injected: std::collections::HashSet<u32> = Default::default();
    // clients whose connection started capture (-coldconnect start), with
    // their program; and the programs whose last such connection did nothing
    let mut prefetched: HashMap<u32, (String, Option<u32>)> = HashMap::new();
    let mut idle = IdlePrograms::default();
    // what the clients ask of the window manager, for the -showwindows
    // thread (read only under -showwindows, from here on)
    let setup = conn.setup();
    let mut facts = wmfacts::Reader::new(ext.wm, messages, agent_base)
        .screen(setup.roots[0].root, setup.resource_id_mask)
        .resumed(wmfacts::followed_before())
        .adopter(classifier.base());
    let mut live: Option<wmfacts::Live> = None;
    for reply in conn.record_enable_context(ctx)? {
        let r = match reply {
            Ok(r) => r,
            Err(_) if stop.load(Ordering::Acquire) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if wmfacts::followed() {
            // the bridge's own connections ask nothing of the window manager:
            // known by the process the X server reports for them, from the
            // moment they connect (the classifier's verdict, which XTest
            // input's attribution goes by too)
            if r.category == FROM_CLIENT {
                let ours = classifier.who(r.xid_base).class == Class::Agent;
                facts.own_client(r.xid_base, ours);
            }
            facts.record(&r);
            classifier.adopt_asking(&mut facts, reverse);
            // (none come before StartOfData)
            let read = facts.take();
            if let Some(live) = &live {
                live.deliver(read);
            }
        }
        match r.category {
            // from here on every request is recorded
            START_OF_DATA => {
                live.get_or_insert_with(wmfacts::Live::start);
            }
            // -showwindows: the desktop's input on shown windows, on its own master device
            FROM_CLIENT if super::reverse::is_reverse_client(r.xid_base) => {}
            FROM_CLIENT => {
                // the client's own byte order; RECORD says whether it is not ours
                let little = cfg!(target_endian = "little") != r.client_swapped;
                let timed = r.element_header & u8::from(record::HType::FROM_CLIENT_TIME) != 0;
                let sequenced =
                    r.element_header & u8::from(record::HType::FROM_CLIENT_SEQUENCE) != 0;
                let mut read_root = false;
                let now = Instant::now();
                for_each_request(
                    &r.data,
                    little,
                    timed,
                    sequenced,
                    |op, minor, body, time, _| {
                        if op == xtest
                            && minor == FAKE_INPUT
                            && body.len() >= 2
                            && fake_delay(body, little) != 0
                        {
                            // a delayed FakeInput: the server sleeps for `time` ms
                            // and then runs the request again with no delay, which
                            // RECORD reports again, in its real place among the
                            // other clients' input; this first sight is no input
                            // yet
                        } else if op == xtest && minor == FAKE_INPUT && body.len() >= 2 {
                            if injected.insert(r.xid_base)
                                && let Some(who) = classifier.known.get(&r.xid_base)
                            {
                                idle.used(&who.program, who.pid);
                            }
                            lock(holds).input(r.xid_base, body[0], body[1], now);
                            if let Some(m) = fake_motion(body, little) {
                                motions.push(m);
                            }
                            let i16_at = |b: &[u8]| {
                                (if little {
                                    u16::from_le_bytes([b[0], b[1]])
                                } else {
                                    u16::from_be_bytes([b[0], b[1]])
                                }) as i16
                            };
                            let (x, y) = if body.len() >= 24 {
                                (i16_at(&body[20..]), i16_at(&body[22..]))
                            } else {
                                (0, 0)
                            };
                            let who = classifier.who(r.xid_base);
                            ledger.push(Fake {
                                who,
                                type_: body[0],
                                detail: body[1],
                                x,
                                y,
                                time,
                            });
                        } else if op == NO_OPERATION {
                            if r.xid_base == agent_base {
                                ledger.marker();
                            }
                        } else if op == UNGRAB_POINTER {
                            grab_gone(&mut confines(), r.xid_base);
                        } else if let Some(confine) = grab_confine(op, body, little) {
                            grab_seen(&mut confines(), r.xid_base, confine, time);
                        } else if r.xid_base != reads.agent_base
                            && reads_pixels(op, minor, shm)
                            && body.len() >= 4
                            && u32_at(&body[..4], little) == reads.root
                        {
                            read_root = true;
                        }
                    },
                );
                if read_root {
                    if active.insert(r.xid_base)
                        && let Some(who) = classifier.known.get(&r.xid_base)
                    {
                        idle.used(&who.program, who.pid);
                    }
                    let now = super::now_ms();
                    let before = reads.last_ms.swap(now, Ordering::Relaxed);
                    // tell the agent the moment a client starts reading
                    if now.saturating_sub(before) >= ROOT_READ_WAKE_MS {
                        wake();
                    }
                }
            }
            CLIENT_STARTED => {
                lock(holds).started(r.xid_base, Instant::now());
                // look it up while it is surely still there: `xdotool click 1`
                // is gone a few milliseconds after it connects
                let who = classifier.who(r.xid_base);
                // while a client of our own (xkbcomp) runs, it may be that one
                let class = if reads.ours_running.load(Ordering::Acquire) {
                    Class::Agent
                } else {
                    who.class
                };
                let cold = || reads.framebuffer.fresh.would_wait();
                match on_connect(class, reads.prefetch, cold, || {
                    idle.idle(&who.program, std::time::Instant::now())
                }) {
                    OnConnect::Nothing => {}
                    OnConnect::Keep => {
                        crate::vlog!(
                            "xvfb: client {:#x} ({}) connected; -coldconnect none starts nothing for it",
                            r.xid_base,
                            who.name
                        );
                        reads.framebuffer.fresh.set_connected(super::now_ms);
                    }
                    OnConnect::Helper => crate::vlog!(
                        "xvfb: engine helper {:#x} ({}) connected; not starting capture for it",
                        r.xid_base,
                        who.name
                    ),
                    OnConnect::Idle => crate::vlog!(
                        "xvfb: client {:#x} ({}) connected while capture is stopped; not starting it: \
                         that program started it {} times within {} s and neither read the screen nor injected input",
                        r.xid_base,
                        who.name,
                        IdlePrograms::IDLE_AFTER,
                        IdlePrograms::WINDOW.as_secs()
                    ),
                    OnConnect::Start => {
                        crate::vlog!(
                            "xvfb: client {:#x} connected while capture is stopped; starting it",
                            r.xid_base
                        );
                        reads.framebuffer.prefetch();
                        prefetched.insert(r.xid_base, (who.program.clone(), who.pid));
                    }
                }
            }
            CLIENT_DIED => {
                // a connection that started the session for nothing (a
                // poller such as xprop or xclip in a loop): see IdlePrograms
                // (seen in testing: the sharing indicator flapped for a
                // client that only polled)
                if let Some((program, pid)) = prefetched.remove(&r.xid_base)
                    && !active.contains(&r.xid_base)
                    && !injected.contains(&r.xid_base)
                {
                    idle.unused(program, pid, std::time::Instant::now());
                }
                injected.remove(&r.xid_base);
                if active.remove(&r.xid_base) && r.xid_base != reads.agent_base {
                    reads.framebuffer.note_oneshot();
                }
                let who = classifier.known.remove(&r.xid_base);
                if let Some(pid) = who.and_then(|who| who.pid) {
                    classifier.programs.gone(r.xid_base, pid);
                }
                facts.own_client(r.xid_base, false);
                // its grab went with it (see `grab_gone`)
                grab_gone(&mut confines(), r.xid_base);
                // the reverse thread's connection is gone: its X slot (and so
                // its resource base) goes to the next client, whose input must
                // count again (review F1)
                super::reverse::forget_client(r.xid_base);
                let died = lock(holds).died(r.xid_base, Instant::now());
                if let Some(released) = died {
                    if !released.is_empty() && tx.send(released).is_err() {
                        return Ok(());
                    }
                    wake();
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// What a client's connecting (RECORD's CLIENT_STARTED) does to the capture
/// session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnConnect {
    /// Nothing: the session runs already, or this connection is the bridge's
    /// own.
    Nothing,
    /// `-coldconnect none`: it starts nothing, but a session that runs or is
    /// starting for something else is not taken away just before the client's
    /// first read (see `Freshness::set_connected`). Never with `start`, where
    /// a connection does nothing to a session that runs.
    Keep,
    /// An engine helper: its input never reaches the desktop, and it is not
    /// reading yet, so there is nothing to start the session for.
    Helper,
    /// A program that keeps starting it for nothing ([`IdlePrograms`]).
    Idle,
    /// Start it: the client may be about to read the screen.
    Start,
}

/// What a client of `class` connecting does to the capture session. `start`:
/// `-coldconnect start`. `cold`: whether the session is not there yet (the
/// frame not fresh). The bridge's own connections (the agent's, the tray's,
/// the reverse path's, xkbcomp's: [`Class::Agent`]) do nothing, as none reads
/// the screen. `idle` asks [`IdlePrograms`], which counts the connection as
/// one more idle run when it says so: it is asked only for a connection that
/// would otherwise start the session.
fn on_connect(
    class: Class,
    start: bool,
    cold: impl FnOnce() -> bool,
    idle: impl FnOnce() -> bool,
) -> OnConnect {
    if class == Class::Agent {
        OnConnect::Nothing
    } else if !start {
        OnConnect::Keep
    } else if !cold() {
        OnConnect::Nothing
    } else if class == Class::Helper {
        OnConnect::Helper
    } else if idle() {
        OnConnect::Idle
    } else {
        OnConnect::Start
    }
}

/// The major opcodes of the extensions whose requests the context records.
#[derive(Clone, Copy, Debug)]
pub(super) struct Extensions {
    pub xtest: u8,
    /// Without MIT-SHM (Xvfb -noshm) there are no ShmGetImage requests to see.
    pub shm: Option<u8>,
    /// XInput, XFIXES, MIT-SCREEN-SAVER and XKEYBOARD, for the window
    /// manager's facts.
    pub wm: wmfacts::Majors,
}

impl Extensions {
    /// The engine's, as `conn` finds them; XTEST is required.
    pub(super) fn of(conn: &RustConnection) -> Result<Extensions, super::AnyError> {
        let major = |name: &'static str| -> Result<Option<u8>, super::AnyError> {
            Ok(conn.extension_information(name)?.map(|e| e.major_opcode))
        };
        Ok(Extensions {
            xtest: major(x11rb::protocol::xtest::X11_EXTENSION_NAME)?.ok_or("no XTEST")?,
            shm: major(x11rb::protocol::shm::X11_EXTENSION_NAME)?,
            wm: wmfacts::Majors {
                xinput: major(x11rb::protocol::xinput::X11_EXTENSION_NAME)?,
                xfixes: major(x11rb::protocol::xfixes::X11_EXTENSION_NAME)?,
                saver: major(wmfacts::SCREEN_SAVER_NAME)?,
                xkb: major(x11rb::protocol::xkb::X11_EXTENSION_NAME)?,
            },
        })
    }
}

/// The atoms of the client message types that are facts
/// ([`wmfacts::Message`]) on `conn`'s display. Interned as mutter interns its
/// own (`only_if_exists` false): one that no client has interned yet is
/// made now, so that a client that interns it later gets the same atom.
pub(super) fn message_types(conn: &RustConnection) -> Result<wmfacts::Messages, super::AnyError> {
    let cookies = wmfacts::Message::ALL
        .iter()
        .map(|m| conn.intern_atom(false, m.atom_name().as_bytes()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut atoms = wmfacts::Messages::default();
    for (atom, cookie) in atoms.0.iter_mut().zip(cookies) {
        *atom = cookie.reply()?.atom;
    }
    Ok(atoms)
}

/// Creates the one RECORD context on `conn` (which then enables it): every
/// client's requests in [`ranges`], each with the server time it was
/// handled at and its sequence number (which pairs a grab with its reply).
pub(super) fn create_context(
    conn: &RustConnection,
    ext: &Extensions,
) -> Result<record::Context, super::AnyError> {
    let ranges = ranges(ext);
    // never a context the server would refuse or abort on
    let lists = xorg_intervals(&ranges)?;
    crate::vlog!(
        "xvfb: RECORD context: {} ranges ({}); XInput {}, XFIXES {}, MIT-SCREEN-SAVER {}, XKEYBOARD {}",
        ranges.len(),
        lists
            .iter()
            .map(|(name, used, size)| format!("{name} {used}/{size}"))
            .collect::<Vec<_>>()
            .join(", "),
        present(ext.wm.xinput),
        present(ext.wm.xfixes),
        present(ext.wm.saver),
        present(ext.wm.xkb)
    );
    let ctx = conn.generate_id()?;
    let header = record::HType::FROM_CLIENT_TIME | record::HType::FROM_CLIENT_SEQUENCE;
    conn.record_create_context(
        ctx,
        header.into(),
        &[record::CS::ALL_CLIENTS.into()],
        &ranges,
    )?
    .check()?;
    Ok(ctx)
}

fn present(major: Option<u8>) -> &'static str {
    if major.is_some() { "yes" } else { "absent" }
}

/// The context's ranges. Every one carries core requests, so that Xorg's
/// interval lists hold them in any order (see [`xorg_intervals`]):
/// - root reads: GetImage, and MIT-SHM's ShmGetImage;
/// - the window manager's facts (see `wmfacts`): core 25-34, 41 and 115, the
///   replies to 26 and 31 (27-30 have none), XInput 41, 51-52 (and 51's
///   reply) and 54-55, XFIXES 29-30 and MIT-SCREEN-SAVER 5, each extension's
///   minors next to some of those core requests;
/// - which keyboard a client's XKB state events come from (see `wmfacts`):
///   CreateWindow, XKB's SelectEvents, and XInput 44 (one span with 41, so
///   42 and 43, XIChangeCursor and XIChangeHierarchy, are recorded and not
///   read);
/// - the agent's markers (NoOperation) and XTest's FakeInput, and who
///   connects and leaves.
pub(super) fn ranges(e: &Extensions) -> Vec<Range> {
    let core = |first: u8, last: u8| Range8 { first, last };
    let ext = |major: Option<u8>, first: u8, last: u8| match major {
        Some(m) => ExtRange {
            major: core(m, m),
            minor: Range16 {
                first: first.into(),
                last: last.into(),
            },
        },
        None => ExtRange::default(),
    };
    let range = |core_requests: Range8, ext_requests: ExtRange| Range {
        core_requests,
        ext_requests,
        ..Range::default()
    };
    let xi = e.wm.xinput;
    vec![
        range(
            core(GET_IMAGE, GET_IMAGE),
            ext(e.shm, SHM_GET_IMAGE, SHM_GET_IMAGE),
        ),
        Range {
            core_replies: core(GRAB_POINTER, GRAB_KEYBOARD),
            ext_replies: ext(xi, XI_GRAB_DEVICE, XI_GRAB_DEVICE),
            ..range(
                core(SEND_EVENT, UNGRAB_POINTER),
                ext(xi, XI_GRAB_DEVICE, XI_UNGRAB_DEVICE),
            )
        },
        range(
            core(GRAB_BUTTON, CHANGE_ACTIVE_POINTER_GRAB),
            ext(e.wm.xfixes, XFIXES_HIDE_CURSOR, XFIXES_SHOW_CURSOR),
        ),
        range(
            core(GRAB_KEYBOARD, UNGRAB_KEY),
            ext(xi, XI_PASSIVE_GRAB_DEVICE, XI_PASSIVE_UNGRAB_DEVICE),
        ),
        range(
            core(WARP_POINTER, SET_INPUT_FOCUS),
            ext(xi, XI_WARP_POINTER, XI_SET_CLIENT_POINTER),
        ),
        // which keyboard's state events a client gets (`wmfacts`)
        range(
            core(CREATE_WINDOW, CREATE_WINDOW),
            ext(e.wm.xkb, XKB_SELECT_EVENTS, XKB_SELECT_EVENTS),
        ),
        range(
            core(FORCE_SCREEN_SAVER, FORCE_SCREEN_SAVER),
            ext(e.wm.saver, SCREEN_SAVER_SUSPEND, SCREEN_SAVER_SUSPEND),
        ),
        // classify each client while it is surely still there, and start
        // capture for one that connects while it is stopped (-coldconnect)
        Range {
            client_started: true,
            client_died: true,
            ..range(
                core(NO_OPERATION, NO_OPERATION),
                ext(Some(e.xtest), FAKE_INPUT, FAKE_INPUT),
            )
        },
    ]
}

/// What Xorg's RECORD makes of a context's `ranges` (record.c), so that the
/// bridge never creates a context the server refuses or aborts on: first
/// RecordSanityCheckRegisterClients' BadValue checks, then the interval
/// lists of RecordConvertRangesToIntervals. Each list is sized when its first
/// interval goes in, as twice the ranges from that one on. Core and
/// extension requests share one list (an extension's major opcode is a
/// request too), and so do core and extension replies; each extension's
/// minor opcodes get a list per major range. Xorg asserts that every list
/// holds its intervals, and the server aborts when one does not: an XTest
/// range without core requests ahead of the others did that. Ok: each list's
/// name, intervals and size.
pub(super) fn xorg_intervals(ranges: &[Range]) -> Result<Vec<(String, usize, usize)>, String> {
    let present = |r: Range8| r.first != 0 || r.last != 0;
    for (i, r) in ranges.iter().enumerate() {
        let ext_bad = |e: &ExtRange| {
            (present(e.major)
                && (e.major.first < 128 || e.major.last < 128 || e.major.first > e.major.last))
                || e.minor.first > e.minor.last
        };
        // event codes 0 and 1 are errors and replies
        let events_bad = |e: Range8| present(e) && (e.first < 2 || e.last < 2 || e.first > e.last);
        if r.core_requests.first > r.core_requests.last
            || r.core_replies.first > r.core_replies.last
            || ext_bad(&r.ext_requests)
            || ext_bad(&r.ext_replies)
            || events_bad(r.delivered_events)
            || events_bad(r.device_events)
            || r.errors.first > r.errors.last
        {
            return Err(format!("RECORD range {i} would be a BadValue"));
        }
    }
    #[derive(Default)]
    struct List {
        used: usize,
        size: Option<usize>,
    }
    impl List {
        fn add(&mut self, i: usize, n: usize, name: &str) -> Result<(), String> {
            let size = *self.size.get_or_insert(2 * (n - i));
            self.used += 1;
            if self.used > size {
                return Err(format!(
                    "RECORD's {name} interval list would overflow ({} intervals, room for {size}): \
                     the X server would abort",
                    self.used
                ));
            }
            Ok(())
        }
    }
    type Core = fn(&Range) -> Range8;
    type Ext = fn(&Range) -> ExtRange;
    let sets: [(&str, Core, Option<Ext>); 5] = [
        ("request", |r| r.core_requests, Some(|r| r.ext_requests)),
        ("reply", |r| r.core_replies, Some(|r| r.ext_replies)),
        ("error", |r| r.errors, None),
        ("delivered event", |r| r.delivered_events, None),
        ("device event", |r| r.device_events, None),
    ];
    let n = ranges.len();
    let mut out = Vec::new();
    for (name, core, ext) in sets {
        let mut list = List::default();
        for (i, r) in ranges.iter().enumerate() {
            if present(core(r)) {
                list.add(i, n, name)?;
            }
        }
        // per extension major range, its minor opcodes' list
        let mut minors: Vec<((u8, u8), List)> = Vec::new();
        for (i, r) in ranges.iter().enumerate() {
            let Some(e) = ext.map(|f| f(r)).filter(|e| present(e.major)) else {
                continue;
            };
            list.add(i, n, name)?;
            let key = (e.major.first, e.major.last);
            let at = match minors.iter().position(|(k, _)| *k == key) {
                Some(at) => at,
                None => {
                    minors.push((key, List::default()));
                    minors.len() - 1
                }
            };
            minors[at]
                .1
                .add(i, n, &format!("{name} minor ({}..{})", key.0, key.1))?;
        }
        if let Some(size) = list.size {
            out.push((name.to_string(), list.used, size));
        }
        for ((first, last), l) in minors {
            out.push((
                format!("{name} minor {first}..{last}"),
                l.used,
                l.size.unwrap_or(0),
            ));
        }
    }
    Ok(out)
}

/// Programs that start the session by connecting (`-coldconnect start`) for
/// nothing, again and again: once [`IDLE_AFTER`](Self::IDLE_AFTER) of a
/// program's processes within [`WINDOW`](Self::WINDOW) had a connection start
/// it and none of their connections read the screen or injected input (a
/// poller such as xprop, or xclip, in a loop), that program's connections stop
/// starting it; each of its connections meanwhile keeps it so, and one that
/// reads or injects ends it. A program that runs now and then (Wine's
/// explorer.exe, whose connection comes before the one that reads) keeps
/// starting the session early. Counted per process, not per connection: Java,
/// Wine and ffmpeg open a connection that never reads beside the one that
/// does. Bounded; an unknown program ("") is never counted.
#[derive(Default)]
struct IdlePrograms {
    /// Program -> when its idle processes (and suppressed connections) were seen.
    runs: HashMap<String, std::collections::VecDeque<std::time::Instant>>,
    /// Processes one of whose connections read or injected, and processes
    /// already counted idle.
    used_pids: BTreeSet<u32>,
    counted_pids: BTreeSet<u32>,
}

impl IdlePrograms {
    const IDLE_AFTER: usize = 3;
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
    const MAX: usize = 4096;

    fn recent(&mut self, program: &str, now: std::time::Instant) -> usize {
        let Some(q) = self.runs.get_mut(program) else {
            return 0;
        };
        while q
            .front()
            .is_some_and(|&t| now.duration_since(t) > Self::WINDOW)
        {
            q.pop_front();
        }
        q.len()
    }

    /// Whether `program` connecting now should start nothing; if so, the
    /// connection counts as one more idle run (a poller stays idle).
    fn idle(&mut self, program: &str, now: std::time::Instant) -> bool {
        if program.is_empty() || self.recent(program, now) < Self::IDLE_AFTER {
            return false;
        }
        self.push(program.to_string(), now);
        true
    }

    /// A connection of `program` (process `pid`) read the screen or injected.
    fn used(&mut self, program: &str, pid: Option<u32>) {
        self.runs.remove(program);
        if let Some(p) = pid {
            self.bound();
            self.used_pids.insert(p);
        }
    }

    /// A connection of `program` that started the session went away having
    /// done neither.
    fn unused(&mut self, program: String, pid: Option<u32>, now: std::time::Instant) {
        if program.is_empty() {
            return;
        }
        self.bound();
        match pid {
            // another connection of its process did
            Some(p) if self.used_pids.contains(&p) => {
                self.runs.remove(&program);
            }
            // its process is counted already
            Some(p) if !self.counted_pids.insert(p) => {}
            _ => self.push(program, now),
        }
    }

    fn push(&mut self, program: String, now: std::time::Instant) {
        let q = self.runs.entry(program).or_default();
        q.push_back(now);
        if q.len() > Self::IDLE_AFTER {
            q.pop_front();
        }
    }

    fn bound(&mut self) {
        if self.runs.len() >= Self::MAX {
            self.runs.clear();
        }
        if self.used_pids.len() >= Self::MAX {
            self.used_pids.clear();
        }
        if self.counted_pids.len() >= Self::MAX {
            self.counted_pids.clear();
        }
    }
}

/// The delay (ms) an XTest FakeInput request's `body` (after the 4-byte
/// header) asks for: its `time` field. The server runs a delayed request
/// again once the time has passed, with the field zeroed.
fn fake_delay(body: &[u8], little: bool) -> u32 {
    // type, detail, pad, time, ...
    body.get(4..8).map_or(0, |b| u32_at(b, little))
}

/// The pointer move an XTest FakeInput request's `body` (after the 4-byte
/// header) asks for: its detail says whether it is relative, rootX and rootY
/// give the position, or the distance if relative. `None` for other input, or
/// a request too short to hold the fields.
fn fake_motion(body: &[u8], little: bool) -> Option<Motion> {
    // type, detail, pad, time, root, 8 bytes pad, rootX, rootY, ...
    if body.len() < 24 || body[0] != MOTION_NOTIFY {
        return None;
    }
    let i16_at = |b: &[u8]| {
        (if little {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        }) as i16
    };
    Some(Motion {
        relative: body[1] != 0,
        x: i16_at(&body[20..]),
        y: i16_at(&body[22..]),
    })
}

/// The confine-to window of a core `GrabPointer` request's `body` (after the
/// 4-byte header), in the client's byte order: grab-window, event-mask,
/// pointer- and keyboard-mode, confine-to, cursor, time (20 bytes whole).
/// `None` for other requests, or one too short to hold the field.
fn grab_confine(op: u8, body: &[u8], little: bool) -> Option<u32> {
    (op == GRAB_POINTER && body.len() >= 12).then(|| u32_at(&body[8..12], little))
}

/// A root read this long after the previous one wakes the agent.
const ROOT_READ_WAKE_MS: u64 = 250;

/// Whether request `op`/`minor` reads the pixels of the drawable its first
/// field names.
fn reads_pixels(op: u8, minor: u8, shm: Option<u8>) -> bool {
    op == GET_IMAGE || (Some(op) == shm && minor == SHM_GET_IMAGE)
}

fn u32_at(b: &[u8], little: bool) -> u32 {
    let a = [b[0], b[1], b[2], b[3]];
    if little {
        u32::from_le_bytes(a)
    } else {
        u32::from_be_bytes(a)
    }
}

/// Calls `f(major, minor, body, time, seq)` for each request in `data`, a
/// run of whole requests in the client's byte order: `minor` is the header's
/// second byte (an extension's minor opcode), `body` what follows the header,
/// `time` the server time RECORD put before the request if `timed` (in our
/// byte order), else 0, and `seq` the request's sequence number RECORD put
/// after that if `sequenced`.
pub(super) fn for_each_request(
    mut data: &[u8],
    little: bool,
    timed: bool,
    sequenced: bool,
    mut f: impl FnMut(u8, u8, &[u8], u32, Option<u32>),
) {
    let u16_at = |b: &[u8]| {
        if little {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        }
    };
    // RECORD's element headers: the time, then the sequence number
    let word = |data: &mut &[u8]| -> Option<u32> {
        let w = u32::from_ne_bytes(data.get(..4)?.try_into().ok()?);
        *data = &data[4..];
        Some(w)
    };
    loop {
        let mut time = 0;
        if timed {
            let Some(t) = word(&mut data) else {
                return;
            };
            time = t;
        }
        let mut seq = None;
        if sequenced {
            let Some(s) = word(&mut data) else {
                return;
            };
            seq = Some(s);
        }
        if data.len() < 4 {
            return;
        }
        let mut len = u16_at(&data[2..4]) as usize * 4;
        let mut body = 4;
        if len == 0 {
            // BIG-REQUESTS: the length follows the header
            if data.len() < 8 {
                return;
            }
            len = u32_at(&data[4..8], little) as usize * 4;
            body = 8;
        }
        if len < body || len > data.len() {
            return;
        }
        f(data[0], data[1], &data[body..len], time, seq);
        data = &data[len..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGENT: u32 = 0x40_0000;
    const SHIFT: u8 = 50;

    fn holds(persist: bool, linger_ms: u64) -> Holds {
        let policy = InputPolicy {
            persist,
            linger: Duration::from_millis(linger_ms),
            ..InputPolicy::default()
        };
        Holds::new(&policy, AGENT)
    }

    fn ms(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }

    /// Clients connected longer than [`ONE_SHOT`] (VNC servers, say) that go
    /// away holding something: released at once, unless a live client holds it.
    #[test]
    fn a_departed_client_releases_only_what_it_alone_holds() {
        let t = Instant::now();
        let mut h = holds(false, 1000);
        h.input(1, KEY_PRESS, 38, t);
        h.input(1, KEY_PRESS, 50, t);
        h.input(1, BUTTON_PRESS, 1, t);
        h.input(2, KEY_PRESS, 50, t); // shared
        let later = ms(t, 5000);
        assert_eq!(
            h.died(1, later),
            Some(vec![(KEY_RELEASE, 38), (BUTTON_RELEASE, 1)])
        );
        assert_eq!(h.died(2, later), Some(vec![(KEY_RELEASE, 50)]));
        assert_eq!(h.died(3, later), None);
        assert_eq!((h.orphans(), h.next_due()), (0, None));
    }

    #[test]
    fn a_release_from_anyone_ends_the_hold() {
        let t = Instant::now();
        let mut h = holds(false, 1000);
        h.input(1, KEY_PRESS, 38, t);
        h.input(2, KEY_RELEASE, 38, t);
        assert_eq!(h.died(1, ms(t, 5000)), None);
    }

    /// B1: `xdotool keydown Shift_L; xdotool key 8; xdotool keyup Shift_L`,
    /// or RustDesk's connection per key event: the Shift a one-shot client
    /// left stays down for the next client's 8, and goes up with the third
    /// client's release, not before.
    #[test]
    fn a_one_shot_clients_hold_lingers_for_the_next_client() {
        let t = Instant::now();
        let mut h = holds(false, 1000);
        h.started(1, t);
        h.input(1, KEY_PRESS, SHIFT, t);
        assert_eq!(
            h.died(1, ms(t, 2)),
            Some(vec![]),
            "nothing released at once"
        );
        assert_eq!(h.next_due(), Some(ms(t, 1002)));
        assert!(h.expire(ms(t, 400)).is_empty());
        h.input(2, KEY_PRESS, 17, ms(t, 416));
        h.input(2, KEY_RELEASE, 17, ms(t, 417));
        assert_eq!(h.died(2, ms(t, 418)), None);
        // the 8 was input: the Shift lingers 1 s from there
        assert_eq!(h.next_due(), Some(ms(t, 1417)));
        assert!(h.expire(ms(t, 1054)).is_empty());
        h.input(3, KEY_RELEASE, SHIFT, ms(t, 1055));
        assert_eq!(h.died(3, ms(t, 1056)), None);
        assert_eq!((h.orphans(), h.next_due()), (0, None));
        assert!(h.expire(ms(t, 60_000)).is_empty());
    }

    /// Nothing stays stuck: what nobody releases goes up once X clients have
    /// sent nothing for the linger time (the agent's own releases don't
    /// count), and never later than LINGER_CAP after its client left.
    #[test]
    fn what_nobody_releases_goes_up_when_input_pauses_or_at_the_cap() {
        let t = Instant::now();
        let mut h = holds(false, 1000);
        h.started(1, t);
        h.input(1, KEY_PRESS, 38, t);
        h.input(1, BUTTON_PRESS, 1, t);
        assert_eq!(h.died(1, t), Some(vec![]));
        h.input(AGENT, KEY_RELEASE, 99, ms(t, 900)); // not a client's input
        assert!(h.expire(ms(t, 999)).is_empty());
        assert_eq!(
            h.expire(ms(t, 1000)),
            vec![(KEY_RELEASE, 38), (BUTTON_RELEASE, 1)]
        );
        // busy other clients keep a hold down, up to the cap
        h.started(2, ms(t, 1990));
        h.input(2, KEY_PRESS, 38, ms(t, 2000));
        assert_eq!(h.died(2, ms(t, 2000)), Some(vec![]));
        for step in 1..=20 {
            h.input(3, MOTION_NOTIFY, 0, ms(t, 2000 + step * 500));
            let due = h.expire(ms(t, 2000 + step * 500));
            if step * 500 < 10_000 {
                assert!(due.is_empty(), "step {step}");
            } else {
                assert_eq!(due, vec![(KEY_RELEASE, 38)], "step {step}");
                break;
            }
        }
        assert_eq!(h.orphans(), 0);
    }

    /// A lingering key a live client presses too goes up with its last
    /// holder: not when the lingering hold ends, but with that client.
    #[test]
    fn a_lingering_hold_shared_with_a_live_client_goes_up_with_the_last() {
        let t = Instant::now();
        let mut h = holds(false, 1000);
        h.started(1, t);
        h.input(1, KEY_PRESS, SHIFT, t);
        h.died(1, t);
        h.started(2, ms(t, 50));
        h.input(2, KEY_PRESS, SHIFT, ms(t, 100));
        assert!(h.expire(ms(t, 1100)).is_empty(), "client 2 still holds it");
        assert_eq!((h.orphans(), h.next_due()), (0, None));
        // client 2 is long-lived by now: its hold goes up when it leaves
        assert_eq!(h.died(2, ms(t, 5000)), Some(vec![(KEY_RELEASE, SHIFT)]));
    }

    /// A long-lived client leaving while a one-shot client's hold of the same
    /// key lingers: the key stays down with the lingering hold.
    #[test]
    fn a_long_lived_leaver_does_not_cut_a_lingering_hold_short() {
        let t = Instant::now();
        let mut h = holds(false, 1000);
        h.started(1, t);
        h.input(1, KEY_PRESS, SHIFT, t); // long-lived: connected at t, leaves at +5 s
        h.started(2, ms(t, 4980));
        h.input(2, KEY_PRESS, SHIFT, ms(t, 4990));
        assert_eq!(h.died(2, ms(t, 4995)), Some(vec![]));
        assert_eq!(h.died(1, ms(t, 5000)), Some(vec![]));
        assert_eq!(h.expire(ms(t, 5995)), vec![(KEY_RELEASE, SHIFT)]);
    }

    /// -xtestpersist: every departed client's holds stay until a client
    /// releases them; -xtestgrace 0: none lingers.
    #[test]
    fn persist_keeps_everything_and_zero_grace_nothing() {
        let t = Instant::now();
        let mut p = holds(true, 1000);
        p.input(1, KEY_PRESS, SHIFT, t);
        p.input(2, BUTTON_PRESS, 1, t);
        assert_eq!(p.died(1, ms(t, 1)), Some(vec![]));
        assert_eq!(
            p.died(2, ms(t, 60_000)),
            Some(vec![]),
            "even a long-lived client's"
        );
        assert_eq!((p.orphans(), p.next_due()), (2, None));
        assert!(p.expire(ms(t, 3_600_000)).is_empty());
        p.input(3, KEY_RELEASE, SHIFT, ms(t, 3_600_000));
        p.input(3, BUTTON_RELEASE, 1, ms(t, 3_600_000));
        assert_eq!(p.orphans(), 0);

        let mut z = holds(false, 0);
        z.started(1, t);
        z.input(1, KEY_PRESS, SHIFT, t);
        assert_eq!(z.died(1, ms(t, 1)), Some(vec![(KEY_RELEASE, SHIFT)]));
        assert_eq!(z.orphans(), 0);
    }

    /// One entry per key however many one-shot clients come and go, and none
    /// per departed client.
    #[test]
    fn many_one_shot_clients_cost_one_entry_per_key() {
        let t = Instant::now();
        let mut h = holds(false, 1000);
        for c in 0..10_000u32 {
            h.started(c, t);
            h.input(c, KEY_PRESS, SHIFT, t);
            h.input(c, BUTTON_PRESS, 1, t);
            h.died(c, t);
        }
        assert_eq!((h.clients.len(), h.started.len(), h.orphans()), (0, 0, 2));
        // clients that never press anything leave nothing behind either
        for c in 20_000..30_000u32 {
            h.started(c, t);
            h.input(c, MOTION_NOTIFY, 0, t);
            assert_eq!(h.died(c, t), None);
        }
        assert_eq!((h.clients.len(), h.started.len()), (0, 0));
    }

    /// What counts is how long the client was connected, not how long it held
    /// the key: a VNC server connected for minutes that dies right after its
    /// viewer pressed Ctrl has Ctrl released at once; so does a client that
    /// was there before RECORD started (its start unknown).
    #[test]
    fn a_long_connected_client_dying_right_after_a_press_releases_at_once() {
        let t = Instant::now();
        let mut h = holds(false, 1000);
        h.started(1, t);
        h.input(1, KEY_PRESS, 37, ms(t, 120_000));
        assert_eq!(h.died(1, ms(t, 120_001)), Some(vec![(KEY_RELEASE, 37)]));
        h.input(2, KEY_PRESS, 37, ms(t, 120_002)); // never seen starting
        assert_eq!(h.died(2, ms(t, 120_003)), Some(vec![(KEY_RELEASE, 37)]));
        assert_eq!(h.orphans(), 0);
    }

    /// The (type, detail) of every FakeInput request in `data`.
    fn fake_inputs(data: &[u8], little: bool, xtest: u8) -> Vec<(u8, u8)> {
        let mut seen = Vec::new();
        for_each_request(data, little, false, false, |op, minor, body, _, _| {
            if op == xtest && minor == FAKE_INPUT && body.len() >= 2 {
                seen.push((body[0], body[1]));
            }
        });
        seen
    }

    #[test]
    fn a_program_that_only_polls_stops_starting_capture() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut idle = IdlePrograms::default();
        // xprop polling: a new process each time, none reads
        for (i, pid) in (1..IdlePrograms::IDLE_AFTER as u32).enumerate() {
            idle.unused("xprop".into(), Some(pid), at(i as u64 * 3));
            assert!(!idle.idle("xprop", at(i as u64 * 3 + 1)));
        }
        idle.unused("xprop".into(), Some(100), at(9));
        assert!(idle.idle("xprop", at(10)));
        assert!(!idle.idle("scrot", at(10)));
        // while it goes on polling it stays idle, long after its runs
        for s in (12..200).step_by(2) {
            assert!(idle.idle("xprop", at(s)), "{s}");
        }
        // left alone for longer than the window, it starts the session again
        assert!(!idle.idle("xprop", at(200 + 61)));
        // one of its connections read the screen: it starts it again at once
        for pid in 300..303 {
            idle.unused("xprop".into(), Some(pid), at(300));
        }
        assert!(idle.idle("xprop", at(301)));
        idle.used("xprop", Some(400));
        assert!(!idle.idle("xprop", at(302)));
        // a client whose program is unknown is never counted
        for _ in 0..5 {
            idle.unused(String::new(), None, at(0));
        }
        assert!(!idle.idle("", at(1)));
    }

    #[test]
    fn programs_that_run_now_and_then_keep_starting_capture() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let mut idle = IdlePrograms::default();
        // Wine's explorer.exe: idle, but one run every 70 s
        for run in 0..5u32 {
            let now = t0 + Duration::from_secs(u64::from(run) * 70);
            assert!(!idle.idle("explorer.exe", now), "run {run}");
            idle.unused("explorer.exe".into(), Some(500 + run), now);
        }
        // Java's Robot: one connection that never reads beside the one that
        // does, in either order, run after run
        for run in 0..5u32 {
            let (pid, now) = (200 + run, t0 + Duration::from_secs(u64::from(run)));
            if run % 2 == 0 {
                idle.used("java", Some(pid));
                idle.unused("java".into(), Some(pid), now);
            } else {
                idle.unused("java".into(), Some(pid), now);
                idle.unused("java".into(), Some(pid), now); // a second idle connection
                idle.used("java", Some(pid));
            }
            assert!(!idle.idle("java", now), "run {run}");
        }
        // one process with three idle connections counts once
        for _ in 0..3 {
            idle.unused("winemenubuilder".into(), Some(300), t0);
        }
        assert!(!idle.idle("winemenubuilder", t0));
    }

    #[test]
    fn a_delayed_fake_input_is_seen() {
        // FakeInput body: type, detail, pad, time (ms of delay), ...
        let mut le = vec![KEY_PRESS, 38, 0, 0, 0xf4, 0x01, 0, 0];
        le.resize(32, 0);
        assert_eq!(fake_delay(&le, true), 500);
        let mut be = vec![KEY_PRESS, 38, 0, 0, 0, 0, 0x01, 0xf4];
        be.resize(32, 0);
        assert_eq!(fake_delay(&be, false), 500);
        le[4] = 0;
        le[5] = 0;
        assert_eq!(fake_delay(&le, true), 0);
        assert_eq!(fake_delay(&[KEY_PRESS, 38], true), 0);
    }

    #[test]
    fn fake_input_requests_are_found_in_either_byte_order() {
        // FakeInput: opcode 140, minor 2, length 9 words, KeyPress 38
        let mut le = vec![140u8, 2, 9, 0, KEY_PRESS, 38];
        le.resize(36, 0);
        let mut be = vec![140u8, 2, 0, 9, KEY_PRESS, 39];
        be.resize(36, 0);
        let mut seen = fake_inputs(&le.repeat(2), true, 140);
        seen.extend(fake_inputs(&be, false, 140));
        assert_eq!(
            seen,
            vec![(KEY_PRESS, 38), (KEY_PRESS, 38), (KEY_PRESS, 39)]
        );
    }

    #[test]
    fn root_reads_are_recognised() {
        const ROOT: u32 = 0x3dd;
        // GetImage(ZPixmap, root, 0,0 8x8, planes): 5 words, little-endian
        let mut get_image = vec![GET_IMAGE, 2, 5, 0];
        get_image.extend(ROOT.to_le_bytes());
        get_image.extend([0, 0, 0, 0, 8, 0, 8, 0, 0xff, 0xff, 0xff, 0xff]);
        // ShmGetImage on another window, big-endian (MIT-SHM is major 130 here)
        let mut shm_other = vec![130u8, SHM_GET_IMAGE, 0, 8];
        shm_other.extend(0x0040_0001u32.to_be_bytes());
        shm_other.resize(32, 0);
        let mut reads = Vec::new();
        for (data, little) in [(get_image, true), (shm_other, false)] {
            for_each_request(&data, little, false, false, |op, minor, body, _, _| {
                if reads_pixels(op, minor, Some(130)) {
                    reads.push(u32_at(&body[..4], little));
                }
            });
        }
        assert_eq!(reads, vec![ROOT, 0x0040_0001]);
        // a PutImage (72), a CopyArea (62) or another extension's minor 4 is
        // no read
        assert!(!reads_pixels(72, 0, Some(130)));
        assert!(!reads_pixels(62, 0, Some(130)));
        assert!(!reads_pixels(131, SHM_GET_IMAGE, Some(130)));
        assert!(!reads_pixels(130, 3, Some(130)));
    }

    /// An XTest FakeInput request as libXtst sends it (xXTestFakeInputReq).
    fn fake_motion_req(little: bool, relative: bool, x: i16, y: i16, big: bool) -> Vec<u8> {
        let w16 = |v: u16| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let mut r = vec![140u8, 2];
        if big {
            // BIG-REQUESTS form: length 0, then the length in 32-bit words
            r.extend_from_slice(&w16(0));
            r.extend_from_slice(&if little {
                10u32.to_le_bytes()
            } else {
                10u32.to_be_bytes()
            });
        } else {
            r.extend_from_slice(&w16(9));
        }
        let body = r.len();
        r.extend_from_slice(&[MOTION_NOTIFY, relative as u8]);
        r.resize(body + 20, 0); // pad, time, root, pad
        r.extend_from_slice(&w16(x as u16));
        r.extend_from_slice(&w16(y as u16));
        r.resize(body + 32, 0);
        r
    }

    /// The pointer moves of every FakeInput request in `data`.
    fn motions_in(data: &[u8], little: bool) -> Vec<Motion> {
        let mut seen = Vec::new();
        for_each_request(data, little, false, false, |op, minor, body, _, _| {
            if op == 140
                && minor == FAKE_INPUT
                && let Some(m) = fake_motion(body, little)
            {
                seen.push(m);
            }
        });
        seen
    }

    /// A core GrabPointer request as libX11 sends it (xGrabPointerReq):
    /// opcode 26, owner-events, length 6, grab-window, event-mask, the
    /// pointer- and keyboard-modes, the confine-to window (0 for None), the
    /// cursor and the time, in the client's byte order.
    fn grab_pointer_req(little: bool, confine: u32) -> Vec<u8> {
        let w16 = |v: u16| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let w32 = |v: u32| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let mut r = vec![GRAB_POINTER, 0];
        r.extend_from_slice(&w16(6));
        r.extend_from_slice(&w32(0x4000_0001)); // grab-window
        r.extend([0, 4]); // event-mask: button 3
        r.extend([0, 0]); // pointer- and keyboard-mode
        r.extend_from_slice(&w32(confine));
        r.extend_from_slice(&w32(0)); // cursor
        r.extend_from_slice(&w32(0)); // time
        r
    }

    /// The confine-to windows of every GrabPointer request in `data`.
    fn confines_in(data: &[u8], little: bool) -> Vec<u32> {
        let mut seen = Vec::new();
        for_each_request(data, little, false, false, |op, _, body, _, _| {
            if let Some(c) = grab_confine(op, body, little) {
                seen.push(c);
            }
        });
        seen
    }

    #[test]
    fn grab_pointer_requests_carry_their_confine_to() {
        for little in [true, false] {
            // SDL2's relative mode grabs its window
            let data = grab_pointer_req(little, 0x4000_0002);
            assert_eq!(
                confines_in(&data, little),
                vec![0x4000_0002],
                "little {little}"
            );
            // a pop-up grab (or a failed one): no confine-to
            assert_eq!(confines_in(&grab_pointer_req(little, 0), little), vec![0]);
        }
        // another request's body is not read for a confine-to
        let body = grab_pointer_req(true, 0x4000_0002);
        assert!(grab_confine(GET_IMAGE, &body[4..], true).is_none());
        assert!(grab_confine(UNGRAB_POINTER, &[0, 0, 0, 0], true).is_none());
        // a request too short to hold the field
        assert!(grab_confine(GRAB_POINTER, &[0, 0, 0, 0, 0, 0, 0, 0], true).is_none());
    }

    #[test]
    fn clients_confining_grabs_come_and_go_per_client() {
        let mut g = HashMap::new();
        // SDL2's grab: its confine-to window
        grab_seen(&mut g, 1, 0x4000_0001, 7);
        assert_eq!(g.get(&1), Some(&(0x4000_0001, 7)));
        // another client's grab without confine-to adds nothing
        grab_seen(&mut g, 2, 0, 7);
        assert!(!g.contains_key(&2));
        // a re-grab without confine-to, and an UngrabPointer, end a held one
        grab_seen(&mut g, 1, 0, 7);
        assert!(!g.contains_key(&1));
        grab_seen(&mut g, 1, 0x4000_0001, 7);
        grab_gone(&mut g, 1);
        assert!(!g.contains_key(&1));
        // a client dying ends its grab, not another client's
        grab_seen(&mut g, 1, 0x4000_0001, 7);
        grab_seen(&mut g, 2, 0x4000_0002, 7);
        grab_gone(&mut g, 2);
        assert_eq!(g.get(&1), Some(&(0x4000_0001, 7)));
        grab_gone(&mut g, 1);
        assert!(g.is_empty());
    }

    /// The grab state is shared (with the -showwindows thread) and a RECORD
    /// thread's start and end forget it.
    #[test]
    fn the_grab_state_is_shared_and_forgotten() {
        let _shared = shared_grabs_test();
        read_shared_grabs();
        clear_grabs();
        assert!(!confining_grab());
        grab_seen(&mut confines(), 3, 0x4000_0003, 7);
        assert!(confining_grab());
        // the X server ended a grab: not the one asked for since
        confining_grab_over(3, 6);
        assert!(confining_grab());
        confining_grab_over(3, 7);
        assert!(!confining_grab());
        grab_seen(&mut confines(), 3, 0x4000_0003, 8);
        assert!(confining_grab());
        clear_grabs();
        assert!(!confining_grab());
    }

    #[test]
    fn motion_requests_carry_their_kind_and_values() {
        for little in [true, false] {
            for big in [false, true] {
                let mut data = fake_motion_req(little, false, 400, 300, big);
                data.extend(fake_motion_req(little, true, -100, -50, big));
                assert_eq!(
                    motions_in(&data, little),
                    vec![
                        Motion {
                            relative: false,
                            x: 400,
                            y: 300
                        },
                        Motion {
                            relative: true,
                            x: -100,
                            y: -50
                        },
                    ],
                    "little {little} big {big}"
                );
            }
        }
    }

    #[test]
    fn timed_requests_carry_their_time() {
        // [time][FakeInput motion][time][NoOperation]
        let mut data = 1234u32.to_ne_bytes().to_vec();
        data.extend(fake_motion_req(true, false, -5, 700, false));
        data.extend(99u32.to_ne_bytes());
        data.extend([NO_OPERATION, 0, 1, 0]);
        let mut seen = Vec::new();
        for_each_request(&data, true, true, false, |op, minor, body, time, _| {
            seen.push((op, minor, time, fake_motion(body, true)));
        });
        assert_eq!(
            seen,
            vec![
                (
                    140,
                    FAKE_INPUT,
                    1234,
                    Some(Motion {
                        relative: false,
                        x: -5,
                        y: 700
                    })
                ),
                (NO_OPERATION, 0, 99, None)
            ]
        );
    }

    #[test]
    fn short_requests_are_not_read_past() {
        // a FakeInput claiming 1 word: too short to hold the fields
        assert!(motions_in(&[140u8, 2, 1, 0], true).is_empty());
        // a motion request cut short of rootX/rootY
        let mut short = vec![140u8, 2, 4, 0, MOTION_NOTIFY, 1];
        short.resize(16, 0);
        assert!(motions_in(&short, true).is_empty());
    }

    fn classifier(conn: Option<RustConnection>, agent_base: u32) -> Classifier {
        Classifier {
            conn,
            rules: Rules::default(),
            agent_base,
            known: HashMap::new(),
            programs: Default::default(),
        }
    }

    /// RECORD can report the tray's connection (CLIENT_STARTED) before the
    /// tray thread has recorded its base: that first verdict is not kept, so
    /// the tray's clicks stay the bridge's own input (0.3.0 kept "Other" for
    /// good, about one start in six under load).
    #[test]
    fn a_verdict_made_before_the_trays_base_was_known_is_not_kept() {
        use crate::xvfb::tray::{TEST_BASE, set_connection_base};
        let _one = TEST_BASE.lock().unwrap_or_else(PoisonError::into_inner);
        set_connection_base(0);
        let mut c = classifier(None, AGENT);
        assert_eq!(c.who(0x80_0000).class, Class::Other);
        set_connection_base(0x80_0000);
        assert_eq!(c.who(0x80_0000).class, Class::Agent);
        // and, the bridge's own, it starts no capture session
        assert_eq!(on_cold_connect(c.who(0x80_0000).class), OnConnect::Nothing);
        // another client's verdict stays what it was
        assert_eq!(c.who(0xa0_0000).class, Class::Other);
        assert_eq!(on_cold_connect(c.who(0xa0_0000).class), OnConnect::Start);
        set_connection_base(0);
        assert_eq!(c.who(AGENT).class, Class::Agent);
        assert_eq!(on_cold_connect(c.who(AGENT).class), OnConnect::Nothing);
    }

    /// What a connection of `class` does to a stopped session that
    /// connections start (`-coldconnect start`), for a program that is not
    /// idle.
    fn on_cold_connect(class: Class) -> OnConnect {
        on_connect(class, true, || true, || false)
    }

    /// CLIENT_STARTED while capture is stopped: the bridge's own connections
    /// (the agent's, the tray's, the reverse path's) start nothing (0.3.0
    /// excepted only the agent's own); an engine helper starts nothing; any
    /// other client starts it unless its program keeps doing so for nothing.
    /// `IdlePrograms` counts the connection when asked, so it is asked only
    /// for a connection that would start the session.
    #[test]
    fn the_bridges_own_connections_start_no_capture() {
        use std::cell::Cell;
        let asked = Cell::new(0);
        let idle = |v: bool| {
            let asked = &asked;
            move || {
                asked.set(asked.get() + 1);
                v
            }
        };
        for class in [Class::Agent, Class::Helper, Class::Driver, Class::Other] {
            // no connection starts it now: nothing, and nothing counted
            assert_eq!(
                on_connect(class, true, || false, idle(true)),
                OnConnect::Nothing
            );
            assert_eq!(asked.get(), 0, "{class:?}");
        }
        // the bridge's own: not even whether a connection would start it
        assert_eq!(
            on_connect(Class::Agent, true, || panic!("asked"), idle(false)),
            OnConnect::Nothing
        );
        assert_eq!(
            on_connect(Class::Agent, true, || true, idle(false)),
            OnConnect::Nothing
        );
        assert_eq!(
            on_connect(Class::Helper, true, || true, idle(false)),
            OnConnect::Helper
        );
        assert_eq!(asked.get(), 0);
        for class in [Class::Driver, Class::Other] {
            assert_eq!(
                on_connect(class, true, || true, idle(false)),
                OnConnect::Start
            );
            assert_eq!(
                on_connect(class, true, || true, idle(true)),
                OnConnect::Idle
            );
        }
        assert_eq!(asked.get(), 4);
    }

    /// With `-coldconnect start` (the default without -showwindows) a
    /// connection leaves no mark, whether the session runs or not: `xclip` in
    /// a loop kept the desktop shared for good. With `none` every client's
    /// does, except the bridge's own, and starts nothing.
    #[test]
    fn only_with_coldconnect_none_does_a_connection_keep_the_session() {
        for class in [Class::Agent, Class::Helper, Class::Driver, Class::Other] {
            for cold in [false, true] {
                for idle in [false, true] {
                    assert_ne!(
                        on_connect(class, true, || cold, || idle),
                        OnConnect::Keep,
                        "{class:?}, cold {cold}, idle {idle}"
                    );
                }
            }
            let none = on_connect(class, false, || panic!("asked"), || panic!("asked"));
            if class == Class::Agent {
                assert_eq!(none, OnConnect::Nothing);
            } else {
                assert_eq!(none, OnConnect::Keep, "{class:?}");
            }
        }
    }

    /// The bridge's own connections (the tray's, the reverse path's) are
    /// known by the pid the X server reports, from the moment they connect;
    /// another process's are not. A real Xvfb (skipped without one).
    #[test]
    fn a_connection_of_this_process_is_the_bridges_own() {
        let Some(xvfb) = super::super::tests::TestXvfb::start() else {
            return;
        };
        // no agent here (a base no client has): only the pid can tell
        let mut c = classifier(Some(xvfb.connect()), 1);
        let ours = xvfb.connect();
        let w = c.who(ours.setup().resource_id_base);
        assert_eq!((w.class, w.name.as_str()), (Class::Agent, "xwlbridge"));
        assert_eq!(on_cold_connect(w.class), OnConnect::Nothing);
        // another process: a minimal X client in python3 (skipped without it)
        let n = xvfb.display.trim_start_matches(':');
        let child = std::process::Command::new("python3")
            .args(["-c", OTHER_CLIENT, n])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn();
        let Ok(mut child) = child else {
            eprintln!("no python3: the other process's half skipped");
            return;
        };
        let mut line = String::new();
        use std::io::BufRead;
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let base = u32::from_str_radix(line.trim().trim_start_matches("0x"), 16)
            .unwrap_or_else(|_| panic!("the other client said {line:?}"));
        let w = c.who(base);
        assert_eq!((w.class, w.pid), (Class::Other, Some(child.id())));
        assert_eq!(on_cold_connect(w.class), OnConnect::Start);
        drop(child.stdin.take());
        let _ = child.wait();
    }

    /// An X client of its own process: connects to display argv[1], prints
    /// its resource base, and stays until its stdin closes.
    const OTHER_CLIENT: &str = "\
import socket, struct, sys
s = socket.socket(socket.AF_UNIX)
s.connect('/tmp/.X11-unix/X' + sys.argv[1])
s.sendall(struct.pack('<BxHHHHxx', ord('l'), 11, 0, 0, 0))
head = b''
while len(head) < 8: head += s.recv(8 - len(head))
n = struct.unpack('<H', head[6:8])[0] * 4
body = b''
while len(body) < n: body += s.recv(n - len(body))
print(hex(struct.unpack('<I', body[4:8])[0]), flush=True)
sys.stdin.read()
";

    /// Every set of the extensions an engine may lack (XTEST it must have).
    fn all_extension_sets() -> Vec<Extensions> {
        (0..32u8)
            .map(|bits| {
                let on = |bit: u8, major: u8| (bits & bit != 0).then_some(major);
                Extensions {
                    xtest: 132,
                    shm: on(1, 130),
                    wm: wmfacts::Majors {
                        xinput: on(2, 131),
                        xfixes: on(4, 138),
                        saver: on(8, 144),
                        xkb: on(16, 135),
                    },
                }
            })
            .collect()
    }

    /// The interval-count invariant: Xorg's lists hold the context's ranges
    /// on every engine, in any order of the ranges (each carries core
    /// requests, so the shared request list is sized for all of them).
    #[test]
    fn the_context_fits_xorgs_interval_lists_with_any_extensions_in_any_order() {
        for e in all_extension_sets() {
            let mut r = ranges(&e);
            assert!(
                r.iter().all(|r| r.core_requests.first != 0),
                "every range has core requests"
            );
            for turn in 0..r.len() {
                let lists =
                    xorg_intervals(&r).unwrap_or_else(|err| panic!("{e:?} turn {turn}: {err}"));
                let (_, used, size) = lists.iter().find(|l| l.0 == "request").unwrap();
                assert_eq!(*size, 2 * r.len());
                let exts = [e.shm, e.wm.xfixes, e.wm.saver, e.wm.xkb]
                    .iter()
                    .filter(|m| m.is_some())
                    .count()
                    + 1
                    + if e.wm.xinput.is_some() { 3 } else { 0 };
                assert_eq!(*used, r.len() + exts, "{e:?}");
                let (_, used, _) = lists.iter().find(|l| l.0 == "reply").unwrap();
                assert_eq!(*used, 1 + usize::from(e.wm.xinput.is_some()));
                r.rotate_left(1);
                r.reverse();
            }
        }
    }

    /// The model finds what aborted Xvnc once (an XTest range without core
    /// requests ahead of the root-read range), and what a range of today's
    /// context without its core companion would do in front.
    #[test]
    fn the_interval_model_finds_the_orders_that_abort_the_server() {
        let ext = |major: u8, minor: u16| ExtRange {
            major: Range8 {
                first: major,
                last: major,
            },
            minor: Range16 {
                first: minor,
                last: minor,
            },
        };
        let xtest = Range {
            ext_requests: ext(132, 2),
            client_started: true,
            client_died: true,
            ..Range::default()
        };
        let reads = Range {
            core_requests: Range8 {
                first: GET_IMAGE,
                last: GET_IMAGE,
            },
            ext_requests: ext(130, 4),
            ..Range::default()
        };
        let err = xorg_intervals(&[xtest, reads]).unwrap_err();
        assert!(
            err.contains("request interval list would overflow"),
            "{err}"
        );
        assert!(xorg_intervals(&[reads, xtest]).is_ok());
        let mut today = ranges(all_extension_sets().last().unwrap());
        today[0].core_requests = Range8::default();
        assert!(xorg_intervals(&today).is_err());
        // a reply list overflows the same way
        let replies = |core: u8, major: u8| Range {
            core_requests: Range8 { first: 1, last: 1 },
            core_replies: Range8 {
                first: core,
                last: core,
            },
            ext_replies: if major == 0 {
                ExtRange::default()
            } else {
                ext(major, 1)
            },
            ..Range::default()
        };
        assert!(xorg_intervals(&[replies(0, 131), replies(0, 131), replies(26, 131)]).is_err());
        assert!(xorg_intervals(&[replies(26, 131), replies(0, 131), replies(0, 131)]).is_ok());
    }

    #[test]
    fn ranges_the_server_refuses_are_found() {
        let bad = [
            Range {
                core_requests: Range8 { first: 9, last: 8 },
                ..Range::default()
            },
            Range {
                ext_requests: ExtRange {
                    major: Range8 {
                        first: 100,
                        last: 100,
                    },
                    minor: Range16 { first: 0, last: 0 },
                },
                ..Range::default()
            },
            Range {
                ext_replies: ExtRange {
                    major: Range8 {
                        first: 140,
                        last: 140,
                    },
                    minor: Range16 { first: 3, last: 2 },
                },
                ..Range::default()
            },
            Range {
                delivered_events: Range8 { first: 1, last: 4 },
                ..Range::default()
            },
            Range {
                device_events: Range8 { first: 2, last: 1 },
                ..Range::default()
            },
            Range {
                errors: Range8 { first: 3, last: 2 },
                ..Range::default()
            },
        ];
        for (i, r) in bad.into_iter().enumerate() {
            assert!(
                xorg_intervals(&[r]).unwrap_err().contains("BadValue"),
                "{i}"
            );
        }
    }

    #[test]
    fn requests_carry_their_time_and_sequence_number() {
        // [time][seq][request]..., both words in our byte order
        let mut data = Vec::new();
        for (time, seq) in [(1234u32, 7u32), (99, 8)] {
            data.extend(time.to_ne_bytes());
            data.extend(seq.to_ne_bytes());
            data.extend([NO_OPERATION, 0, 1, 0]);
        }
        let mut seen = Vec::new();
        for_each_request(&data, true, true, true, |op, _, body, time, seq| {
            seen.push((op, body.len(), time, seq));
        });
        assert_eq!(
            seen,
            vec![
                (NO_OPERATION, 0, 1234, Some(7)),
                (NO_OPERATION, 0, 99, Some(8))
            ]
        );
        // a header cut short ends the run
        let mut seen = 0;
        for_each_request(&data[..6], true, true, true, |_, _, _, _, _| seen += 1);
        assert_eq!(seen, 0);
    }

    /// Whether `program` is on PATH.
    fn installed(program: &str) -> bool {
        std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
    }

    /// The context as the agent creates it, on the three stock engines'
    /// real servers (each skipped where it is not installed; one that is
    /// installed must start): created without the server refusing or
    /// aborting, and every kind of fact read from a client's real requests,
    /// in order, with the grabs' real reply statuses.
    #[test]
    fn the_context_is_created_and_every_fact_read_on_xvfb_xvnc_and_xwayland() {
        use crate::config::EngineType;
        for (engine, program) in [
            (EngineType::Xvfb, "Xvfb"),
            (EngineType::Xvnc, "Xvnc"),
            (EngineType::Xwayland, "Xwayland"),
        ] {
            if !installed(program) {
                eprintln!("skipped {program}: not installed here");
                continue;
            }
            let server = crate::xvfb::tests::TestXvfb::start_engine(engine)
                .unwrap_or_else(|| panic!("{program} is installed but did not start"));
            facts_on(server, program);
        }
    }

    fn facts_on(server: crate::xvfb::tests::TestXvfb, program: &str) {
        use std::io::IoSlice;
        use x11rb::CURRENT_TIME;
        use x11rb::NONE;
        use x11rb::protocol::xfixes::ConnectionExt as _;
        use x11rb::protocol::xinput::{self, ConnectionExt as _};
        use x11rb::protocol::xproto::{
            ButtonIndex, ClientMessageData, ClientMessageEvent, ConnectionExt as _,
            CreateWindowAux, EventMask, GrabMode, GrabStatus, KeyPressEvent, ModMask, ScreenSaver,
            WindowClass,
        };
        let rec = server.connect();
        let ext = Extensions::of(&rec).unwrap();
        assert!(
            ext.wm.xinput.is_some() && ext.wm.xfixes.is_some() && ext.wm.saver.is_some(),
            "{program}: {ext:?}"
        );
        rec.extension_information(record::X11_EXTENSION_NAME)
            .unwrap()
            .expect("RECORD");
        record::query_version(&rec, 1, 13).unwrap().reply().unwrap();
        let messages = message_types(&rec).unwrap();
        let ctx = create_context(&rec, &ext).expect("the context is created");
        let (tx, rx) = std::sync::mpsc::channel();
        let wm = ext.wm;
        let c = server.connect();
        // gives the clients that ask for their keyboard's state the reverse
        // master, as the RECORD thread does
        let mut adopts = classifier(Some(server.connect()), 1);
        // two desktop drivers (this process is the bridge's own to the
        // classifier, so it is told)
        let drivers = [server.connect(), server.connect()];
        for d in &drivers {
            let base = d.setup().resource_id_base;
            let who = Who {
                base,
                class: Class::Driver,
                name: "x0vncserver".into(),
                program: "python3/x0vncserver".into(),
                pid: Some(1),
            };
            adopts.known.insert(base, Arc::new(who));
        }
        let maker = server.connect();
        let xi = maker.xinput_xi_query_version(2, 2).unwrap();
        xi.reply().unwrap();
        let reverse = crate::xvfb::reverse::create_master(&maker)
            .expect("the reverse master")
            .pointer;
        let screen = {
            let s = c.setup();
            (s.roots[0].root, s.resource_id_mask)
        };
        let reader = std::thread::spawn(move || {
            let mut facts = wmfacts::Reader::new(wm, messages, 1)
                .screen(screen.0, screen.1)
                .adopter(adopts.base());
            let Ok(replies) = rec.record_enable_context(ctx) else {
                return;
            };
            for r in replies {
                let Ok(r) = r else {
                    return;
                };
                if r.category == START_OF_DATA && tx.send(None).is_err() {
                    return;
                }
                facts.record(&r);
                adopts.adopt_asking(&mut facts, Some(reverse));
                for f in facts.take() {
                    if tx.send(Some(f)).is_err() {
                        return;
                    }
                }
            }
        });
        let wait = Duration::from_secs(10);
        assert_eq!(
            rx.recv_timeout(wait).unwrap(),
            None,
            "{program}: StartOfData"
        );

        let base = c.setup().resource_id_base;
        let root = c.setup().roots[0].root;
        let saver = ext.wm.saver.unwrap();
        c.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        c.xfixes_query_version(5, 0).unwrap().reply().unwrap();
        let window = |c: &RustConnection| {
            let w = c.generate_id().unwrap();
            c.create_window(
                0,
                w,
                root,
                0,
                0,
                100,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
            w
        };
        let (w, unmapped) = (window(&c), window(&c));
        c.map_window(w).unwrap();
        let atom = |name: &[u8]| c.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let xdnd_status = atom(b"XdndStatus");
        let (xim_protocol, xim_moredata) = (atom(b"_XIM_PROTOCOL"), atom(b"_XIM_MOREDATA"));
        let a = GrabMode::ASYNC;
        let status = |s: GrabStatus| u8::from(s);
        // each request below is one fact
        let s = c
            .grab_keyboard(true, w, CURRENT_TIME, a, a)
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(s, GrabStatus::SUCCESS, "{program}");
        c.ungrab_keyboard(CURRENT_TIME).unwrap();
        let s = c
            .grab_keyboard(false, unmapped, CURRENT_TIME, a, a)
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(s, GrabStatus::NOT_VIEWABLE, "{program}");
        let s = c
            .grab_pointer(
                false,
                w,
                EventMask::BUTTON_PRESS,
                a,
                a,
                w,
                NONE,
                CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(s, GrabStatus::SUCCESS, "{program}");
        c.change_active_pointer_grab(NONE, CURRENT_TIME, EventMask::BUTTON_RELEASE)
            .unwrap();
        c.ungrab_pointer(CURRENT_TIME).unwrap();
        c.grab_button(
            false,
            w,
            EventMask::BUTTON_PRESS,
            a,
            a,
            NONE,
            NONE,
            ButtonIndex::M3,
            ModMask::ANY,
        )
        .unwrap();
        c.ungrab_button(ButtonIndex::M3, w, ModMask::ANY).unwrap();
        c.grab_key(true, root, ModMask::M4, 75u8, a, a).unwrap();
        c.ungrab_key(75u8, root, ModMask::M4).unwrap();
        c.warp_pointer(NONE, root, 0, 0, 0, 0, 10, 20).unwrap();
        // an XdndStatus; then XIM's messages, as an input method sends a
        // commit of "pw" (format 8), a longer message's notification (32)
        // and a divided one: no facts, as a synthetic key press is none
        let cm = ClientMessageEvent::new(32, w, xdnd_status, [w, 1, 0, 0, 0]);
        c.send_event(false, w, EventMask::NO_EVENT, cm).unwrap();
        let mut commit = [0u8; 20];
        commit[..14].copy_from_slice(&[63, 0, 3, 0, 1, 0, 1, 0, 2, 0, 2, 0, b'p', b'w']);
        for (format, type_) in [(8, xim_protocol), (32, xim_protocol), (8, xim_moredata)] {
            let data: ClientMessageData = if format == 8 {
                commit.into()
            } else {
                [2u32, 32, xim_protocol, 0, 0].into()
            };
            let cm = ClientMessageEvent::new(format, w, type_, data);
            c.send_event(false, w, EventMask::NO_EVENT, cm).unwrap();
        }
        let key = KeyPressEvent {
            response_type: x11rb::protocol::xproto::KEY_PRESS_EVENT,
            detail: 38,
            sequence: 0,
            time: 0,
            root,
            event: w,
            child: NONE,
            root_x: 1,
            root_y: 1,
            event_x: 1,
            event_y: 1,
            state: Default::default(),
            same_screen: true,
        };
        c.send_event(true, w, EventMask::KEY_PRESS, key).unwrap();
        c.force_screen_saver(ScreenSaver::RESET).unwrap();
        c.xinput_xi_warp_pointer(NONE, root, 0, 0, 0, 0, 30 << 16, 40 << 16, 2u16)
            .unwrap();
        let mask = [u32::from(xinput::XIEventMask::KEY_PRESS)];
        let s = c
            .xinput_xi_grab_device(
                w,
                CURRENT_TIME,
                NONE,
                3u16,
                a,
                a,
                xinput::GrabOwner::NO_OWNER,
                &mask,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(s, GrabStatus::SUCCESS, "{program}");
        c.xinput_xi_ungrab_device(CURRENT_TIME, 3u16).unwrap();
        c.xinput_xi_passive_grab_device(
            CURRENT_TIME,
            root,
            NONE,
            75,
            3u16,
            xinput::GrabType::KEYCODE,
            xinput::GrabMode22::ASYNC,
            a,
            xinput::GrabOwner::NO_OWNER,
            &mask,
            &[0, 0x10],
        )
        .unwrap()
        .reply()
        .unwrap();
        c.xinput_xi_passive_ungrab_device(root, 75, 3u16, xinput::GrabType::KEYCODE, &[0, 0x10])
            .unwrap();
        c.xfixes_hide_cursor(w).unwrap();
        c.xfixes_show_cursor(w).unwrap();
        // XScreenSaverSuspend by hand (x11rb's screensaver feature is off):
        // on, off, and one a word too long (a BadLength: no fact)
        let suspend = |on: u32, words: u16| {
            let mut r = vec![saver, wmfacts::SCREEN_SAVER_SUSPEND];
            r.extend(words.to_ne_bytes());
            r.extend(on.to_ne_bytes());
            r.resize(usize::from(words) * 4, 0);
            let _ = c
                .send_request_without_reply(&[IoSlice::new(&r)], vec![])
                .unwrap();
        };
        suspend(1, 2);
        suspend(0, 2);
        suspend(1, 3);
        // the client has a top-level, asks for its keyboard's state, and only
        // then gets the master; again after it, then the second is heard
        use x11rb::protocol::xkb::{self, ConnectionExt as _};
        c.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        let select_state = |c: &RustConnection| {
            c.xkb_select_events(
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
        };
        let pointer = |c: &RustConnection, w: u32| {
            let p = c.xinput_xi_get_client_pointer(w).unwrap();
            p.reply().unwrap().deviceid
        };
        let adopted = |c: &RustConnection, w: u32| {
            let start = Instant::now();
            while pointer(c, w) != reverse {
                assert!(start.elapsed() < wait, "{program}: {w:#x} is not adopted");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        select_state(&c);
        adopted(&c, w);
        select_state(&c);
        let override_redirect = |c: &RustConnection| {
            c.xkb_use_extension(1, 0).unwrap().reply().unwrap();
            c.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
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
            w
        };
        // VNC servers, whose XTest is the desktop's and goes to the keyboard
        // and pointer they have, with only override-redirect windows: one
        // that asks for the state before it has one, as RealVNC's vncagent
        // (all three XKB events with all their details), and one after
        let core = pointer(&maker, x11rb::NONE);
        let [d, _] = &drivers;
        d.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        let events = xkb::EventType::NEW_KEYBOARD_NOTIFY
            | xkb::EventType::MAP_NOTIFY
            | xkb::EventType::STATE_NOTIFY;
        let maps = xkb::MapPart::from(0xffu16);
        d.xkb_select_events(
            xkb::ID::USE_CORE_KBD.into(),
            xkb::EventType::from(0u16),
            events,
            maps,
            maps,
            &xkb::SelectEventsAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        let driven = drivers.each_ref().map(&override_redirect);
        select_state(&drivers[1]);
        // GTK 4's order: an override-redirect leader window, the selection
        // right after it. It gets the master for that, before any top-level
        let g = server.connect();
        let leader = override_redirect(&g);
        select_state(&g);
        adopted(&g, leader);
        // (asked before it, so looked at before it)
        for (d, w) in drivers.iter().zip(driven) {
            assert_eq!(pointer(d, w), core, "{program}: a desktop driver's");
        }
        // everything above was handled; then the client goes
        c.get_input_focus().unwrap().reply().unwrap();
        drop(c);

        // Xorg sends RECORD's data when it flushes output to any client, and
        // a client's end makes no output: another client's round trip does
        let other = server.connect();
        let mut got = Vec::new();
        let mut others = Vec::new();
        let start = std::time::Instant::now();
        while got
            .last()
            .is_none_or(|f: &wmfacts::Fact| f.what != wmfacts::What::ClientGone)
        {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(f)) if f.client == base => got.push(f),
                Ok(f) => others.extend(f.map(|f| (f.client, f.what))),
                Err(_) if start.elapsed() < wait => {
                    other.get_input_focus().unwrap().reply().unwrap();
                }
                Err(e) => panic!("{program}: {e}; facts so far: {got:#?}"),
            }
        }
        let names: Vec<&str> = got.iter().map(|f| f.what.name()).collect();
        assert_eq!(
            names,
            [
                "GrabKeyboard",
                "UngrabKeyboard",
                "GrabKeyboard",
                "GrabPointer",
                "ChangeActivePointerGrab",
                "UngrabPointer",
                "GrabButton",
                "UngrabButton",
                "GrabKey",
                "UngrabKey",
                "WarpPointer",
                "SendEvent(ClientMessage)",
                "ForceScreenSaver",
                "XIWarpPointer",
                "XIGrabDevice",
                "XIUngrabDevice",
                "XIPassiveGrabDevice",
                "XIPassiveUngrabDevice",
                "XFixesHideCursor",
                "XFixesShowCursor",
                "ScreenSaverSuspend",
                "ScreenSaverSuspend",
                "LateKeyboard",
                "LateKeyboard",
                "ClientGone",
            ],
            "{program}"
        );
        use wmfacts::What;
        let ok = status(GrabStatus::SUCCESS);
        assert!(
            matches!(got[0].what, What::GrabKeyboard { window, status, .. } if window == w && status == ok)
        );
        assert!(
            matches!(got[2].what, What::GrabKeyboard { window, status, .. }
            if window == unmapped && status == u8::from(GrabStatus::NOT_VIEWABLE))
        );
        assert!(
            matches!(got[3].what, What::GrabPointer { confine_to, status, .. } if confine_to == w && status == ok)
        );
        assert!(
            matches!(got[8].what, What::GrabKey { window, key: 75, modifiers: 0x40, .. } if window == root)
        );
        assert!(
            matches!(got[10].what, What::WarpPointer { dst, dst_x: 10, dst_y: 20, .. } if dst == root)
        );
        let items: Vec<u8> = [w, 1, 0, 0, 0]
            .iter()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        assert!(
            matches!(got[11].what, What::ClientMessage { window, message: wmfacts::Message::XdndStatus,
                message_type, format: 32, data, .. }
                if window == w && message_type == xdnd_status && data[..] == items[..]),
            "{:?}",
            got[11]
        );
        assert!(
            matches!(got[13].what, What::XiWarpPointer { deviceid: 2, dst_x, dst_y, .. }
            if dst_x == 30 << 16 && dst_y == 40 << 16)
        );
        assert!(
            matches!(got[14].what, What::XiGrabDevice { deviceid: 3, status, .. } if status == ok)
        );
        assert!(
            matches!(&got[16].what, What::XiPassiveGrab { detail: 75, grab_type: 1, modifiers, .. }
                if modifiers == &[0, 0x10])
        );
        assert_eq!(got[20].what, What::ScreenSaverSuspend { suspend: true });
        assert_eq!(got[21].what, What::ScreenSaverSuspend { suspend: false });
        assert_eq!(
            [&got[22].what, &got[23].what],
            [
                &What::LateKeyboard {
                    window: w,
                    parts: 0x3fff
                },
                &What::LateKeyboard {
                    window: w,
                    parts: 0
                }
            ]
        );
        assert_eq!(
            others,
            [(
                g.setup().resource_id_base,
                What::LateKeyboard {
                    window: leader,
                    parts: 0x3fff
                }
            )],
            "{program}"
        );
        // in the server's time order
        assert!(got.windows(2).take(23).all(|p| p[0].time <= p[1].time));
        eprintln!(
            "{program}: RECORD context created; {} facts in order, the client's end after {} ms of round trips",
            got.len(),
            start.elapsed().as_millis()
        );
        drop(other);
        drop(server);
        reader.join().unwrap();
    }
}
