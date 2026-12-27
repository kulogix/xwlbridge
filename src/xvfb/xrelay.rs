//! `-clipboard xwayland`: the selections of the engine's clients relayed X to
//! X with the desktop's own Xwayland, which mutter keeps in step with the
//! Wayland clipboard and primary selection itself.
//!
//! Unlike the remote-desktop clipboard (mutter's `SetSelection`/
//! `SelectionRead`), this needs no session, so it works while capture is
//! stopped and shows no sharing indicator; and since both ends speak X, every
//! target goes through unchanged (images, HTML, URI lists, not only text), and
//! PRIMARY too.
//!
//! For each selection the relay is a proxy owner: when a client on one display
//! takes it, the relay takes it on the other, and answers each conversion
//! there by converting from the real owner on demand. No value is kept once it
//! has been handed over: an owner may change what it answers (its text, its
//! TARGETS) without taking the selection again, as x11vnc and Tk do, and
//! nothing tells us. So a reader gets what the owner has after it asked, as on
//! one X server.
//!
//! The whole value is fetched before a reader gets any of it (up to
//! [`MAX_SELECTION_BYTES`]), and the fetch runs to its end whatever becomes of
//! the reader: one that stops early cannot cut the next one short. A reader
//! that comes while the owner is busy with a fetch waits for the end of it, and
//! the owner is asked for it then ([`Relay::busy`]): some owners serve one
//! request at a time and drop the others meanwhile (xclip during INCR), or lose
//! their place in the first. Readers that wait for the same target share the
//! next fetch: the owner is asked after the last of them came.
//!
//! Atoms are per display, so target names, property types and atom-valued data
//! (TARGETS) are translated by name; only these names are remembered. Values
//! larger than one request go out incrementally (INCR), and INCR answers are
//! read the same way; one that ends with no bytes is a 0-byte value, answered
//! as a 0-length property at once, and an owner that goes away mid-transfer is
//! refused at once, not when a timeout expires.
//! An INCR answer over [`MAX_SELECTION_BYTES`] is not collected: it is streamed
//! straight through to the requestor, one chunk at a time, each asked from the
//! owner only once the requestor has taken the previous one. The owner's
//! 0-length chunk ends it; an aborted stream is never terminated.
//!
//! Our own ownership comes back from each display as an owner change naming
//! a window of ours, which is how the relay tells it from a real one (no loop).
//!
//! Clients of the two displays can take the same selection at nearly the same
//! time, so that our request to own it for the one is on its way while the
//! other takes it. The selection then goes to who took it last, on both
//! displays, as on one X server: we own it as of the time the real owner took
//! it (the two servers stamp with one clock), so a server ignores our request
//! when a client there took it later, and the sequence number of that client's
//! event says that our request came after it ([`Relay::displaced`]). Without
//! that both displays could end up with us as the owner, and nobody with the
//! value. (A server also ignores a request that is ahead of its clock, which
//! can be a tick behind the other's: see [`reached`].)

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection, SequenceNumber};
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEvent, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent,
    Window, WindowClass,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use super::AnyError;
use crate::bridge::Server;
use crate::bridge::clipboard::MAX_SELECTION_BYTES;
use crate::bridge::event::time_cmp;
use crate::uidisplay::UiDisplay;

const ENGINE: usize = 0;
const DESK: usize = 1;
const SIDE_NAMES: [&str; 2] = ["engine", "xwayland"];

/// A conversion the real owner hasn't finished in this long is refused.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10);
/// A conversion the real owner hasn't answered at all in this long is asked
/// again (up to [`MAX_RETRIES`] times): an owner busy with an INCR transfer
/// to someone else may drop other requests meanwhile (xclip does, while a
/// clipboard manager such as CopyQ reads a large value), and the desktop
/// then keeps its old clipboard.
const RETRY_AFTER: Duration = Duration::from_millis(400);
const MAX_RETRIES: u32 = 20;
/// At most this many bytes of values in transit are held at once (INCR
/// answers being collected, values going out in INCR steps); a conversion
/// that would need more is refused, so a client that asks for a large
/// selection over and over without reading the answers can't make us hold
/// gigabytes.
const INFLIGHT_CAP: usize = 128 << 20;
/// How much of a large value goes out per INCR step.
const CHUNK: usize = 256 * 1024;
/// Transfer properties on our window per display: how many conversions can
/// be in flight at once.
const RING: usize = 16;
/// How many readers per display may be waiting for a value at once.
const MAX_READERS: usize = 64;
/// Reconnect delays for the desktop side (Xwayland restarted, not up yet).
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(10);
/// Atoms below this are predefined (the same number on every server).
const LAST_PREDEFINED: Atom = 68;

fn other(side: usize) -> usize {
    1 - side
}

/// One display's end of the relay.
struct Side {
    conn: RustConnection,
    win: Window,
    /// The window we own each selection with, a child of `win` (so no
    /// top-level comes and goes): a selection is let go by destroying it,
    /// which cannot take it from a client that has it by then.
    owners: Vec<Window>,
    /// The display's time when we connected, if its server stamps with this
    /// host's monotonic clock as X servers do ([`host_time`]).
    connected: Option<u32>,
    /// The selections, by index into [`Relay::sels`].
    sel_atoms: Vec<Atom>,
    ring: Vec<Atom>,
    targets: Atom,
    timestamp: Atom,
    multiple: Atom,
    incr: Atom,
    names: HashMap<Atom, Vec<u8>>,
    atoms: HashMap<Vec<u8>, Atom>,
    max_req: usize,
}

impl Side {
    fn new(conn: RustConnection, screen: usize, sels: &[&str]) -> Result<Side, AnyError> {
        let root = conn.setup().roots[screen].root;
        conn.xfixes_query_version(5, 0)?.reply()?;
        let win = conn.generate_id()?;
        conn.create_window(
            0,
            win,
            root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        let intern = |n: &str| -> Result<Atom, AnyError> {
            Ok(conn.intern_atom(false, n.as_bytes())?.reply()?.atom)
        };
        let connected = host_time(&conn, win, intern("_XWLBRIDGE_RELAY_TIME")?)?;
        let mut owners = Vec::new();
        for _ in sels {
            owners.push(owner_window(&conn, win)?);
        }
        let mut sel_atoms = Vec::new();
        for s in sels {
            sel_atoms.push(intern(s)?);
        }
        let mut ring = Vec::new();
        for i in 0..RING {
            ring.push(intern(&format!("_XWLBRIDGE_RELAY_{i}"))?);
        }
        let (targets, timestamp, multiple, incr) = (
            intern("TARGETS")?,
            intern("TIMESTAMP")?,
            intern("MULTIPLE")?,
            intern("INCR")?,
        );
        for &a in &sel_atoms {
            conn.xfixes_select_selection_input(
                win,
                a,
                SelectionEventMask::SET_SELECTION_OWNER
                    | SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            )?;
        }
        let max_req = conn.maximum_request_bytes();
        conn.flush()?;
        Ok(Side {
            conn,
            win,
            owners,
            connected,
            sel_atoms,
            ring,
            targets,
            timestamp,
            multiple,
            incr,
            names: HashMap::new(),
            atoms: HashMap::new(),
            max_req,
        })
    }

    fn name(&mut self, atom: Atom) -> Result<Vec<u8>, AnyError> {
        if let Some(n) = self.names.get(&atom) {
            return Ok(n.clone());
        }
        let n = self.conn.get_atom_name(atom)?.reply()?.name;
        self.names.insert(atom, n.clone());
        self.atoms.insert(n.clone(), atom);
        Ok(n)
    }

    fn atom(&mut self, name: &[u8]) -> Result<Atom, AnyError> {
        if let Some(&a) = self.atoms.get(name) {
            return Ok(a);
        }
        let a = self.conn.intern_atom(false, name)?.reply()?.atom;
        self.atoms.insert(name.to_vec(), a);
        self.names.insert(a, name.to_vec());
        Ok(a)
    }

    fn sel_index(&self, atom: Atom) -> Option<usize> {
        self.sel_atoms.iter().position(|&a| a == atom)
    }

    /// Whether `w` is a window of ours, also one that is destroyed by now.
    fn is_ours(&self, w: Window) -> bool {
        let s = self.conn.setup();
        w & !s.resource_id_mask == s.resource_id_base
    }

    /// Lets go of selection `i` if it is still ours when the server gets to
    /// it, and tells the display's clients that its owner went away.
    fn renounce(&mut self, i: usize) -> Result<(), AnyError> {
        let new = owner_window(&self.conn, self.win)?;
        let old = std::mem::replace(&mut self.owners[i], new);
        self.conn.destroy_window(old)?;
        Ok(())
    }
}

/// A window to own a selection with.
fn owner_window(conn: &RustConnection, parent: Window) -> Result<Window, AnyError> {
    let w = conn.generate_id()?;
    conn.create_window(
        0,
        w,
        parent,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
    )?;
    Ok(w)
}

/// The time as an X server on this host has it, in ms: the monotonic clock, of
/// which the server may read the coarse kind if that ticks once a millisecond
/// or more often (`GetTimeInMillis`). This is the one that is behind.
fn clock_ms() -> u32 {
    // SAFETY: an all-zero timespec is valid, and the calls only write it
    let mut t: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe {
        let coarse = libc::CLOCK_MONOTONIC_COARSE;
        let c = if libc::clock_getres(coarse, &mut t) == 0 && t.tv_nsec <= 1_000_999 {
            coarse
        } else {
            libc::CLOCK_MONOTONIC
        };
        libc::clock_gettime(c, &mut t);
    }
    (t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000) as u32
}

/// Waits until every X server on this host has reached `time`, which another
/// one's clock has shown: a server ignores a request ahead of its own. That
/// takes a tick at most, 1 ms; `false` if it takes much longer.
fn reached(time: u32) -> bool {
    let start = Instant::now();
    while time_cmp(clock_ms(), time).is_lt() {
        if start.elapsed() > Duration::from_millis(20) {
            return false;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    true
}

/// The time of the display's server, `None` if it is not this host's
/// monotonic clock in ms: only then can the times of two servers be compared.
/// `win` has to report its property changes, and nothing else yet.
fn host_time(conn: &RustConnection, win: Window, prop: Atom) -> Result<Option<u32>, AnyError> {
    let before = clock_ms();
    conn.change_property8(PropMode::APPEND, win, prop, AtomEnum::STRING, &[])?;
    conn.flush()?;
    let at = loop {
        match conn.wait_for_event()? {
            Event::PropertyNotify(e) if e.window == win && e.atom == prop => break e.time,
            Event::Error(e) => return Err(format!("{:?}", e.error_kind).into()),
            _ => {}
        }
    };
    // (the precise clock is up to a tick ahead of ours)
    let ours = time_cmp(at, before).is_ge() && time_cmp(at, clock_ms().wrapping_add(2)).is_le();
    Ok(ours.then_some(at))
}

/// Translates `atom` of display `from` to the same-named atom of `to`.
fn translate(sides: &mut [Side; 2], from: usize, atom: Atom) -> Result<Atom, AnyError> {
    if atom <= LAST_PREDEFINED {
        return Ok(atom);
    }
    let name = sides[from].name(atom)?;
    sides[other(from)].atom(&name)
}

/// A conversion of the real owner on `src`, for one or more requestors on the
/// other display: asked, or waiting to be (see [`Forward::waiting`]).
struct Forward {
    sel: usize,
    src: usize,
    /// [`SelState::owners`] when it was asked first: once another client has
    /// taken the selection, the answer is the previous owner's, and nobody
    /// else has to wait for it.
    owner: u64,
    /// The property of the latest ask (and of the attempt that answered).
    prop: Atom,
    /// Every property this conversion has been asked on: a retry uses a
    /// fresh one, so the other attempts must not be reused while their
    /// answers may still arrive. None yet while it waits.
    props: Vec<Atom>,
    /// The target asked of the owner (an atom of `src`).
    target: Atom,
    /// Who gets the value: all of them came before the owner was asked. (A
    /// stream has one.)
    reqs: Vec<SelectionRequestEvent>,
    /// When the first of them came, or the owner last did something for it.
    since: Instant,
    /// When it was (last) asked, and how often it was asked again.
    asked: Instant,
    /// It was asked while the owner answered another one in INCR steps, which
    /// is over: ask again at once, the owner may have dropped it.
    dropped: bool,
    retries: u32,
    /// The value so far, once the owner answered with INCR: (type, format, bytes).
    incr: Option<(Atom, u8, Vec<u8>)>,
    /// An INCR answer over [`MAX_SELECTION_BYTES`] is streamed straight to the
    /// requestor instead of being collected: the incoming and outgoing INCR
    /// transfers are paced by each other, so `incr` stays unused and at most
    /// one chunk waits here.
    stream: Option<StreamIn>,
}

impl Forward {
    /// A conversion for `reqs`, not asked yet.
    fn new(src: usize, sel: usize, target: Atom, reqs: Vec<SelectionRequestEvent>) -> Forward {
        let now = Instant::now();
        Forward {
            sel,
            src,
            owner: 0,
            prop: NONE,
            props: Vec::new(),
            target,
            reqs,
            since: now,
            asked: now,
            dropped: false,
            retries: 0,
            incr: None,
            stream: None,
        }
    }

    /// Not asked yet: the owner is at work on another one.
    fn waiting(&self) -> bool {
        self.props.is_empty()
    }

    /// Whether `o` is what this one, a stream, is passed on through.
    fn streams_to(&self, o: &Outgoing) -> bool {
        o.stream.is_some()
            && o.side == other(self.src)
            && self
                .reqs
                .iter()
                .any(|r| r.requestor == o.requestor && r.property == o.property)
    }
}

struct StreamIn {
    /// Chunks from the owner waiting for the requestor to take the previous
    /// one, in order; an empty chunk is the end of the value. Normally at most
    /// one, but a buffered value that switched to streaming may already have
    /// had the owner asked for the next chunk.
    pending: Vec<(Atom, u8, Vec<u8>)>,
}

/// A value going out to a requestor in INCR steps.
struct Outgoing {
    side: usize,
    requestor: Window,
    property: Atom,
    type_: Atom,
    format: u8,
    data: Arc<[u8]>,
    offset: usize,
    /// The final zero-length step was written.
    finished: bool,
    since: Instant,
    /// Streaming from an INCR answer over the cap: the owner's transfer
    /// property, deleted to ask for the next chunk once the requestor has
    /// taken the previous one. `data` then holds at most one chunk.
    stream: Option<Atom>,
    /// The current chunk has been taken and the next one is awaited.
    waiting: bool,
    /// A streaming transfer's INCR header has been taken by the requestor;
    /// nothing may be written into its property before that.
    header_done: bool,
}

/// A request of ours to own a selection on a display.
#[derive(Clone, Copy)]
struct Ask {
    /// Its number on that connection: an event with a smaller one was sent
    /// before the server got to it.
    seq: SequenceNumber,
    /// The time it named, or `None` for the server's own (`CURRENT_TIME`)
    /// until the event of our ownership tells it.
    time: Option<u32>,
}

#[derive(Default, Clone, Copy)]
struct SelState {
    /// The display whose client really owns it; we own it on the other.
    source: Option<usize>,
    /// When (each display's X time) we became the owner there, for TIMESTAMP.
    since: [Option<u32>; 2],
    /// Our last request to own it on each display.
    asked: [Option<Ask>; 2],
    /// The selection's last change on a display where nobody has it now: a
    /// server ignores a request to own it that names an earlier time.
    free_since: [Option<u32>; 2],
    /// How many owners it has had.
    owners: u64,
}

struct Relay {
    sides: [Side; 2],
    /// Both servers stamp with the same clock, so a time of one can be named
    /// to the other.
    one_clock: bool,
    sels: Vec<SelState>,
    sel_names: Vec<&'static str>,
    forwards: Vec<Forward>,
    outgoing: Vec<Outgoing>,
    /// Transfer properties of conversions that were asked more than once:
    /// a late answer to an earlier ask may still come, so they are not used
    /// again for a while, and what arrives on them is thrown away (an INCR
    /// answer step by step, so the owner isn't left waiting).
    cooling: Vec<(usize, Atom, Instant)>,
    /// Conversions refused for [`INFLIGHT_CAP`] since the last log line, and
    /// when that was.
    capped: (u64, Option<Instant>),
    /// Test seam: [`MAX_SELECTION_BYTES`] lowered, so the over-cap and
    /// streaming paths are exercised without moving 64-80 MiB.
    #[cfg(test)]
    test_value_cap: usize,
    /// Test seam: why a conversion was last refused, for diagnosing a flake.
    #[cfg(test)]
    refusal: std::cell::Cell<Option<&'static str>>,
}

/// Starts the relay on its own thread. `engine` is a connection to the
/// engine's display made before the agent watches who connects (so the
/// relay's own connection never counts as a client to start capture for).
pub fn spawn(server: Arc<Server>, engine: (RustConnection, usize), desk: UiDisplay) {
    let mut sels = vec!["CLIPBOARD"];
    if !server.config.noprimary {
        sels.push("PRIMARY");
    }
    let _ = std::thread::Builder::new().name("xwayland-clip".into()).spawn(move || {
        let (conn, screen) = engine;
        let mut engine = match Side::new(conn, screen, &sels) {
            Ok(s) => Some(s),
            Err(e) => {
                crate::warning!("xvfb: clipboard relay: engine side: {e}; no clipboard");
                return;
            }
        };
        let mut delay = RETRY_MIN;
        let mut warned = false;
        loop {
            let desk_side = connect(&desk).and_then(|(c, s)| Side::new(c, s, &sels));
            match desk_side {
                Ok(d) => {
                    crate::log!(
                        "xvfb: clipboard relayed with the desktop's Xwayland ({}): {}",
                        desk.display.to_string_lossy(),
                        sels.join(", ")
                    );
                    delay = RETRY_MIN;
                    warned = false;
                    let e = engine.take().expect("kept between runs");
                    let one_clock = e.connected.is_some() && d.connected.is_some();
                    if !one_clock {
                        crate::cliplog!("relay: the X servers' clocks differ; their times are not compared");
                    }
                    let mut relay = Relay {
                        sides: [e, d],
                        one_clock,
                        sels: vec![SelState::default(); sels.len()],
                        sel_names: sels.clone(),
                        forwards: Vec::new(),
                        outgoing: Vec::new(),
                        cooling: Vec::new(),
                        capped: (0, None),
                        #[cfg(test)]
                        test_value_cap: MAX_SELECTION_BYTES,
                        #[cfg(test)]
                        refusal: std::cell::Cell::new(None),
                    };
                    let err = relay.run();
                    let [mut e, _] = relay.sides;
                    match err {
                        Failed::Engine(err) => {
                            crate::warning!("xvfb: clipboard relay: lost the engine display: {err}");
                            return;
                        }
                        Failed::Desk(err) => {
                            crate::warning!("xvfb: clipboard relay: lost Xwayland ({err}); reconnecting");
                            // nothing on the engine side may keep pointing at a
                            // desktop owner we can no longer reach
                            for i in 0..e.owners.len() {
                                let _ = e.renounce(i);
                            }
                            let _ = e.conn.flush();
                            engine = Some(e);
                        }
                    }
                }
                Err(err) => {
                    if !warned {
                        crate::warning!(
                            "xvfb: clipboard relay: can't reach the desktop's Xwayland {} ({err}); retrying",
                            desk.display.to_string_lossy()
                        );
                        warned = true;
                    }
                }
            }
            // keep the engine connection's events drained meanwhile
            if let Some(e) = engine.as_ref() {
                while let Ok(Some(_)) = e.conn.poll_for_event() {}
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(RETRY_MAX);
        }
    });
}

/// Whether the desktop's X display answers (mutter starts its Xwayland on
/// the first connection, which this may be).
pub fn reachable(d: &UiDisplay) -> bool {
    connect(d).is_ok()
}

/// Connects to `d` with its own authority file (not necessarily ours).
fn connect(d: &UiDisplay) -> Result<(RustConnection, usize), AnyError> {
    let name = d.display.to_string_lossy().into_owned();
    let parsed = x11rb_protocol::parse_display::parse_display(Some(&name))?;
    let screen = parsed.screen.into();
    let cookie = d
        .xauthority
        .as_ref()
        .and_then(|f| std::fs::read(f).ok())
        .and_then(|data| cookie_for(&data, parsed.display));
    let mut last: Option<std::io::Error> = None;
    for addr in parsed.connect_instruction() {
        match DefaultStream::connect(&addr) {
            Ok((stream, _)) => {
                let (n, c) = cookie.clone().unwrap_or_default();
                return Ok((
                    RustConnection::connect_to_stream_with_auth_info(stream, screen, n, c)?,
                    screen,
                ));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or_else(|| "no address to connect to".into(), Into::into))
}

/// The MIT-MAGIC-COOKIE-1 for local display `number` in an Xauthority file.
fn cookie_for(mut data: &[u8], number: u16) -> Option<(Vec<u8>, Vec<u8>)> {
    fn field<'a>(d: &mut &'a [u8]) -> Option<&'a [u8]> {
        let n = u16::from_be_bytes([*d.first()?, *d.get(1)?]) as usize;
        let f = d.get(2..2 + n)?;
        *d = &d[2 + n..];
        Some(f)
    }
    let want = number.to_string();
    while data.len() >= 2 {
        let family = u16::from_be_bytes([data[0], data[1]]);
        data = &data[2..];
        let _address = field(&mut data)?;
        let num = field(&mut data)?;
        let name = field(&mut data)?;
        let cookie = field(&mut data)?;
        // 256 = FamilyLocal, 65535 = FamilyWild
        if (family == 256 || family == 65535)
            && (num.is_empty() || num == want.as_bytes())
            && name == b"MIT-MAGIC-COOKIE-1"
        {
            return Some((name.to_vec(), cookie.to_vec()));
        }
    }
    None
}

/// Why the relay loop ended.
enum Failed {
    Engine(AnyError),
    Desk(AnyError),
}

impl Relay {
    /// Records why a conversion was refused, for a failing test's message.
    #[cfg(test)]
    fn note_refusal(&self, why: &'static str) {
        let _ = why;
        #[cfg(test)]
        {
            self.refusal.set(Some(why));
        }
    }

    /// The value size over which an INCR answer is streamed rather than
    /// collected. Tests lower it through the `test_value_cap` seam.
    fn value_cap(&self) -> usize {
        #[cfg(test)]
        {
            self.test_value_cap
        }
        #[cfg(not(test))]
        {
            MAX_SELECTION_BYTES
        }
    }

    fn run(&mut self) -> Failed {
        if let Err(e) = self.initial_sync() {
            return Failed::Desk(e);
        }
        loop {
            for side in [ENGINE, DESK] {
                loop {
                    let (ev, seq) = match self.sides[side].conn.poll_for_event_with_sequence() {
                        Ok(Some(ev)) => ev,
                        Ok(None) => break,
                        Err(e) => return fail(side, e.into()),
                    };
                    if let Err(e) = self.handle(side, ev, seq) {
                        // a reply error names the display it came from; any
                        // other failure is a lost connection: tell them apart
                        // by which connection still answers
                        let bad = if self.sides[DESK]
                            .conn
                            .get_input_focus()
                            .is_ok_and(|c| c.reply().is_ok())
                        {
                            ENGINE
                        } else {
                            DESK
                        };
                        if self.sides[bad]
                            .conn
                            .get_input_focus()
                            .is_ok_and(|c| c.reply().is_ok())
                        {
                            crate::cliplog!("relay: {e} (continuing)");
                            continue;
                        }
                        return fail(bad, e);
                    }
                }
            }
            self.expire();
            for side in [ENGINE, DESK] {
                if let Err(e) = self.sides[side].conn.flush() {
                    return fail(side, e.into());
                }
            }
            let mut pfds = [
                libc::pollfd {
                    fd: self.sides[ENGINE].conn.stream().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.sides[DESK].conn.stream().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // while a conversion waits for its owner, wake often enough to ask
            // it again (see RETRY_AFTER)
            let timeout = if self.forwards.iter().any(|f| f.incr.is_none()) {
                50
            } else {
                1000
            };
            unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout) };
            for (side, p) in pfds.iter().enumerate() {
                if p.revents & (libc::POLLHUP | libc::POLLERR) != 0 && p.revents & libc::POLLIN == 0
                {
                    return fail(side, "connection closed".into());
                }
            }
        }
    }

    /// Whoever owns a selection now (the desktop first: that is what the
    /// person copied last) gets proxied on the other display, unless a client
    /// took it there since we connected.
    fn initial_sync(&mut self) -> Result<(), AnyError> {
        let time = self.sides[DESK].connected;
        for i in 0..self.sels.len() {
            for side in [DESK, ENGINE] {
                let s = &self.sides[side];
                let owner = s.conn.get_selection_owner(s.sel_atoms[i])?.reply()?.owner;
                if owner != NONE && !s.is_ours(owner) {
                    self.took(side, i, time)?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Handles an event of display `side`; `seq` is the number of our last
    /// request that its server had carried out when it sent it.
    fn handle(&mut self, side: usize, ev: Event, seq: SequenceNumber) -> Result<(), AnyError> {
        match ev {
            Event::XfixesSelectionNotify(e) => {
                let Some(i) = self.sides[side].sel_index(e.selection) else {
                    return Ok(());
                };
                let time = e.selection_timestamp;
                if self.sides[side].is_ours(e.owner) {
                    // our own proxy ownership coming back
                    let s = &mut self.sels[i];
                    s.since[side] = Some(time);
                    s.free_since[side] = None;
                    if let Some(a) = s.asked[side].as_mut().filter(|a| a.seq == seq) {
                        a.time = Some(time);
                    }
                } else if e.owner == NONE {
                    self.sels[i].free_since[side] = Some(time);
                    if self.sels[i].source == Some(side) {
                        crate::cliplog!(
                            "relay: {} {}: owner gone",
                            SIDE_NAMES[side],
                            self.sel_names[i]
                        );
                        self.owner_gone(side, i);
                        self.sels[i].source = None;
                        let released = e.subtype == SelectionEvent::SET_SELECTION_OWNER;
                        self.disown(other(side), i, released)?;
                    } else if self.sels[i].source.is_some() && self.ignored(side, i, time, seq) {
                        // the client that had it let it go before the server
                        // got to our request, and later than that one said
                        self.own(side, i, Some(time))?;
                    }
                } else if self.displaced(side, i, time, seq) {
                    crate::cliplog!(
                        "relay: {} {}: taken by window {:#x}, and then by {}'s owner",
                        SIDE_NAMES[side],
                        self.sel_names[i],
                        e.owner,
                        SIDE_NAMES[other(side)]
                    );
                } else {
                    crate::cliplog!(
                        "relay: {} {}: taken by window {:#x}",
                        SIDE_NAMES[side],
                        self.sel_names[i],
                        e.owner
                    );
                    self.sels[i].free_since[side] = None;
                    self.took(side, i, Some(time))?;
                }
            }
            Event::SelectionRequest(e) if self.sides[side].is_ours(e.owner) => {
                self.request(side, e)?
            }
            Event::SelectionNotify(e) if e.requestor == self.sides[side].win => {
                self.answered(side, e)?
            }
            Event::PropertyNotify(e) => {
                if e.window == self.sides[side].win && e.state == Property::NEW_VALUE {
                    self.incr_chunk(side, e.atom)?;
                } else if e.state == Property::DELETE {
                    self.incr_next(side, e.window, e.atom)?;
                }
            }
            Event::DestroyNotify(e) => self.reader_gone(side, e.window, None)?,
            Event::Error(e) => {
                crate::cliplog!("relay: {} X error {:?}", SIDE_NAMES[side], e.error_kind);
                if e.error_kind == ErrorKind::Window {
                    self.reader_gone(side, e.bad_value, None)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// A client on `side` took selection `i` at `time`: own it on the other
    /// display.
    fn took(&mut self, side: usize, i: usize, time: Option<u32>) -> Result<(), AnyError> {
        self.sels[i].source = Some(side);
        self.sels[i].owners += 1;
        self.own(other(side), i, time)
    }

    /// Refuses everybody who waits for `f`.
    fn refuse_all(&self, f: &Forward, why: &'static str) {
        #[cfg(test)]
        self.note_refusal(why);
        #[cfg(not(test))]
        let _ = why;
        let side = other(f.src);
        for r in &f.reqs {
            // (a lost connection shows when it is next read)
            let _ = refuse(&self.sides[side].conn, r);
            let _ = self.watch(side, r.requestor);
        }
    }

    /// Asks to hear of a requestor's window what we have to: that it goes
    /// away, as long as it waits for a value, and that it took a step of one.
    fn watch(&self, side: usize, w: Window) -> Result<(), AnyError> {
        let waits = |f: &Forward| other(f.src) == side && f.reqs.iter().any(|r| r.requestor == w);
        let mask = if self.sides[side].is_ours(w) {
            return Ok(());
        } else if self
            .outgoing
            .iter()
            .any(|o| o.side == side && o.requestor == w)
        {
            EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE
        } else if self.forwards.iter().any(waits) {
            EventMask::STRUCTURE_NOTIFY
        } else {
            EventMask::NO_EVENT
        };
        let aux = ChangeWindowAttributesAux::new().event_mask(mask);
        self.sides[side].conn.change_window_attributes(w, &aux)?;
        Ok(())
    }

    /// The requestor `w` on `side` is gone, or (`again`) it asks once more for
    /// something it has not got yet: the older answer is not for it any more.
    /// The next client may have the same window by its number, and would take
    /// that answer for its own. What the owner has begun goes on to its end.
    fn reader_gone(
        &mut self,
        side: usize,
        w: Window,
        again: Option<&SelectionRequestEvent>,
    ) -> Result<(), AnyError> {
        let mut k = 0;
        while k < self.forwards.len() {
            let f = &mut self.forwards[k];
            let streaming = f.stream.is_some();
            let before = f.reqs.len();
            if other(f.src) == side {
                f.reqs.retain(|r| {
                    r.requestor != w
                        || again.is_some_and(|e| {
                            r.property != e.property
                                || !streaming && (r.selection, r.target) != (e.selection, e.target)
                        })
                });
            }
            if f.reqs.is_empty() && before > 0 {
                if f.waiting() {
                    self.forwards.remove(k);
                    continue;
                }
                if streaming && self.drain(k, w)? {
                    continue;
                }
            }
            k += 1;
        }
        self.outgoing.retain(|o| {
            o.side != side || o.requestor != w || again.is_some_and(|e| o.property != e.property)
        });
        Ok(())
    }

    /// The reader `w` of stream `k` is gone: the owner is asked for the rest
    /// all the same, which is thrown away, so that it gets to the end and can
    /// serve the next one. Returns whether it was there already.
    fn drain(&mut self, k: usize, w: Window) -> Result<bool, AnyError> {
        let f = &mut self.forwards[k];
        let (src, prop) = (f.src, f.prop);
        let pending = f.stream.take().map_or_else(Vec::new, |s| s.pending);
        f.reqs.clear();
        f.since = Instant::now();
        f.incr = Some((NONE, 8, Vec::new()));
        // the owner waits for the last chunk to be taken, unless it was
        let to = |o: &&Outgoing| (o.side, o.requestor, o.stream) == (other(src), w, Some(prop));
        let passed_on = self.outgoing.iter().find(to);
        if !pending.is_empty() || passed_on.is_some_and(|o| !o.waiting && !o.data.is_empty()) {
            let s = &self.sides[src];
            s.conn.delete_property(s.win, prop)?;
        }
        let ended = pending.last().is_some_and(|(_, _, d)| d.is_empty());
        if ended {
            self.forwards.remove(k);
        }
        Ok(ended)
    }

    /// Asks to own selection `i` on `side` as of `time`, when the real owner
    /// took it on the other display: a client that took it here later keeps
    /// it, and its event makes it the real owner.
    fn own(&mut self, side: usize, i: usize, time: Option<u32>) -> Result<(), AnyError> {
        let time = time.filter(|_| self.one_clock).map(|t| {
            // never before the last change that we know of, our own included
            // (its owner's time may lie before it, as when we connected)
            let s = &self.sels[i];
            let known = [s.asked[side].and_then(|a| a.time), s.free_since[side]];
            known
                .into_iter()
                .flatten()
                .fold(t, |t, k| if time_cmp(k, t).is_gt() { k } else { t })
        });
        let time = time.filter(|&t| reached(t));
        let o = &self.sides[side];
        let at = time.unwrap_or(CURRENT_TIME);
        let c = o
            .conn
            .set_selection_owner(o.owners[i], o.sel_atoms[i], at)?;
        self.sels[i].asked[side] = Some(Ask {
            seq: c.sequence_number(),
            time,
        });
        Ok(())
    }

    /// A client took selection `i` on `side` at `time`: whether our last
    /// request to own it there took it from that client again. It did if the
    /// server got to it after the event (`seq`) and did not ignore it as
    /// older than the client's.
    fn displaced(&self, side: usize, i: usize, time: u32, seq: SequenceNumber) -> bool {
        self.sels[i].asked[side]
            .is_some_and(|a| a.seq > seq && a.time.is_none_or(|t| time_cmp(t, time).is_ge()))
    }

    /// Selection `i` changed on `side` at `time`: whether the server ignored
    /// our last request to own it there, which it got to after that (`seq`),
    /// as older than this change.
    fn ignored(&self, side: usize, i: usize, time: u32, seq: SequenceNumber) -> bool {
        self.sels[i].asked[side]
            .is_some_and(|a| a.seq > seq && a.time.is_some_and(|t| time_cmp(t, time).is_lt()))
    }

    /// The real owner of selection `i` on `side` went away: every conversion
    /// still waiting for it is refused now, not at [`TRANSFER_TIMEOUT`], so a
    /// requestor (and through it a Wayland reader) sees the failure at once
    /// instead of an empty success after the proxy ownership is dropped.
    fn owner_gone(&mut self, side: usize, i: usize) {
        let mut k = 0;
        while k < self.forwards.len() {
            let f = &self.forwards[k];
            if f.src != side || f.sel != i {
                k += 1;
                continue;
            }
            let f = self.forwards.remove(k);
            if f.stream.is_some() {
                // never finish a truncated stream: the requestor's own
                // timeout ends its side
                self.outgoing.retain(|o| !f.streams_to(o));
                crate::cliplog!(
                    "relay: {} {}: owner went away mid-stream; stream abandoned (no end)",
                    SIDE_NAMES[side],
                    self.sel_names[i]
                );
            } else {
                crate::cliplog!(
                    "relay: {} {}: owner went away mid-transfer; refusing",
                    SIDE_NAMES[side],
                    self.sel_names[i]
                );
                if f.retries > 0 {
                    for p in &f.props {
                        self.cooling.push((f.src, *p, Instant::now()));
                    }
                }
                self.refuse_all(&f, "owner went away");
            }
        }
    }

    /// Gives up our proxy ownership of selection `i` on `side`, if we still
    /// hold it when the server gets to it. `released`: the real owner gave the
    /// selection up, rather than going away with it. mutter makes a difference:
    /// it empties the desktop's clipboard for the one, and keeps the text of a
    /// program that has ended for the other.
    fn disown(&mut self, side: usize, i: usize, released: bool) -> Result<(), AnyError> {
        let Some(ask) = self.sels[i].asked[side] else {
            return Ok(());
        };
        match ask.time.filter(|_| released) {
            // as of the time we took it, as ICCCM has it: the server ignores
            // that when a client has taken the selection since
            Some(t) => {
                let s = &self.sides[side];
                s.conn.set_selection_owner(NONE, s.sel_atoms[i], t)?;
                Ok(())
            }
            None => self.sides[side].renounce(i),
        }
    }

    /// A requestor on `side` converts a selection we proxy there.
    fn request(&mut self, side: usize, e: SelectionRequestEvent) -> Result<(), AnyError> {
        let Some(i) = self.sides[side].sel_index(e.selection) else {
            #[cfg(test)]
            self.note_refusal("unknown selection");
            return refuse(&self.sides[side].conn, &e);
        };
        let src = other(side);
        if self.sels[i].source != Some(src) {
            #[cfg(test)]
            self.note_refusal("source not settled");
            return refuse(&self.sides[side].conn, &e);
        }
        let mut e = e;
        if e.property == NONE {
            // an obsolete requestor: the target doubles as the property
            e.property = e.target;
        }
        let s = &self.sides[side];
        if e.target == s.multiple {
            // MULTIPLE would need its atom-pair list relayed both ways; no
            // client of either display was seen to use it
            #[cfg(test)]
            self.note_refusal("MULTIPLE");
            return refuse(&s.conn, &e);
        }
        if e.target == s.timestamp {
            let since = self.sels[i].since[side].unwrap_or(e.time);
            s.conn.change_property32(
                PropMode::REPLACE,
                e.requestor,
                e.property,
                AtomEnum::INTEGER,
                &[since],
            )?;
            return notify(&s.conn, &e, e.property);
        }
        let readers = self.forwards.iter().filter(|f| f.src == src);
        if readers.map(|f| f.reqs.len()).sum::<usize>() >= MAX_READERS {
            crate::cliplog!("relay: too many conversions in flight; refusing one");
            #[cfg(test)]
            self.note_refusal("too many readers");
            return refuse(&self.sides[side].conn, &e);
        }
        let target = translate(&mut self.sides, side, e.target)?;
        self.reader_gone(side, e.requestor, Some(&e))?;
        let same = |f: &&mut Forward| f.waiting() && (f.src, f.sel, f.target) == (src, i, target);
        if let Some(f) = self.forwards.iter_mut().find(same) {
            f.reqs.push(e);
            return self.watch(side, e.requestor);
        }
        let f = Forward::new(src, i, target, vec![e]);
        if self.busy(&f).is_some() {
            crate::cliplog!(
                "relay: {} is busy; {} waits",
                SIDE_NAMES[src],
                SIDE_NAMES[side]
            );
            self.forwards.push(f);
        } else {
            self.ask(f)?;
        }
        self.watch(side, e.requestor)
    }

    /// The conversion that the owner has to be done with before it is asked
    /// for `f`: one that it answers in INCR steps, whatever the target, or
    /// one for the same target that it has not answered yet (which may turn
    /// out to be such a one). A stream is not waited for: its reader sets the
    /// pace, and may have stopped.
    fn busy(&self, f: &Forward) -> Option<&Forward> {
        let owner = self.sels[f.sel].owners;
        self.forwards.iter().find(|g| {
            !g.waiting()
                && g.stream.is_none()
                && (g.src, g.sel, g.owner) == (f.src, f.sel, owner)
                && (g.incr.is_some() || g.target == f.target)
        })
    }

    /// A transfer property on `src` that no conversion uses.
    fn free_prop(&self, src: usize) -> Option<Atom> {
        let in_use: Vec<Atom> = self
            .forwards
            .iter()
            .filter(|f| f.src == src)
            .flat_map(|f| f.props.iter().copied())
            .chain(self.cooling.iter().filter(|c| c.0 == src).map(|c| c.1))
            .collect();
        let ring = &self.sides[src].ring;
        ring.iter().copied().find(|p| !in_use.contains(p))
    }

    /// Asks the real owner for `f`.
    fn ask(&mut self, mut f: Forward) -> Result<(), AnyError> {
        let src = f.src;
        let Some(prop) = self.free_prop(src) else {
            crate::cliplog!("relay: too many conversions in flight; refusing one");
            self.refuse_all(&f, "no free ring property");
            return Ok(());
        };
        let s = &self.sides[src];
        s.conn.delete_property(s.win, prop)?;
        s.conn
            .convert_selection(s.win, s.sel_atoms[f.sel], f.target, prop, CURRENT_TIME)?;
        crate::cliplog!(
            "relay: {} asks {} for {:?}",
            SIDE_NAMES[other(src)],
            SIDE_NAMES[src],
            String::from_utf8_lossy(s.names.get(&f.target).map_or(&[], |n| &n[..]))
        );
        f.owner = self.sels[f.sel].owners;
        f.prop = prop;
        f.props = vec![prop];
        f.asked = Instant::now();
        self.forwards.push(f);
        Ok(())
    }

    /// Asks for those that waited for an owner that is free now.
    fn ask_waiting(&mut self) {
        let mut k = 0;
        while k < self.forwards.len() {
            let f = &self.forwards[k];
            if !f.waiting() || self.busy(f).is_some() {
                k += 1;
                continue;
            }
            let f = self.forwards.remove(k);
            if self.sels[f.sel].source == Some(f.src) {
                // (a lost connection shows when it is next read)
                let _ = self.ask(f);
            } else {
                // a client of the readers' own display has it by now
                self.refuse_all(&f, "source changed");
            }
        }
    }

    /// The real owner on `side` answered one of our conversions.
    fn answered(&mut self, side: usize, n: SelectionNotifyEvent) -> Result<(), AnyError> {
        let i = self.sides[side].sel_index(n.selection);
        let pos = if n.property != NONE {
            self.forwards.iter().position(|f| {
                f.src == side
                    && f.props.contains(&n.property)
                    && f.target == n.target
                    && f.incr.is_none()
                    && f.stream.is_none()
            })
        } else {
            // a refusal names no property: the oldest matching conversion
            let mut found = None;
            for (k, f) in self.forwards.iter().enumerate() {
                if f.src == side
                    && Some(f.sel) == i
                    && !f.waiting()
                    && f.incr.is_none()
                    && f.stream.is_none()
                    && f.target == n.target
                {
                    found = Some(k);
                    break;
                }
            }
            found
        };
        let Some(pos) = pos else {
            // a late answer to an ask that was repeated: throw it away (an
            // INCR answer step by step, see incr_chunk)
            if n.property != NONE
                && self
                    .cooling
                    .iter()
                    .any(|c| c.0 == side && c.1 == n.property)
            {
                let s = &self.sides[side];
                let r = s
                    .conn
                    .get_property(
                        true,
                        s.win,
                        n.property,
                        AtomEnum::ANY,
                        0,
                        (MAX_SELECTION_BYTES / 4) as u32,
                    )?
                    .reply()?;
                crate::cliplog!(
                    "relay: {} answered an earlier ask late{}; dropped",
                    SIDE_NAMES[side],
                    if r.type_ == s.incr {
                        " (INCR, drained)"
                    } else {
                        ""
                    }
                );
            }
            return Ok(());
        };
        if n.property == NONE {
            let f = self.forwards.remove(pos);
            if f.retries > 0 {
                // every ask of this conversion may still be answered late
                for p in &f.props {
                    self.cooling.push((side, *p, Instant::now()));
                }
            }
            crate::cliplog!("relay: {} refused", SIDE_NAMES[side]);
            self.refuse_all(&f, "owner refused");
            return Ok(());
        }
        // the first attempt to answer wins; the others are stale and their
        // late answers are drained instead of being used
        let stale: Vec<Atom> = {
            let f = &mut self.forwards[pos];
            let stale = f
                .props
                .iter()
                .copied()
                .filter(|&p| p != n.property)
                .collect();
            f.prop = n.property;
            f.props = vec![n.property];
            stale
        };
        for p in stale {
            self.cooling.push((side, p, Instant::now()));
        }
        let s = &self.sides[side];
        let r = s
            .conn
            .get_property(
                true,
                s.win,
                n.property,
                AtomEnum::ANY,
                0,
                (MAX_SELECTION_BYTES / 4) as u32,
            )?
            .reply()?;
        if r.type_ == s.incr {
            // the value comes in steps, each a new value of the (now deleted) property
            let hint = r
                .value
                .get(..4)
                .map_or(0, |b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as usize);
            if hint > self.value_cap() && !self.forwards[pos].reqs.is_empty() {
                // too big to fetch whole: stream it straight through
                let f = self.forwards.remove(pos);
                return self.start_stream(f, hint, None);
            }
            self.forwards[pos].incr = Some((NONE, 8, Vec::new()));
            return Ok(());
        }
        if r.bytes_after > 0 {
            let f = self.forwards.remove(pos);
            crate::warning!(
                "xvfb: clipboard relay: a value over {MAX_SELECTION_BYTES} bytes; refused"
            );
            self.refuse_all(&f, "bytes after");
            return Ok(());
        }
        let f = self.forwards.remove(pos);
        self.deliver_all(f, r.type_, r.format, r.value)
    }

    /// One INCR step of an answer arrived on our window on `side`.
    fn incr_chunk(&mut self, side: usize, prop: Atom) -> Result<(), AnyError> {
        let Some(pos) = self.forwards.iter().position(|f| {
            f.src == side && f.prop == prop && (f.incr.is_some() || f.stream.is_some())
        }) else {
            if self.cooling.iter().any(|c| c.0 == side && c.1 == prop) {
                // a step of a late INCR answer we don't want: delete it, so
                // the owner goes on to the end
                let s = &self.sides[side];
                // (a delete happens only once everything is read)
                s.conn
                    .get_property(
                        true,
                        s.win,
                        prop,
                        AtomEnum::ANY,
                        0,
                        (MAX_SELECTION_BYTES / 4) as u32,
                    )?
                    .reply()?;
            }
            return Ok(());
        };
        let streaming = self.forwards[pos].stream.is_some();
        let s = &self.sides[side];
        // A streamed chunk is left in the property until the requestor has
        // taken the previous one: deleting it here would ask the owner for
        // the next chunk too early (no flow control).
        let r = s
            .conn
            .get_property(
                !streaming,
                s.win,
                prop,
                AtomEnum::ANY,
                0,
                (MAX_SELECTION_BYTES / 4) as u32,
            )?
            .reply()?;
        if streaming {
            let f = &mut self.forwards[pos];
            f.since = Instant::now();
            let st = f.stream.as_mut().expect("checked above");
            st.pending.push((r.type_, r.format, r.value));
            return self.stream_advance(side, prop);
        }
        if self.forwards[pos].reqs.is_empty() {
            // nobody waits for it any more: only its end matters (a step
            // that went with its property was asked for by `drain`)
            let f = &mut self.forwards[pos];
            f.since = Instant::now();
            f.incr = Some((NONE, 8, Vec::new()));
            if r.type_ == NONE || !r.value.is_empty() {
                return Ok(());
            }
        }
        let held = self.held_bytes();
        let over_cap = {
            let f = &self.forwards[pos];
            let (_, _, buf) = f.incr.as_ref().expect("checked above");
            !r.value.is_empty() && buf.len() + r.value.len() > self.value_cap()
        };
        if over_cap {
            // too big to keep: switch this conversion to streaming and pass
            // on what was collected so far as the first chunk
            let mut f = self.forwards.remove(pos);
            let (type_, format, mut all) = f.incr.take().expect("checked above");
            all.extend_from_slice(&r.value);
            return self.start_stream(f, all.len(), Some((type_, format, all)));
        }
        let f = &mut self.forwards[pos];
        f.since = Instant::now();
        if r.value.is_empty() {
            let mut f = self.forwards.remove(pos);
            let (type_, format, data) = f.incr.take().expect("checked above");
            for g in &mut self.forwards {
                g.dropped |= (g.src, g.sel) == (f.src, f.sel) && !g.waiting();
            }
            return self.deliver_all(f, type_, format, data);
        }
        if held + r.value.len() > INFLIGHT_CAP {
            let f = self.forwards.remove(pos);
            self.over_cap();
            self.cooling.push((side, prop, Instant::now()));
            self.refuse_all(&f, "inflight cap (incr)");
            return Ok(());
        }
        let f = &mut self.forwards[pos];
        let (type_, format, buf) = f.incr.as_mut().expect("checked above");
        if buf.is_empty() {
            (*type_, *format) = (r.type_, r.format);
        }
        buf.extend_from_slice(&r.value);
        Ok(())
    }

    /// Hands a value to everybody who waited for it.
    fn deliver_all(
        &mut self,
        f: Forward,
        type_: Atom,
        format: u8,
        data: Vec<u8>,
    ) -> Result<(), AnyError> {
        let data: Arc<[u8]> = Arc::from(data);
        let mut done = Ok(());
        for req in &f.reqs {
            done = done
                .and(self.deliver(f.src, req, type_, format, data.clone()))
                .and(self.watch(other(f.src), req.requestor));
        }
        done
    }

    /// Hands a value from the owner on `src` to a requestor on the other
    /// display, translated to that display's atoms.
    fn deliver(
        &mut self,
        src: usize,
        req: &SelectionRequestEvent,
        type_: Atom,
        format: u8,
        mut data: Arc<[u8]>,
    ) -> Result<(), AnyError> {
        let dst = other(src);
        if type_ == NONE {
            if !data.is_empty() {
                #[cfg(test)]
                self.note_refusal("type NONE with data");
                return refuse(&self.sides[dst].conn, req);
            }
            // An INCR answer that ends with no byte at all carries no type in
            // its first and only step. That is a 0-byte value, not a refusal:
            // answer it as a 0-length property of the requested type at once.
            let type_d = req.target;
            let d = &self.sides[dst];
            d.conn.change_property(
                PropMode::REPLACE,
                req.requestor,
                req.property,
                type_d,
                format,
                0,
                &[],
            )?;
            return notify(&d.conn, req, req.property);
        }
        let atom_valued = format == 32
            && (type_ == Atom::from(AtomEnum::ATOM)
                || self.sides[src].name(type_)? == b"ATOM_PAIR");
        if atom_valued {
            let mut out = Vec::with_capacity(data.len());
            let drop_multiple = req.target == self.sides[dst].targets;
            for w in data.chunks_exact(4) {
                let a = u32::from_ne_bytes([w[0], w[1], w[2], w[3]]);
                if a == NONE {
                    out.extend_from_slice(&a.to_ne_bytes());
                    continue;
                }
                let t = translate(&mut self.sides, src, a)?;
                if drop_multiple && t == self.sides[dst].multiple {
                    continue;
                }
                out.extend_from_slice(&t.to_ne_bytes());
            }
            data = Arc::from(out);
        }
        let type_d = translate(&mut self.sides, src, type_)?;
        let d = &self.sides[dst];
        let unit = usize::from(format.max(8) / 8);
        crate::cliplog!(
            "relay: {} bytes from {} to {} (format {format})",
            data.len(),
            SIDE_NAMES[src],
            SIDE_NAMES[dst]
        );
        if data.len() + 1024 > d.max_req {
            // a new conversion into a property we are still filling: the
            // requestor gave up on the old one
            self.outgoing.retain(|o| {
                !(o.side == dst && o.requestor == req.requestor && o.property == req.property)
            });
            if self.held_bytes() + data.len() > INFLIGHT_CAP {
                self.over_cap();
                #[cfg(test)]
                self.note_refusal("inflight cap (deliver)");
                return refuse(&self.sides[dst].conn, req);
            }
            let d = &self.sides[dst];
            // too big for one request: INCR, one step per deletion of the
            // property, which we have to hear of from the first one on
            let aux = ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE);
            if !d.is_ours(req.requestor) {
                d.conn.change_window_attributes(req.requestor, &aux)?;
            }
            d.conn.change_property32(
                PropMode::REPLACE,
                req.requestor,
                req.property,
                d.incr,
                &[data.len() as u32],
            )?;
            notify(&d.conn, req, req.property)?;
            self.outgoing.push(Outgoing {
                side: dst,
                requestor: req.requestor,
                property: req.property,
                type_: type_d,
                format,
                data,
                offset: 0,
                finished: false,
                since: Instant::now(),
                stream: None,
                waiting: false,
                header_done: true,
            });
            return Ok(());
        }
        d.conn.change_property(
            PropMode::REPLACE,
            req.requestor,
            req.property,
            type_d,
            format,
            (data.len() / unit) as u32,
            data.as_ref(),
        )?;
        notify(&d.conn, req, req.property)
    }

    /// Starts an outgoing INCR to the requestor and keeps the answer's
    /// conversion, so the chunks can be passed on one at a time.
    fn start_stream(
        &mut self,
        mut f: Forward,
        hint: usize,
        first: Option<(Atom, u8, Vec<u8>)>,
    ) -> Result<(), AnyError> {
        // a stream goes at the pace of one requestor: the others get their own
        let rest = f.reqs.split_off(1);
        if !rest.is_empty() {
            self.forwards
                .push(Forward::new(f.src, f.sel, f.target, rest));
        }
        f.stream = Some(StreamIn {
            pending: first.into_iter().collect(),
        });
        let dst = other(f.src);
        let (requestor, property) = (f.reqs[0].requestor, f.reqs[0].property);
        {
            let d = &self.sides[dst];
            let aux = ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE);
            if !d.is_ours(requestor) {
                d.conn.change_window_attributes(requestor, &aux)?;
            }
            d.conn.change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                d.incr,
                &[hint.min(u32::MAX as usize) as u32],
            )?;
            notify(&d.conn, &f.reqs[0], property)?;
        }
        self.outgoing.push(Outgoing {
            side: dst,
            requestor,
            property,
            type_: NONE,
            format: 0,
            data: Arc::from([]),
            offset: 0,
            finished: false,
            since: Instant::now(),
            stream: Some(f.prop),
            waiting: false,
            header_done: false,
        });
        let (src, prop) = (f.src, f.prop);
        self.forwards.push(f);
        self.stream_advance(src, prop)
    }

    /// Passes the pending chunk of a streamed answer on to the requestor if
    /// it is ready for one.
    fn stream_advance(&mut self, src: usize, prop: Atom) -> Result<(), AnyError> {
        let Some(fpos) = self
            .forwards
            .iter()
            .position(|f| f.src == src && f.prop == prop && f.stream.is_some())
        else {
            return Ok(());
        };
        let (dst, requestor, property, target) = {
            let f = &self.forwards[fpos];
            let r = &f.reqs[0];
            (other(f.src), r.requestor, r.property, r.target)
        };
        let Some(opos) = self.outgoing.iter().position(|o| {
            o.side == dst
                && o.requestor == requestor
                && o.property == property
                && o.stream.is_some()
        }) else {
            return Ok(());
        };
        if !self.outgoing[opos].waiting {
            return Ok(());
        }
        let Some((type_, format, data)) = ({
            let st = self.forwards[fpos].stream.as_mut().expect("checked above");
            if st.pending.is_empty() {
                None
            } else {
                Some(st.pending.remove(0))
            }
        }) else {
            return Ok(());
        };
        let format = format.max(8);
        let data = self.translate_value(src, dst, target, type_, format, data)?;
        let type_d = if type_ == NONE && data.is_empty() {
            target
        } else {
            translate(&mut self.sides, src, type_)?
        };
        let unit = usize::from(format / 8);
        if data.is_empty() {
            // the owner's 0-length chunk ends the transfer: pass it on as a
            // complete (empty) INCR step, then forget the conversion
            let d = &self.sides[dst];
            d.conn.change_property(
                PropMode::REPLACE,
                requestor,
                property,
                type_d,
                format,
                0,
                &[],
            )?;
            let _ = self.sides[src]
                .conn
                .delete_property(self.sides[src].win, prop);
            self.forwards.remove(fpos);
            self.outgoing[opos].finished = true;
            return Ok(());
        }
        let end = CHUNK.min(data.len());
        {
            let d = &self.sides[dst];
            d.conn.change_property(
                PropMode::REPLACE,
                requestor,
                property,
                type_d,
                format,
                (end / unit) as u32,
                &data[..end],
            )?;
        }
        let o = &mut self.outgoing[opos];
        o.type_ = type_d;
        o.format = format;
        o.data = Arc::from(data);
        o.offset = end;
        o.waiting = false;
        Ok(())
    }

    /// Translates atom-valued data between the two displays.
    fn translate_value(
        &mut self,
        src: usize,
        dst: usize,
        target: Atom,
        type_: Atom,
        format: u8,
        data: Vec<u8>,
    ) -> Result<Vec<u8>, AnyError> {
        let atom_valued = format == 32
            && (type_ == Atom::from(AtomEnum::ATOM)
                || self.sides[src].name(type_)? == b"ATOM_PAIR");
        if !atom_valued {
            return Ok(data);
        }
        let mut out = Vec::with_capacity(data.len());
        let drop_multiple = target == self.sides[dst].targets;
        for w in data.chunks_exact(4) {
            let a = u32::from_ne_bytes([w[0], w[1], w[2], w[3]]);
            if a == NONE {
                out.extend_from_slice(&a.to_ne_bytes());
                continue;
            }
            let t = translate(&mut self.sides, src, a)?;
            if drop_multiple && t == self.sides[dst].multiple {
                continue;
            }
            out.extend_from_slice(&t.to_ne_bytes());
        }
        Ok(out)
    }

    /// A requestor on `side` deleted a property: if it is one we are filling
    /// incrementally, the next step.
    fn incr_next(&mut self, side: usize, window: Window, prop: Atom) -> Result<(), AnyError> {
        let Some(pos) = self
            .outgoing
            .iter()
            .position(|o| o.side == side && o.requestor == window && o.property == prop)
        else {
            return Ok(());
        };
        self.outgoing[pos].since = Instant::now();
        let streaming = self.outgoing[pos].stream.is_some();
        if streaming && !self.outgoing[pos].finished {
            if !self.outgoing[pos].header_done {
                // the requestor took the INCR header: only now may a chunk
                // replace it in the same property
                self.outgoing[pos].header_done = true;
                self.outgoing[pos].waiting = true;
                let owner_prop = self.outgoing[pos].stream.expect("checked above");
                let src = other(side);
                return self.stream_advance(src, owner_prop);
            }
            let (offset, total) = (self.outgoing[pos].offset, self.outgoing[pos].data.len());
            if offset < total {
                let (requestor, property, type_, format) = {
                    let o = &self.outgoing[pos];
                    (o.requestor, o.property, o.type_, o.format)
                };
                let unit = usize::from(format.max(8) / 8);
                let end = (offset + CHUNK).min(total);
                let chunk = &self.outgoing[pos].data[offset..end];
                self.sides[side].conn.change_property(
                    PropMode::REPLACE,
                    requestor,
                    property,
                    type_,
                    format,
                    (chunk.len() / unit) as u32,
                    chunk,
                )?;
                self.outgoing[pos].offset = end;
                return Ok(());
            }
            // the requestor took the whole chunk: ask the owner for the next
            let owner_prop = self.outgoing[pos].stream.expect("checked above");
            self.outgoing[pos].waiting = true;
            let src = other(side);
            let s = &self.sides[src];
            // deleting the property is what makes the owner send the next
            // chunk; the chunk left in it was read but not deleted before
            s.conn.delete_property(s.win, owner_prop)?;
            return self.stream_advance(src, owner_prop);
        }
        let o = &mut self.outgoing[pos];
        let conn = &self.sides[side].conn;
        if o.finished {
            let o = self.outgoing.remove(pos);
            return self.watch(side, o.requestor);
        }
        let unit = usize::from(o.format.max(8) / 8);
        let end = (o.offset + CHUNK).min(o.data.len());
        let chunk = &o.data[o.offset..end];
        conn.change_property(
            PropMode::REPLACE,
            o.requestor,
            o.property,
            o.type_,
            o.format,
            (chunk.len() / unit) as u32,
            chunk,
        )?;
        o.finished = chunk.is_empty();
        o.offset = end;
        Ok(())
    }

    /// Logs a conversion refused for [`INFLIGHT_CAP`]: the first, then a
    /// count at most every 10 s.
    fn over_cap(&mut self) {
        self.capped.0 += 1;
        if self
            .capped
            .1
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
        {
            crate::warning!(
                "xvfb: clipboard relay: {} MiB of values already in transit; refused {} conversion(s)",
                INFLIGHT_CAP >> 20,
                self.capped.0
            );
            self.capped = (0, Some(Instant::now()));
        }
    }

    /// Bytes of values in transit: INCR answers being collected and values
    /// going out in INCR steps.
    fn held_bytes(&self) -> usize {
        let incoming: usize = self
            .forwards
            .iter()
            .filter_map(|f| f.incr.as_ref())
            .map(|(_, _, b)| b.len())
            .sum::<usize>()
            + self
                .forwards
                .iter()
                .filter_map(|f| f.stream.as_ref())
                .flat_map(|s| s.pending.iter())
                .map(|(_, _, b)| b.len())
                .sum::<usize>();
        let outgoing: usize = self.outgoing.iter().map(|o| o.data.len()).sum();
        incoming + outgoing
    }

    /// Refuses conversions whose owner went quiet, asks again those it hasn't
    /// answered at all yet, drops stalled INCR transfers, and asks for those
    /// that waited for the owner.
    fn expire(&mut self) {
        let mut k = 0;
        while k < self.forwards.len() {
            let f = &self.forwards[k];
            if f.waiting() && self.busy(f).is_some_and(|g| g.incr.is_some()) {
                // the owner is at work, only not on this one yet
                self.forwards[k].since = Instant::now();
            }
            let f = &self.forwards[k];
            if f.since.elapsed() > TRANSFER_TIMEOUT {
                let f = self.forwards.remove(k);
                if f.stream.is_some() {
                    // a stalled stream is abandoned, never terminated: a
                    // truncated value must not look complete
                    self.outgoing.retain(|o| !f.streams_to(o));
                    for p in &f.props {
                        self.cooling.push((f.src, *p, Instant::now()));
                    }
                    crate::cliplog!(
                        "relay: {} {}: stream stalled; abandoned (no end)",
                        SIDE_NAMES[f.src],
                        self.sel_names[f.sel]
                    );
                } else {
                    crate::cliplog!("relay: {} didn't answer in time", SIDE_NAMES[f.src]);
                    if f.retries > 0 {
                        for p in &f.props {
                            self.cooling.push((f.src, *p, Instant::now()));
                        }
                    }
                    self.refuse_all(&f, "transfer timeout");
                }
                continue;
            }
            let retry = !f.waiting()
                && f.incr.is_none()
                && f.stream.is_none()
                && f.retries < MAX_RETRIES
                && (f.dropped || f.asked.elapsed() >= RETRY_AFTER);
            if retry {
                let src = f.src;
                let Some(prop) = self.free_prop(src) else {
                    crate::cliplog!("relay: no free property to ask again; waiting");
                    k += 1;
                    continue;
                };
                let s = &self.sides[src];
                let _ = s.conn.delete_property(s.win, prop);
                let f = &mut self.forwards[k];
                f.asked = Instant::now();
                f.dropped = false;
                f.retries += 1;
                f.prop = prop;
                f.props.push(prop);
                crate::cliplog!(
                    "relay: {} hasn't answered in {} ms; asking again ({}) on {:?}",
                    SIDE_NAMES[src],
                    f.since.elapsed().as_millis(),
                    f.retries,
                    String::from_utf8_lossy(
                        &self.sides[src]
                            .names
                            .get(&prop)
                            .cloned()
                            .unwrap_or_default()
                    )
                );
                let f = &self.forwards[k];
                let _ = s.conn.convert_selection(
                    s.win,
                    s.sel_atoms[f.sel],
                    f.target,
                    prop,
                    CURRENT_TIME,
                );
            }
            k += 1;
        }
        let mut k = 0;
        while k < self.outgoing.len() {
            if self.outgoing[k].since.elapsed() <= TRANSFER_TIMEOUT {
                k += 1;
                continue;
            }
            let o = self.outgoing.remove(k);
            if o.stream.is_some() {
                // the requestor stopped reading: leave the stream without an
                // end, and have the owner get to the end of its own
                let fed = |f: &Forward| f.stream.is_some() && f.streams_to(&o);
                if let Some(k) = self.forwards.iter().position(fed) {
                    crate::cliplog!(
                        "relay: {} {}: requestor stopped reading the stream; abandoned (no end)",
                        SIDE_NAMES[other(o.side)],
                        self.sel_names[self.forwards[k].sel]
                    );
                    let w = o.requestor;
                    self.outgoing.push(o);
                    let _ = self.drain(k, w);
                    self.outgoing.pop();
                }
            }
        }
        self.cooling.retain(|c| c.2.elapsed() <= TRANSFER_TIMEOUT);
        self.ask_waiting();
    }
}

fn fail(side: usize, e: AnyError) -> Failed {
    if side == ENGINE {
        Failed::Engine(e)
    } else {
        Failed::Desk(e)
    }
}

fn notify(
    conn: &RustConnection,
    e: &SelectionRequestEvent,
    property: Atom,
) -> Result<(), AnyError> {
    let ev = SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: e.time,
        requestor: e.requestor,
        selection: e.selection,
        target: e.target,
        property,
    };
    conn.send_event(false, e.requestor, EventMask::NO_EVENT, ev)?;
    Ok(())
}

fn refuse(conn: &RustConnection, e: &SelectionRequestEvent) -> Result<(), AnyError> {
    notify(conn, e, NONE)
}

#[cfg(test)]
mod tests {
    use x11rb::CURRENT_TIME;
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, SELECTION_NOTIFY_EVENT,
        SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
    };

    use super::cookie_for;
    use super::*;
    use crate::xvfb::tests::TestXvfb;

    fn intern(conn: &RustConnection, name: &str) -> Atom {
        conn.intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    }

    /// SHA-256, so a large delivery can be compared without another copy.
    fn sha256(data: &[u8]) -> [u8; 32] {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let bit_len = (data.len() as u64).wrapping_mul(8);
        let total = (data.len() + 72) / 64 * 64;
        for off in (0..total).step_by(64) {
            let mut block = [0u8; 64];
            for (j, b) in block.iter_mut().enumerate() {
                let idx = off + j;
                *b = if idx < data.len() {
                    data[idx]
                } else if idx == data.len() {
                    0x80
                } else if idx >= total - 8 {
                    bit_len.to_be_bytes()[idx - (total - 8)]
                } else {
                    0
                };
            }
            let mut w = [0u32; 64];
            for i in 0..16 {
                w[i] = u32::from_be_bytes([
                    block[4 * i],
                    block[4 * i + 1],
                    block[4 * i + 2],
                    block[4 * i + 3],
                ]);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let mut a = h;
            for i in 0..64 {
                let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
                let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
                let t1 = a[7]
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
                let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
                let t2 = s0.wrapping_add(maj);
                a[7] = a[6];
                a[6] = a[5];
                a[5] = a[4];
                a[4] = a[3].wrapping_add(t1);
                a[3] = a[2];
                a[2] = a[1];
                a[1] = a[0];
                a[0] = t1.wrapping_add(t2);
            }
            for i in 0..8 {
                h[i] = h[i].wrapping_add(a[i]);
            }
        }
        let mut out = [0u8; 32];
        for i in 0..8 {
            out[4 * i..4 * i + 4].copy_from_slice(&h[i].to_be_bytes());
        }
        out
    }

    #[test]
    fn sha256_matches_the_standard_vectors() {
        assert_eq!(
            sha256(b""),
            [
                0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
                0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
                0x78, 0x52, 0xb8, 0x55
            ]
        );
        assert_eq!(
            sha256(b"abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad
            ]
        );
    }

    fn window(conn: &RustConnection) -> Window {
        let win = conn.generate_id().unwrap();
        let root = conn.setup().roots[0].root;
        conn.create_window(
            0,
            win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .unwrap();
        conn.flush().unwrap();
        win
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Mode {
        Idle,
        IncrHeader,
        IncrChunk,
        EmptyIncr,
    }

    struct Transfer {
        requestor: Window,
        target: Atom,
        offset: usize,
        mode: Mode,
    }

    struct Owner {
        conn: RustConnection,
        win: Window,
        incr: Atom,
        value: Vec<u8>,
        /// What it had when it began the INCR answer under way.
        sending: Vec<u8>,
        empty_incr: bool,
        force_incr: bool,
        /// The INCR size hint, lower than the value unless set.
        hint: Option<usize>,
        destroy_after_first_chunk: bool,
        /// How much of the value goes into an INCR step.
        chunk: usize,
        /// How often it was asked.
        asked: usize,
        /// A request during an INCR answer takes its place (it is dropped
        /// otherwise, as xclip does).
        forgets: bool,
        requestor: Window,
        property: Atom,
        target: Atom,
        offset: usize,
        mode: Mode,
        destroyed: bool,
        /// Answers each request only after this long, and answers every one
        /// of them: a slow owner the relay asks again while it is busy.
        delay: Option<Duration>,
        pending: Vec<(Instant, SelectionRequestEvent, Atom)>,
        /// Delayed INCR transfers, one per property, so both the winning and
        /// a stale ask can be answered at the same time.
        transfers: HashMap<Atom, Transfer>,
    }

    impl Owner {
        fn new(conn: RustConnection, sel: Atom, value: Vec<u8>, empty_incr: bool) -> Owner {
            let win = window(&conn);
            conn.set_selection_owner(win, sel, CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
            conn.flush().unwrap();
            let incr = intern(&conn, "INCR");
            Owner {
                conn,
                win,
                incr,
                value,
                sending: Vec::new(),
                empty_incr,
                force_incr: false,
                hint: None,
                destroy_after_first_chunk: false,
                chunk: 256 * 1024,
                asked: 0,
                forgets: false,
                requestor: NONE,
                property: 0,
                target: 0,
                offset: 0,
                mode: Mode::Idle,
                destroyed: false,
                delay: None,
                pending: Vec::new(),
                transfers: HashMap::new(),
            }
        }

        fn tick(&mut self) {
            if self.delay.is_none() {
                return;
            }
            let now = Instant::now();
            let mut i = 0;
            while i < self.pending.len() {
                if self.pending[i].0 <= now {
                    let (_, e, property) = self.pending.remove(i);
                    self.answer_delayed(&e, property);
                } else {
                    i += 1;
                }
            }
        }

        fn answer_delayed(&mut self, e: &SelectionRequestEvent, property: Atom) {
            let mode = if self.empty_incr {
                self.conn
                    .change_property32(PropMode::REPLACE, e.requestor, property, self.incr, &[0])
                    .unwrap();
                Mode::EmptyIncr
            } else if self.force_incr || self.value.len() + 1024 > self.conn.maximum_request_bytes()
            {
                self.conn
                    .change_property32(
                        PropMode::REPLACE,
                        e.requestor,
                        property,
                        self.incr,
                        &[self.hint.unwrap_or(self.value.len()) as u32],
                    )
                    .unwrap();
                Mode::IncrHeader
            } else {
                self.conn
                    .change_property(
                        PropMode::REPLACE,
                        e.requestor,
                        property,
                        e.target,
                        8,
                        self.value.len() as u32,
                        &self.value,
                    )
                    .unwrap();
                Mode::Idle
            };
            self.notify(e, property);
            if mode != Mode::Idle {
                self.transfers.insert(
                    property,
                    Transfer {
                        requestor: e.requestor,
                        target: e.target,
                        offset: 0,
                        mode,
                    },
                );
            }
            self.conn.flush().unwrap();
        }

        fn delayed_delete(&mut self, window: Window, atom: Atom) {
            let Some(mut t) = self.transfers.remove(&atom) else {
                return;
            };
            if t.requestor != window {
                self.transfers.insert(atom, t);
                return;
            }
            match t.mode {
                Mode::EmptyIncr => {
                    self.conn
                        .change_property(PropMode::REPLACE, t.requestor, atom, t.target, 8, 0, &[])
                        .unwrap();
                }
                Mode::IncrHeader | Mode::IncrChunk => {
                    let end = (t.offset + 256 * 1024).min(self.value.len());
                    let chunk = &self.value[t.offset..end];
                    self.conn
                        .change_property(
                            PropMode::REPLACE,
                            t.requestor,
                            atom,
                            t.target,
                            8,
                            chunk.len() as u32,
                            chunk,
                        )
                        .unwrap();
                    t.offset = end;
                    if !chunk.is_empty() {
                        t.mode = Mode::IncrChunk;
                        self.transfers.insert(atom, t);
                    }
                }
                Mode::Idle => {}
            }
            self.conn.flush().unwrap();
        }

        fn notify(&self, request: &SelectionRequestEvent, property: Atom) {
            self.conn
                .send_event(
                    false,
                    request.requestor,
                    EventMask::NO_EVENT,
                    SelectionNotifyEvent {
                        response_type: SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: request.time,
                        requestor: request.requestor,
                        selection: request.selection,
                        target: request.target,
                        property,
                    },
                )
                .unwrap();
        }

        fn on_event(&mut self, ev: &Event) {
            match ev {
                Event::SelectionRequest(e) if e.owner == self.win && self.delay.is_some() => {
                    let property = if e.property == NONE {
                        e.target
                    } else {
                        e.property
                    };
                    self.conn
                        .change_window_attributes(
                            e.requestor,
                            &ChangeWindowAttributesAux::new()
                                .event_mask(EventMask::PROPERTY_CHANGE),
                        )
                        .unwrap();
                    self.pending
                        .push((Instant::now() + self.delay.unwrap(), *e, property));
                    self.conn.flush().unwrap();
                }
                Event::SelectionRequest(e) if e.owner == self.win => {
                    self.asked += 1;
                    if self.mode != Mode::Idle && !self.forgets {
                        return;
                    }
                    self.sending = self.value.clone();
                    self.requestor = e.requestor;
                    self.target = e.target;
                    self.property = if e.property == NONE {
                        e.target
                    } else {
                        e.property
                    };
                    self.offset = 0;
                    self.conn
                        .change_window_attributes(
                            e.requestor,
                            &ChangeWindowAttributesAux::new()
                                .event_mask(EventMask::PROPERTY_CHANGE),
                        )
                        .unwrap();
                    self.mode = if self.empty_incr {
                        self.conn
                            .change_property32(
                                PropMode::REPLACE,
                                e.requestor,
                                self.property,
                                self.incr,
                                &[0],
                            )
                            .unwrap();
                        self.notify(e, self.property);
                        Mode::EmptyIncr
                    } else if self.force_incr
                        || self.value.len() + 1024 > self.conn.maximum_request_bytes()
                    {
                        self.conn
                            .change_property32(
                                PropMode::REPLACE,
                                e.requestor,
                                self.property,
                                self.incr,
                                &[self.hint.unwrap_or(self.value.len()) as u32],
                            )
                            .unwrap();
                        self.notify(e, self.property);
                        Mode::IncrHeader
                    } else {
                        self.conn
                            .change_property(
                                PropMode::REPLACE,
                                e.requestor,
                                self.property,
                                e.target,
                                8,
                                self.value.len() as u32,
                                &self.value,
                            )
                            .unwrap();
                        self.notify(e, self.property);
                        Mode::Idle
                    };
                    self.conn.flush().unwrap();
                }
                Event::PropertyNotify(e) if e.state == Property::DELETE && self.delay.is_some() => {
                    self.delayed_delete(e.window, e.atom);
                }
                Event::PropertyNotify(e)
                    if e.state == Property::DELETE
                        && e.window == self.requestor
                        && e.atom == self.property =>
                {
                    match self.mode {
                        Mode::EmptyIncr => {
                            self.conn
                                .change_property(
                                    PropMode::REPLACE,
                                    self.requestor,
                                    self.property,
                                    self.target,
                                    8,
                                    0,
                                    &[],
                                )
                                .unwrap();
                            self.mode = Mode::Idle;
                        }
                        Mode::IncrHeader | Mode::IncrChunk => {
                            let end = (self.offset + self.chunk).min(self.sending.len());
                            let chunk = &self.sending[self.offset..end];
                            self.conn
                                .change_property(
                                    PropMode::REPLACE,
                                    self.requestor,
                                    self.property,
                                    self.target,
                                    8,
                                    chunk.len() as u32,
                                    chunk,
                                )
                                .unwrap();
                            self.offset = end;
                            self.mode = if chunk.is_empty() {
                                Mode::Idle
                            } else {
                                Mode::IncrChunk
                            };
                            if self.destroy_after_first_chunk {
                                self.destroy_after_first_chunk = false;
                                self.conn.destroy_window(self.win).unwrap();
                                self.destroyed = true;
                            }
                        }
                        Mode::Idle => {}
                    }
                    self.conn.flush().unwrap();
                }
                _ => {}
            }
        }
    }

    struct Requester {
        conn: RustConnection,
        win: Window,
        incr: Atom,
        seen_property: Atom,
        saw_incr: bool,
        done: bool,
        refused: bool,
        got: Vec<u8>,
        type_: Atom,
        format: u8,
        first_error: Option<String>,
    }

    impl Requester {
        fn new(conn: RustConnection, win: Window, incr: Atom) -> Requester {
            Requester {
                conn,
                win,
                incr,
                seen_property: 0,
                saw_incr: false,
                done: false,
                refused: false,
                got: Vec::new(),
                type_: 0,
                format: 0,
                first_error: None,
            }
        }

        fn on_event(&mut self, ev: &Event) {
            let property = match ev {
                Event::SelectionNotify(e) if e.requestor == self.win => {
                    if e.property == NONE {
                        self.refused = true;
                        self.done = true;
                        return;
                    }
                    self.seen_property = e.property;
                    e.property
                }
                Event::PropertyNotify(e)
                    if self.saw_incr
                        && e.state == Property::NEW_VALUE
                        && e.window == self.win
                        && e.atom == self.seen_property =>
                {
                    e.atom
                }
                _ => return,
            };
            let words = (MAX_SELECTION_BYTES / 4) as u32;
            let p = self
                .conn
                .get_property(true, self.win, property, AtomEnum::ANY, 0, words)
                .unwrap()
                .reply()
                .unwrap();
            if p.bytes_after > 0 && self.first_error.is_none() {
                self.first_error = Some(format!("{} bytes after", p.bytes_after));
            }
            self.type_ = p.type_;
            self.format = p.format;
            if p.type_ == self.incr {
                self.saw_incr = true;
                return;
            }
            if p.value.is_empty() {
                self.done = true;
                return;
            }
            self.got.extend_from_slice(&p.value);
            if !self.saw_incr {
                self.done = true;
            }
        }
    }

    fn relay_pair() -> Option<(TestXvfb, TestXvfb, Relay)> {
        let a = TestXvfb::start()?;
        let b = TestXvfb::start()?;
        let sels = ["CLIPBOARD"];
        let sides = [
            Side::new(a.connect(), 0, &sels).unwrap(),
            Side::new(b.connect(), 0, &sels).unwrap(),
        ];
        let mut relay = Relay {
            one_clock: sides.iter().all(|s| s.connected.is_some()),
            sides,
            sels: vec![SelState::default()],
            sel_names: sels.to_vec(),
            forwards: Vec::new(),
            outgoing: Vec::new(),
            cooling: Vec::new(),
            capped: (0, None),
            test_value_cap: MAX_SELECTION_BYTES,
            refusal: std::cell::Cell::new(None),
        };
        relay.initial_sync().unwrap();
        Some((a, b, relay))
    }

    fn pump(relay: &mut Relay, owner: &mut Owner, requester: &mut Requester) {
        for side in [ENGINE, DESK] {
            let events: Vec<_> = {
                let conn = &relay.sides[side].conn;
                std::iter::from_fn(|| conn.poll_for_event_with_sequence().unwrap()).collect()
            };
            for (ev, seq) in events {
                relay.handle(side, ev, seq).unwrap();
            }
            relay.sides[side].conn.flush().unwrap();
        }
        relay.expire();
        while let Some(ev) = owner.conn.poll_for_event().unwrap() {
            owner.on_event(&ev);
        }
        owner.tick();
        while let Some(ev) = requester.conn.poll_for_event().unwrap() {
            requester.on_event(&ev);
        }
    }

    /// Pumps until the relay has taken selection 0 from `owner_side` and the
    /// display's X server actually reports the relay as the owner on the other
    /// side. The ownership request and the requestor's conversion travel on
    /// different connections, so only a round trip (not a number of pumps)
    /// proves the server applied the ownership before the conversion is sent.
    fn settle(relay: &mut Relay, owner: &mut Owner, requester: &mut Requester, owner_side: usize) {
        let dst = other(owner_side);
        let sel = relay.sides[dst].sel_atoms[0];
        let start = Instant::now();
        loop {
            pump(relay, owner, requester);
            if relay.sels[0].source == Some(owner_side)
                && relay.sides[dst]
                    .conn
                    .get_selection_owner(sel)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .owner
                    == relay.sides[dst].owners[0]
            {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the relay's ownership of the selection was not settled"
            );
            std::thread::yield_now();
        }
    }

    /// [`settle`] for tests whose readers come later.
    fn settle_owner(relay: &mut Relay, owner: &mut Owner, readers: &TestXvfb, owner_side: usize) {
        let conn = readers.connect();
        let win = window(&conn);
        settle(relay, owner, &mut Requester::new(conn, win, 0), owner_side);
    }

    /// Pumps, with any number of readers, until `end` holds.
    fn pump_until(
        relay: &mut Relay,
        owner: &mut Owner,
        readers: &mut [&mut Requester],
        case: &str,
        end: impl Fn(&Relay, &[&mut Requester]) -> bool,
    ) {
        let start = Instant::now();
        while !end(relay, readers) {
            for r in readers.iter_mut() {
                pump(relay, owner, r);
            }
            assert!(start.elapsed() < Duration::from_secs(30), "{case}: no end");
            std::thread::yield_now();
        }
    }

    /// Whether `f` is an INCR answer of which something has come.
    fn some_fetched(f: &Forward) -> bool {
        f.incr.as_ref().is_some_and(|(_, _, b)| !b.is_empty())
    }

    #[test]
    fn a_zero_byte_incr_answer_is_served_as_an_empty_property() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let (owner_side, requester_side) = (DESK, ENGINE);
        let sel_owner = relay.sides[owner_side].sel_atoms[0];
        let mut owner = Owner::new(b.connect(), sel_owner, Vec::new(), true);
        let incr = relay.sides[requester_side].incr;
        let rconn = a.connect();
        let requester_win = window(&rconn);
        let mut requester = Requester::new(rconn, requester_win, incr);
        let property = intern(&requester.conn, "_XWLBRIDGE_TEST");
        let target = intern(&requester.conn, "UTF8_STRING");
        settle(&mut relay, &mut owner, &mut requester, owner_side);
        requester
            .conn
            .convert_selection(
                requester.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        requester.conn.flush().unwrap();
        let start = Instant::now();
        while !requester.done {
            pump(&mut relay, &mut owner, &mut requester);
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "0-byte value was not answered"
            );
            std::thread::yield_now();
        }
        assert!(
            !requester.refused,
            "a 0-byte value must not be refused (refusal: {:?})",
            relay.refusal.get()
        );
        assert!(requester.got.is_empty());
        assert_eq!(requester.format, 8);
        assert_eq!(
            requester.type_,
            intern(&requester.conn, "UTF8_STRING"),
            "the empty property carries the requested type"
        );
    }

    /// A reader that goes away while its value is fetched, or after the first
    /// step of it, does not cut the next one short: that one gets all of what
    /// the owner has by then, also from an owner that drops what it is asked
    /// during an INCR answer, or that forgets that answer over it.
    #[test]
    fn a_reader_that_closes_early_does_not_cut_the_next_one_short() {
        for (owner_side, forgets, fetching, changed, over_cap) in [
            (ENGINE, false, false, false, false),
            (DESK, false, false, true, false),
            (ENGINE, false, true, true, false),
            (ENGINE, true, true, false, false),
            (DESK, true, true, true, false),
            (ENGINE, false, false, false, true),
            (DESK, false, false, true, true),
        ] {
            let case = format!(
                "copied on {}, forgets {forgets}, gone while fetched {fetching}, changed {changed}, \
                 over the cap {over_cap}",
                SIDE_NAMES[owner_side]
            );
            let Some((a, b, mut relay)) = relay_pair() else {
                return;
            };
            let (mine, theirs) = if owner_side == ENGINE {
                (&a, &b)
            } else {
                (&b, &a)
            };
            // larger than one X request on the requestor's display (lowered to
            // 32 KiB here), so the relay serves it in INCR steps and the first
            // reader can stop after one; small enough to stay far under
            // TRANSFER_TIMEOUT on a loaded run
            relay.sides[other(owner_side)].max_req = 32 << 10;
            if over_cap {
                relay.test_value_cap = 64 << 10;
            }
            let value = vec![b'z'; 128 << 10];
            let sel_owner = relay.sides[owner_side].sel_atoms[0];
            let mut owner = Owner::new(mine.connect(), sel_owner, value.clone(), false);
            owner.force_incr = true;
            owner.chunk = 16 << 10;
            owner.forgets = forgets;
            settle_owner(&mut relay, &mut owner, theirs, owner_side);
            let mut first = ask(theirs);
            // (generous deadlines: the parallel test run can make this take
            // seconds, measured over 5 s under load)
            pump_until(
                &mut relay,
                &mut owner,
                &mut [&mut first],
                &case,
                |relay, r| {
                    if fetching {
                        relay.forwards.iter().any(some_fetched)
                    } else {
                        !r[0].got.is_empty()
                    }
                },
            );
            assert_eq!(
                relay.forwards.is_empty(),
                !fetching && !over_cap,
                "{case}: the whole value was fetched before the first step"
            );
            first.conn.destroy_window(first.win).unwrap();
            first.conn.sync().unwrap();
            drop(first);

            if changed {
                owner.value = vec![b'y'; 100 << 10];
            }
            // (for something else, in the same property: the server gives it
            // the number of the window that is gone, whose answer must not
            // reach it)
            let mut second = ask_for(theirs, if fetching { "image/png" } else { "UTF8_STRING" });
            pump_until(&mut relay, &mut owner, &mut [&mut second], &case, |_, r| {
                r[0].done
            });
            assert!(
                !second.refused,
                "{case}: the second reader must not be refused (refusal: {:?})",
                relay.refusal.get()
            );
            assert!(
                second.got == owner.value,
                "{case}: the second reader gets all of the value: {} bytes of {}",
                second.got.len(),
                owner.value.len()
            );
            assert_eq!(owner.mode, Mode::Idle, "{case}: no answer is left halfway");
        }
    }

    #[test]
    fn an_owner_that_goes_away_mid_incr_is_refused_at_once() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let (owner_side, requester_side) = (ENGINE, DESK);
        // two 256 KiB owner steps, below the lowered cap so the relay
        // collects them (not a stream); the owner dies after the first
        relay.test_value_cap = 1 << 20;
        relay.sides[requester_side].max_req = 64 << 10;
        let value = vec![b'x'; 512 << 10];
        let sel_owner = relay.sides[owner_side].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel_owner, value, false);
        owner.force_incr = true;
        owner.destroy_after_first_chunk = true;
        let incr = relay.sides[requester_side].incr;
        let rconn = b.connect();
        let requester_win = window(&rconn);
        let mut requester = Requester::new(rconn, requester_win, incr);
        let property = intern(&requester.conn, "_XWLBRIDGE_TEST");
        let target = intern(&requester.conn, "UTF8_STRING");
        settle(&mut relay, &mut owner, &mut requester, owner_side);
        requester
            .conn
            .convert_selection(
                requester.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        requester.conn.flush().unwrap();
        let start = Instant::now();
        while !requester.done {
            pump(&mut relay, &mut owner, &mut requester);
            assert!(
                // under the relay's 10 s transfer timeout: "at once" still means
                // it did not wait for that timeout
                start.elapsed() < Duration::from_secs(8),
                "the gone owner was not refused at once (waited past the transfer timeout)"
            );
            std::thread::yield_now();
        }
        assert!(owner.destroyed, "the owner went away");
        assert!(
            requester.refused,
            "the reader must see a refusal, not an empty value"
        );
        assert!(requester.got.is_empty());
    }

    #[test]
    fn an_incr_value_over_the_cap_is_streamed_byte_exact() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let (owner_side, requester_side) = (ENGINE, DESK);
        // over a lowered 128 KiB cap and more than four CHUNK, so the stream
        // has several chunks and a regression that buffered it whole would
        // show in `high`
        relay.test_value_cap = 128 << 10;
        let value: Vec<u8> = (0..(1280usize << 10))
            .map(|i| (i.wrapping_mul(31).wrapping_add(7)) as u8)
            .collect();
        let sel_owner = relay.sides[owner_side].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel_owner, value, false);
        owner.force_incr = true;
        let incr = relay.sides[requester_side].incr;
        let rconn = b.connect();
        let requester_win = window(&rconn);
        let mut requester = Requester::new(rconn, requester_win, incr);
        let property = intern(&requester.conn, "_XWLBRIDGE_TEST");
        let target = intern(&requester.conn, "UTF8_STRING");
        settle(&mut relay, &mut owner, &mut requester, owner_side);
        requester
            .conn
            .convert_selection(
                requester.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        requester.conn.flush().unwrap();
        let start = Instant::now();
        let mut high = 0;
        let mut streamed = false;
        while !requester.done {
            pump(&mut relay, &mut owner, &mut requester);
            streamed |= relay.forwards.iter().any(|f| f.stream.is_some());
            high = high.max(relay.held_bytes());
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the streamed value was not delivered"
            );
            std::thread::yield_now();
        }
        assert!(
            !requester.refused,
            "a streamed value must not be refused (refusal: {:?})",
            relay.refusal.get()
        );
        assert_eq!(
            requester.got.len(),
            owner.value.len(),
            "a streamed value must arrive whole"
        );
        assert_eq!(
            sha256(&requester.got),
            sha256(&owner.value),
            "the streamed value must be byte-exact"
        );
        assert!(
            high <= 4 * CHUNK,
            "the relay held {high} bytes at once; a stream must keep at most 4 chunks"
        );
        assert!(
            streamed,
            "the over-cap value went through the streaming path"
        );
        assert!(relay.forwards.is_empty(), "the stream's forward is gone");
    }

    #[test]
    fn a_value_that_grows_past_the_cap_switches_to_streaming() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let (owner_side, requester_side) = (ENGINE, DESK);
        // the owner understates the size, so the relay collects up to the cap
        // and then has to switch to streaming with the bytes it already has;
        // a lowered 256 KiB cap keeps that value small
        let cap = 256 << 10;
        relay.test_value_cap = cap;
        let value: Vec<u8> = (0..(cap + 100_000))
            .map(|i| (i.wrapping_mul(17).wrapping_add(3)) as u8)
            .collect();
        let sel_owner = relay.sides[owner_side].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel_owner, value, false);
        owner.force_incr = true;
        owner.hint = Some(1);
        let incr = relay.sides[requester_side].incr;
        let rconn = b.connect();
        let requester_win = window(&rconn);
        let mut requester = Requester::new(rconn, requester_win, incr);
        let property = intern(&requester.conn, "_XWLBRIDGE_TEST");
        let target = intern(&requester.conn, "UTF8_STRING");
        settle(&mut relay, &mut owner, &mut requester, owner_side);
        requester
            .conn
            .convert_selection(
                requester.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        requester.conn.flush().unwrap();
        let start = Instant::now();
        let mut streamed = false;
        while !requester.done {
            pump(&mut relay, &mut owner, &mut requester);
            streamed |= relay.forwards.iter().any(|f| f.stream.is_some());
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the value that grew past the cap was not delivered"
            );
            std::thread::yield_now();
        }
        assert!(
            !requester.refused,
            "it must not be refused at the cap (refusal: {:?})",
            relay.refusal.get()
        );
        assert_eq!(
            sha256(&requester.got),
            sha256(&owner.value),
            "the value that grew past the cap must be byte-exact"
        );
        assert!(
            streamed,
            "the value that grew past the cap switched to streaming"
        );
        assert!(relay.forwards.is_empty(), "the stream's forward is gone");
    }

    #[test]
    fn a_slow_owner_that_answers_every_ask_is_drained_on_the_stale_property() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let (owner_side, requester_side) = (ENGINE, DESK);
        // two owner steps are enough to see a re-ask and the stale answer's
        // INCR steps drained; the lowered request size makes the hand-off
        // itself use INCR too
        relay.sides[requester_side].max_req = 64 << 10;
        let value: Vec<u8> = (0..(512usize << 10))
            .map(|i| (i.wrapping_mul(23).wrapping_add(11)) as u8)
            .collect();
        let sel_owner = relay.sides[owner_side].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel_owner, value.clone(), false);
        owner.force_incr = true;
        owner.delay = Some(Duration::from_millis(600));
        let incr = relay.sides[requester_side].incr;
        let rconn = b.connect();
        let requester_win = window(&rconn);
        let mut requester = Requester::new(rconn, requester_win, incr);
        let property = intern(&requester.conn, "_XWLBRIDGE_TEST");
        let target = intern(&requester.conn, "UTF8_STRING");
        settle(&mut relay, &mut owner, &mut requester, owner_side);
        requester
            .conn
            .convert_selection(
                requester.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        requester.conn.flush().unwrap();
        let start = Instant::now();
        let mut retry_props: Vec<Atom> = Vec::new();
        while !requester.done {
            pump(&mut relay, &mut owner, &mut requester);
            for f in &relay.forwards {
                if f.props.len() > 1 {
                    retry_props = f.props.clone();
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the slow owner's value was not delivered"
            );
            std::thread::yield_now();
        }
        assert!(
            !requester.refused,
            "the slow owner's value must not be refused (refusal: {:?})",
            relay.refusal.get()
        );
        assert_eq!(
            sha256(&requester.got),
            sha256(&owner.value),
            "the slow owner's value must be byte-exact"
        );
        assert!(
            retry_props.len() > 1,
            "the relay did not ask the slow owner again"
        );
        assert!(
            retry_props.windows(2).all(|w| w[0] != w[1]),
            "the retry reused the property of an earlier attempt"
        );
        let stale: Vec<Atom> = retry_props
            .iter()
            .copied()
            .filter(|p| relay.cooling.iter().any(|c| c.0 == owner_side && c.1 == *p))
            .collect();
        assert!(
            !stale.is_empty(),
            "the losing attempt's property is not being drained"
        );
        let start = Instant::now();
        loop {
            pump(&mut relay, &mut owner, &mut requester);
            let left = stale.iter().any(|&p| {
                relay.sides[owner_side]
                    .conn
                    .get_property(false, relay.sides[owner_side].win, p, AtomEnum::ANY, 0, 1)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .type_
                    != NONE
            });
            if owner.transfers.is_empty() && owner.pending.is_empty() && !left {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the late answer on the stale property was not drained"
            );
            std::thread::yield_now();
        }
        assert!(relay.forwards.is_empty(), "no forward state is left");
        assert!(
            !relay.outgoing.iter().any(|o| o.stream.is_some()),
            "no drain state is left"
        );
    }

    #[test]
    fn a_slow_direct_answer_on_the_stale_property_is_deleted() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let (owner_side, requester_side) = (ENGINE, DESK);
        let value: Vec<u8> = (0..10_000usize)
            .map(|i| (i.wrapping_mul(13).wrapping_add(5)) as u8)
            .collect();
        let sel_owner = relay.sides[owner_side].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel_owner, value.clone(), false);
        owner.delay = Some(Duration::from_millis(600));
        let incr = relay.sides[requester_side].incr;
        let rconn = b.connect();
        let requester_win = window(&rconn);
        let mut requester = Requester::new(rconn, requester_win, incr);
        let property = intern(&requester.conn, "_XWLBRIDGE_TEST");
        let target = intern(&requester.conn, "UTF8_STRING");
        settle(&mut relay, &mut owner, &mut requester, owner_side);
        requester
            .conn
            .convert_selection(
                requester.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        requester.conn.flush().unwrap();
        let start = Instant::now();
        let mut retry_props: Vec<Atom> = Vec::new();
        while !requester.done {
            pump(&mut relay, &mut owner, &mut requester);
            for f in &relay.forwards {
                if f.props.len() > 1 {
                    retry_props = f.props.clone();
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the slow owner's value was not delivered"
            );
            std::thread::yield_now();
        }
        assert!(
            !requester.refused,
            "the slow owner's value must not be refused (refusal: {:?})",
            relay.refusal.get()
        );
        assert_eq!(requester.got, owner.value, "the value must be byte-exact");
        assert!(
            retry_props.len() > 1,
            "the relay did not ask the slow owner again"
        );
        assert!(
            retry_props.windows(2).all(|w| w[0] != w[1]),
            "the retry reused the property of an earlier attempt"
        );
        let stale: Vec<Atom> = retry_props
            .iter()
            .copied()
            .filter(|p| relay.cooling.iter().any(|c| c.0 == owner_side && c.1 == *p))
            .collect();
        assert!(
            !stale.is_empty(),
            "the losing attempt's property is not being drained"
        );
        let start = Instant::now();
        loop {
            pump(&mut relay, &mut owner, &mut requester);
            let left: Vec<Atom> = stale
                .iter()
                .copied()
                .filter(|&p| {
                    relay.sides[owner_side]
                        .conn
                        .get_property(false, relay.sides[owner_side].win, p, AtomEnum::ANY, 0, 1)
                        .unwrap()
                        .reply()
                        .unwrap()
                        .type_
                        != NONE
                })
                .collect();
            if owner.pending.is_empty() && left.is_empty() {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the late direct answer on the stale property was not deleted"
            );
            std::thread::yield_now();
        }
        assert!(relay.forwards.is_empty(), "no forward state is left");
    }

    #[test]
    fn an_owner_that_goes_away_mid_stream_leaves_no_end() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let (owner_side, requester_side) = (ENGINE, DESK);
        // 512 KiB over a lowered 256 KiB cap, so the owner dies after the
        // first of its two steps and the truncation is unambiguous
        relay.test_value_cap = 256 << 10;
        let value = vec![b'q'; 512 << 10];
        let sel_owner = relay.sides[owner_side].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel_owner, value, false);
        owner.force_incr = true;
        owner.destroy_after_first_chunk = true;
        let incr = relay.sides[requester_side].incr;
        let rconn = b.connect();
        let requester_win = window(&rconn);
        let mut requester = Requester::new(rconn, requester_win, incr);
        let property = intern(&requester.conn, "_XWLBRIDGE_TEST");
        let target = intern(&requester.conn, "UTF8_STRING");
        settle(&mut relay, &mut owner, &mut requester, owner_side);
        requester
            .conn
            .convert_selection(
                requester.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        requester.conn.flush().unwrap();
        // wait until the relay has actually asked the owner and is streaming
        let start = Instant::now();
        while relay.forwards.is_empty() {
            pump(&mut relay, &mut owner, &mut requester);
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the conversion never reached the owner"
            );
            std::thread::yield_now();
        }
        // the owner goes away after its first chunk: the forward must be
        // dropped (the stream is not ended)
        let start = Instant::now();
        while !relay.forwards.is_empty() {
            pump(&mut relay, &mut owner, &mut requester);
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the gone owner left its forward behind"
            );
            std::thread::yield_now();
        }
        // nothing else may arrive: no 0-length step, no refusal. Any such
        // event was already sent by the relay when the forward went; pump
        // without waiting so a loaded run cannot turn this into a flake.
        for _ in 0..16 {
            pump(&mut relay, &mut owner, &mut requester);
            std::thread::yield_now();
        }
        assert!(owner.destroyed, "the owner went away");
        assert!(
            !requester.done,
            "a truncated stream must not look complete to the requestor"
        );
        assert!(requester.got.len() < owner.value.len());
        assert!(
            !relay.outgoing.iter().any(|o| o.stream.is_some()),
            "the stream's outgoing state is freed"
        );
    }

    #[test]
    fn a_value_at_the_cap_still_goes_the_buffered_path() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let (owner_side, requester_side) = (ENGINE, DESK);
        // at the lowered cap, so the value is collected (not streamed) but
        // still needs the requestor's lowered request size to go out in INCR
        let cap = 64 << 10;
        relay.test_value_cap = cap;
        relay.sides[requester_side].max_req = 16 << 10;
        let value = vec![b'c'; cap];
        let sel_owner = relay.sides[owner_side].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel_owner, value, false);
        owner.force_incr = true;
        let incr = relay.sides[requester_side].incr;
        let rconn = b.connect();
        let requester_win = window(&rconn);
        let mut requester = Requester::new(rconn, requester_win, incr);
        let property = intern(&requester.conn, "_XWLBRIDGE_TEST");
        let target = intern(&requester.conn, "UTF8_STRING");
        settle(&mut relay, &mut owner, &mut requester, owner_side);
        requester
            .conn
            .convert_selection(
                requester.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        requester.conn.flush().unwrap();
        let start = Instant::now();
        while !requester.done {
            pump(&mut relay, &mut owner, &mut requester);
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the value at the cap was not served"
            );
            std::thread::yield_now();
        }
        let desk_owner = relay.sides[requester_side]
            .conn
            .get_selection_owner(relay.sides[requester_side].sel_atoms[0])
            .unwrap()
            .reply()
            .unwrap()
            .owner;
        assert!(
            !requester.refused,
            "a value at the cap must go through (refusal: {:?}, desk_owner {desk_owner:#x}, relay win {:#x}, source {:?})",
            relay.refusal.get(),
            relay.sides[requester_side].win,
            relay.sels[0].source
        );
        assert_eq!(requester.got, owner.value);
        assert!(
            relay.forwards.iter().all(|f| f.stream.is_none()),
            "a value at the cap uses the buffered path"
        );
    }

    /// Readers that come at the same moment, and later while the owner still
    /// hands over its first answer, each get all of what the owner has once it
    /// is asked for them: the old value for the first, the new one for those
    /// that came after it changed. Also from an owner that drops what it is
    /// asked meanwhile, or that forgets its answer over it.
    #[test]
    fn readers_that_come_while_the_owner_answers_get_all_of_its_value() {
        for owner_side in [ENGINE, DESK] {
            for forgets in [false, true] {
                let case = format!("copied on {}, forgets {forgets}", SIDE_NAMES[owner_side]);
                let Some((a, b, mut relay)) = relay_pair() else {
                    return;
                };
                let (mine, theirs) = if owner_side == ENGINE {
                    (&a, &b)
                } else {
                    (&b, &a)
                };
                let (old, new) = (vec![b'o'; 128 << 10], vec![b'n'; 100 << 10]);
                let sel = relay.sides[owner_side].sel_atoms[0];
                let mut owner = Owner::new(mine.connect(), sel, old.clone(), false);
                owner.force_incr = true;
                owner.chunk = 16 << 10;
                owner.forgets = forgets;
                settle_owner(&mut relay, &mut owner, theirs, owner_side);
                let mut r = [ask(theirs), ask(theirs)];
                {
                    let [r0, r1] = &mut r;
                    let coming = |relay: &Relay, _: &[&mut Requester]| {
                        relay.forwards.iter().any(some_fetched)
                    };
                    pump_until(&mut relay, &mut owner, &mut [r0, r1], &case, coming);
                }
                owner.value = new.clone();
                let mut late = [ask(theirs), ask(theirs)];
                let ([r0, r1], [r2, r3]) = (&mut r, &mut late);
                let all = &mut [r0, r1, r2, r3];
                pump_until(&mut relay, &mut owner, all, &case, |_, r| {
                    r.iter().all(|r| r.done)
                });
                for (n, want) in [&old, &new, &new, &new].into_iter().enumerate() {
                    assert!(
                        !all[n].refused && all[n].got == *want,
                        "{case}: reader {n} got {} bytes of {:?} (refused {}), not {} of {:?}",
                        all[n].got.len(),
                        all[n].got.first().map(|&c| char::from(c)),
                        all[n].refused,
                        want.len(),
                        char::from(want[0])
                    );
                }
                assert_eq!(owner.asked, 2, "{case}: those that wait share one answer");
            }
        }
    }

    /// Another target asked at the same moment as one that is then answered in
    /// INCR steps: an owner that dropped it is asked again as soon as these
    /// are over.
    #[test]
    fn what_was_dropped_during_an_incr_answer_is_asked_for_again_at_its_end() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let sel = relay.sides[ENGINE].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel, vec![b'v'; 64 << 10], false);
        owner.force_incr = true;
        owner.chunk = 16 << 10;
        settle_owner(&mut relay, &mut owner, &b, ENGINE);
        let (mut text, mut image) = (ask(&b), ask_for(&b, "image/png"));
        let r = &mut [&mut text, &mut image];
        pump_until(&mut relay, &mut owner, r, "at once", |relay, _| {
            relay.forwards.len() == 2
        });
        pump_until(&mut relay, &mut owner, r, "the first", |relay, _| {
            relay.forwards.len() < 2
        });
        // (no less than once, however long that took)
        assert!(relay.forwards.iter().all(|f| f.retries > 0), "asked again");
        pump_until(&mut relay, &mut owner, r, "both", |_, r| {
            r.iter().all(|r| r.done)
        });
        for r in r {
            assert!(!r.refused && r.got == owner.value);
        }
    }

    /// Readers at the same moment of a value over the cap: each gets a stream
    /// of its own, and all of it.
    #[test]
    fn readers_of_a_value_over_the_cap_all_get_all_of_it() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        relay.test_value_cap = 64 << 10;
        relay.sides[DESK].max_req = 16 << 10;
        let value: Vec<u8> = (0..200u32 << 10).map(|i| (i % 251) as u8).collect();
        let sel = relay.sides[ENGINE].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel, value.clone(), false);
        owner.force_incr = true;
        owner.chunk = 32 << 10;
        settle_owner(&mut relay, &mut owner, &b, ENGINE);
        let (mut one, mut two, mut three) = (ask(&b), ask(&b), ask(&b));
        let r = &mut [&mut one, &mut two, &mut three];
        pump_until(&mut relay, &mut owner, r, "over the cap", |_, r| {
            r.iter().all(|r| r.done)
        });
        for r in r {
            assert!(!r.refused && r.got == value, "{} bytes", r.got.len());
        }
    }

    /// A reader of a value over the cap that stops reading holds up nobody
    /// else, if the owner serves more than one at a time.
    #[test]
    fn a_reader_that_stops_in_a_stream_is_not_waited_for() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        relay.test_value_cap = 64 << 10;
        let sel = relay.sides[ENGINE].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel, vec![b's'; 200 << 10], false);
        owner.force_incr = true;
        settle_owner(&mut relay, &mut owner, &b, ENGINE);
        owner.delay = Some(Duration::ZERO);
        let (_stopped, mut other) = (ask(&b), ask(&b));
        pump_until(&mut relay, &mut owner, &mut [&mut other], "two", |_, r| {
            r[0].done
        });
        assert!(!other.refused && other.got == owner.value);
        assert_eq!(relay.forwards.len(), 1, "the stopped one is still there");
        // it is given up in the end, and the owner comes to its own end
        let Some(long_ago) = Instant::now().checked_sub(TRANSFER_TIMEOUT * 2) else {
            return;
        };
        relay.outgoing[0].since = long_ago;
        pump_until(&mut relay, &mut owner, &mut [&mut other], "rest", |r, _| {
            r.forwards.is_empty()
        });
        assert!(owner.transfers.is_empty(), "no answer is left halfway");
    }

    /// A reader that waits for a busy owner is refused when that owner does
    /// nothing for so long, but not while it is at work on another answer.
    #[test]
    fn a_reader_that_waits_is_refused_only_when_the_owner_does_nothing() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let mut p = Program::new(&a, "text");
        p.busy = true;
        p.copy();
        quiet(&mut relay, &mut [&mut p]);
        let _readers = [ask(&b), ask(&b)];
        quiet(&mut relay, &mut [&mut p]);
        assert_eq!(p.asked.len(), 1, "the second one waits");
        assert!(relay.forwards[1].waiting());
        let Some(long_ago) = Instant::now().checked_sub(TRANSFER_TIMEOUT * 2) else {
            return;
        };
        relay.forwards[1].since = long_ago;
        relay.forwards[0].incr = Some((NONE, 8, Vec::new()));
        relay.expire();
        assert_eq!(relay.forwards.len(), 2, "the owner is at work");
        relay.forwards[1].since = long_ago;
        relay.forwards[0].incr = None;
        relay.expire();
        assert_eq!(relay.forwards.len(), 1, "the owner does nothing");
        assert_eq!(relay.refusal.get(), Some("transfer timeout"));
    }

    /// A reader that gave up asks once more, for the same thing in the same
    /// property (as does the next client with the window number of one that
    /// went away): only the answer to that is for it.
    #[test]
    fn a_reader_that_asks_again_gets_only_the_second_answer() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let mut p = Program::new(&a, "old");
        p.busy = true;
        p.copy();
        quiet(&mut relay, &mut [&mut p]);
        let mut r = ask(&b);
        quiet(&mut relay, &mut [&mut p]);
        let x = |n| intern(&r.conn, n);
        let (sel, text, prop) = (x("CLIPBOARD"), x("UTF8_STRING"), x("_XWLBRIDGE_TEST"));
        r.conn
            .convert_selection(r.win, sel, text, prop, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        quiet(&mut relay, &mut [&mut p]);
        p.answer();
        p.text = b"new".to_vec();
        for want in ["", "new"] {
            quiet(&mut relay, &mut [&mut p]);
            r.conn.sync().unwrap();
            while let Some(ev) = r.conn.poll_for_event().unwrap() {
                r.on_event(&ev);
            }
            assert_eq!(r.got, want.as_bytes());
            p.busy = false;
            relay.expire();
            quiet(&mut relay, &mut [&mut p]);
        }
    }

    /// A program changes what it has, text or image, and keeps the selection
    /// (x11vnc, Tk): every paste gets what it has by then.
    #[test]
    fn a_program_that_keeps_the_selection_and_changes_its_value_is_asked_each_time() {
        for side in [ENGINE, DESK] {
            let Some((a, b, mut relay)) = relay_pair() else {
                return;
            };
            let x = [&a, &b];
            let mut p = Program::new(x[side], "");
            p.copy();
            quiet(&mut relay, &mut [&mut p]);
            for target in ["UTF8_STRING", "image/png"] {
                for value in ["first", "second", "third"] {
                    p.text = value.into();
                    let r = ask_for(x[other(side)], target);
                    assert_eq!(
                        read(&mut relay, &mut [&mut p], r).as_deref(),
                        Some(value.as_bytes()),
                        "{target}, copied on {}",
                        SIDE_NAMES[side]
                    );
                }
            }
        }
    }

    /// The same for the list of what it offers.
    #[test]
    fn a_program_that_keeps_the_selection_and_changes_its_targets_is_asked_each_time() {
        for side in [ENGINE, DESK] {
            let Some((a, b, mut relay)) = relay_pair() else {
                return;
            };
            let x = [&a, &b];
            let mut p = Program::new(x[side], "");
            p.copy();
            quiet(&mut relay, &mut [&mut p]);
            for offers in [
                &["UTF8_STRING"][..],
                &["image/png", "_XWLBRIDGE_A"],
                &["text/html"],
            ] {
                p.offers = offers.iter().map(|n| intern(&p.conn, n)).collect();
                let r = ask_for(x[other(side)], "TARGETS");
                let got = read(&mut relay, &mut [&mut p], r).expect("an answer");
                let there = x[other(side)].connect();
                let want = offers.iter().map(|n| intern(&there, n).to_ne_bytes());
                assert_eq!(
                    got,
                    want.collect::<Vec<_>>().concat(),
                    "{offers:?}, copied on {}",
                    SIDE_NAMES[side]
                );
            }
        }
    }

    /// While a reader waits for a busy program, one on the reader's own
    /// display copies, or the busy one ends: the reader is refused at once
    /// (the relay does not ask itself), and the next one gets the new text.
    #[test]
    fn a_reader_that_waits_is_refused_when_the_program_loses_the_selection() {
        for side in [ENGINE, DESK] {
            for ends in [false, true] {
                let Some((a, b, mut relay)) = relay_pair() else {
                    return;
                };
                let x = [&a, &b];
                let mut old = Program::new(x[side], "old");
                let mut new = Program::new(x[other(side)], "new");
                old.busy = true;
                old.copy();
                quiet(&mut relay, &mut [&mut old]);
                let mut readers = [(); 3].map(|()| ask(x[other(side)]));
                quiet(&mut relay, &mut [&mut old]);
                assert_eq!(old.asked.len(), 1, "the others wait");
                if ends {
                    old.conn.destroy_window(old.win).unwrap().check().unwrap();
                } else {
                    new.copy();
                    quiet(&mut relay, &mut [&mut old, &mut new]);
                    old.answer();
                }
                quiet(&mut relay, &mut [&mut old, &mut new]);
                relay.expire();
                quiet(&mut relay, &mut [&mut old, &mut new]);
                for r in &mut readers {
                    r.conn.sync().unwrap();
                    while let Some(ev) = r.conn.poll_for_event().unwrap() {
                        r.on_event(&ev);
                    }
                }
                let case = format!("{}, ends {ends}", SIDE_NAMES[side]);
                let [first, rest @ ..] = &readers;
                assert!(first.done && first.refused == ends, "{case}");
                assert!(rest.iter().all(|r| r.done && r.refused), "{case}");
                assert!(relay.forwards.is_empty(), "{case}");
                if !ends {
                    assert_eq!(first.got, b"old", "{case}");
                    let text = paste(&mut relay, &mut [&mut new], x[side]);
                    assert_eq!(text.as_deref(), Some("new"), "{case}");
                }
            }
        }
    }

    /// A program that copies: it takes a selection, answers with its text and
    /// notes the last change of the selection's owner that it hears of.
    struct Program {
        conn: RustConnection,
        win: Window,
        text: Vec<u8>,
        /// Its TARGETS.
        offers: Vec<Atom>,
        /// Answers only once told to (`answer`).
        busy: bool,
        asked: Vec<SelectionRequestEvent>,
        heard: Option<(Window, SelectionEvent)>,
    }

    impl Program {
        fn new(x: &TestXvfb, text: &str) -> Program {
            let conn = x.connect();
            let win = window(&conn);
            conn.xfixes_query_version(5, 0).unwrap().reply().unwrap();
            let all = SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE;
            conn.xfixes_select_selection_input(win, intern(&conn, "CLIPBOARD"), all)
                .unwrap()
                .check()
                .unwrap();
            Program {
                conn,
                win,
                text: text.into(),
                offers: Vec::new(),
                busy: false,
                asked: Vec::new(),
                heard: None,
            }
        }

        /// The server's time, a new millisecond each time.
        fn now(&self) -> u32 {
            std::thread::sleep(Duration::from_millis(3));
            let prop = intern(&self.conn, "_XWLBRIDGE_TEST_TIME");
            host_time(&self.conn, self.win, prop)
                .unwrap()
                .expect("the test server's clock")
        }

        /// Copies (or, with NONE, lets the selection go) as of `time`.
        fn set(&self, win: Window, time: u32) {
            let sel = intern(&self.conn, "CLIPBOARD");
            self.conn
                .set_selection_owner(win, sel, time)
                .unwrap()
                .check()
                .unwrap();
        }

        fn copy(&self) {
            self.set(self.win, self.now());
        }

        fn let_go(&self) {
            self.set(NONE, self.now());
        }

        fn has_it(&self) -> bool {
            let sel = intern(&self.conn, "CLIPBOARD");
            self.conn
                .get_selection_owner(sel)
                .unwrap()
                .reply()
                .unwrap()
                .owner
                == self.win
        }

        fn answer(&mut self) {
            let targets = intern(&self.conn, "TARGETS");
            for e in std::mem::take(&mut self.asked) {
                let (to, prop) = (e.requestor, e.property);
                let (c, new) = (&self.conn, PropMode::REPLACE);
                if e.target == targets {
                    c.change_property32(new, to, prop, AtomEnum::ATOM, &self.offers)
                } else {
                    c.change_property8(new, to, prop, e.target, &self.text)
                }
                .unwrap();
                notify(&self.conn, &e, e.property).unwrap();
            }
            self.conn.sync().unwrap();
        }

        fn step(&mut self) {
            while let Some(ev) = self.conn.poll_for_event().unwrap() {
                match ev {
                    Event::SelectionRequest(e) => self.asked.push(e),
                    Event::XfixesSelectionNotify(e) => self.heard = Some((e.owner, e.subtype)),
                    _ => {}
                }
            }
            if !self.busy && !self.asked.is_empty() {
                self.answer();
            }
        }
    }

    /// The relay reads what `side`'s server has sent it so far.
    fn hear(relay: &mut Relay, side: usize) -> bool {
        relay.sides[side].conn.sync().unwrap();
        let mut any = false;
        while let Some((ev, seq)) = relay.sides[side]
            .conn
            .poll_for_event_with_sequence()
            .unwrap()
        {
            relay.handle(side, ev, seq).unwrap();
            any = true;
        }
        relay.sides[ENGINE].conn.sync().unwrap();
        relay.sides[DESK].conn.sync().unwrap();
        any
    }

    /// Until nothing is on its way between the relay and the two servers.
    fn quiet(relay: &mut Relay, programs: &mut [&mut Program]) {
        loop {
            programs.iter_mut().for_each(|p| p.step());
            let (e, d) = (hear(relay, ENGINE), hear(relay, DESK));
            if !e && !d {
                return;
            }
        }
    }

    /// What a paste on `x` gets, `None` if it is refused.
    fn paste(relay: &mut Relay, programs: &mut [&mut Program], x: &TestXvfb) -> Option<String> {
        read(relay, programs, ask(x)).map(|b| String::from_utf8(b).unwrap())
    }

    /// What `r` gets, `None` if it is refused.
    fn read(relay: &mut Relay, programs: &mut [&mut Program], mut r: Requester) -> Option<Vec<u8>> {
        let start = Instant::now();
        while !r.done {
            quiet(relay, programs);
            relay.expire();
            while let Some(ev) = r.conn.poll_for_event().unwrap() {
                r.on_event(&ev);
            }
            assert!(start.elapsed() < Duration::from_secs(30), "no answer");
        }
        (!r.refused).then_some(r.got)
    }

    /// Asks for the text of CLIPBOARD on `x`.
    fn ask(x: &TestXvfb) -> Requester {
        ask_for(x, "UTF8_STRING")
    }

    fn ask_for(x: &TestXvfb, target: &str) -> Requester {
        let conn = x.connect();
        let win = window(&conn);
        let a = |n| intern(&conn, n);
        let (sel, text, prop, incr) = (a("CLIPBOARD"), a(target), a("_XWLBRIDGE_TEST"), a("INCR"));
        conn.convert_selection(win, sel, text, prop, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        Requester::new(conn, win, incr)
    }

    /// Programs on the two displays copy before the relay has heard of either:
    /// the later one has the selection on both, whichever the relay hears of
    /// first, and also when the earlier one lets go of it or ends meanwhile.
    #[test]
    fn of_two_programs_that_copy_at_once_the_later_one_has_the_selection() {
        for later in [ENGINE, DESK] {
            for heard_first in [ENGINE, DESK] {
                for then in ["", "lets go", "ends"] {
                    let Some((a, b, mut relay)) = relay_pair() else {
                        return;
                    };
                    let x = [&a, &b];
                    let case = format!(
                        "the later one on {}, {} heard first, the earlier one {then}",
                        SIDE_NAMES[later], SIDE_NAMES[heard_first]
                    );
                    let first = Program::new(x[other(later)], "first");
                    let mut second = Program::new(x[later], "second");
                    first.copy();
                    second.copy();
                    match then {
                        "lets go" => first.let_go(),
                        "ends" => {
                            first
                                .conn
                                .destroy_window(first.win)
                                .unwrap()
                                .check()
                                .unwrap();
                        }
                        _ => {}
                    }
                    hear(&mut relay, heard_first);
                    quiet(&mut relay, &mut [&mut second]);
                    assert!(second.has_it(), "{case}: it was taken away");
                    for side in [ENGINE, DESK] {
                        assert_eq!(
                            paste(&mut relay, &mut [&mut second], x[side]).as_deref(),
                            Some("second"),
                            "{case}: pasted on {}",
                            SIDE_NAMES[side]
                        );
                    }
                }
            }
        }
    }

    /// The clock of one server may be a tick behind the other's, and a server
    /// ignores a request ahead of its time: ours waits for the clock.
    #[test]
    fn a_time_ahead_of_the_servers_clock_is_waited_for() {
        for side in [ENGINE, DESK] {
            let Some((a, b, mut relay)) = relay_pair() else {
                return;
            };
            let mut p = Program::new([&a, &b][side], "");
            let ahead = p.now().wrapping_add(8);
            relay.own(side, 0, Some(ahead)).unwrap();
            quiet(&mut relay, &mut [&mut p]);
            assert_eq!(relay.sels[0].since[side], Some(ahead));
            assert!(p.heard.is_some_and(|(owner, _)| owner != NONE));
        }
        // a time that no clock of this host has shown is not waited for
        assert!(!reached(clock_ms().wrapping_add(60_000)));
    }

    /// The relay starts (or finds the desktop's Xwayland again) with a
    /// selection on both displays: the desktop's counts, but not against a
    /// program that copied since the relay connected.
    #[test]
    fn a_copy_made_while_the_relay_starts_is_kept() {
        for since in [false, true] {
            let Some((a, b, mut relay)) = relay_pair() else {
                return;
            };
            let mut app = Program::new(&a, "engine");
            let mut desktop = Program::new(&b, "desktop");
            let connected = relay.sides[DESK].connected.expect("this host's clock");
            desktop.set(desktop.win, connected.wrapping_sub(5));
            app.set(
                app.win,
                if since {
                    app.now()
                } else {
                    connected.wrapping_sub(2)
                },
            );
            relay.initial_sync().unwrap();
            quiet(&mut relay, &mut [&mut app, &mut desktop]);
            for x in [&a, &b] {
                assert_eq!(
                    paste(&mut relay, &mut [&mut app, &mut desktop], x).as_deref(),
                    Some(if since { "engine" } else { "desktop" })
                );
            }
        }
    }

    /// Two programs that copy at once where the times of the two servers
    /// cannot be compared: one of them has it, on both displays.
    #[test]
    fn of_two_programs_that_copy_at_once_one_has_it_without_a_common_clock() {
        for heard_first in [ENGINE, DESK] {
            let Some((a, b, mut relay)) = relay_pair() else {
                return;
            };
            relay.one_clock = false;
            let mut p = [Program::new(&a, "engine"), Program::new(&b, "desktop")];
            p[ENGINE].copy();
            p[DESK].copy();
            hear(&mut relay, heard_first);
            let [e, d] = &mut p;
            quiet(&mut relay, &mut [e, d]);
            assert_eq!(usize::from(e.has_it()) + usize::from(d.has_it()), 1);
            let on_engine = paste(&mut relay, &mut [e, d], &a);
            assert!(
                on_engine.is_some(),
                "{} heard first",
                SIDE_NAMES[heard_first]
            );
            assert_eq!(on_engine, paste(&mut relay, &mut [e, d], &b));
        }
    }

    /// A program lets go of the selection, or ends, just when one on the other
    /// display has taken it: that one keeps it.
    #[test]
    fn letting_go_does_not_take_it_from_a_program_that_has_it_since() {
        for side in [ENGINE, DESK] {
            for ends in [false, true] {
                let Some((a, b, mut relay)) = relay_pair() else {
                    return;
                };
                let x = [&a, &b];
                let mut old = Program::new(x[side], "old");
                let mut new = Program::new(x[other(side)], "new");
                old.copy();
                quiet(&mut relay, &mut [&mut old]);
                // (the relay has it on the other display now)
                if ends {
                    old.conn.destroy_window(old.win).unwrap().check().unwrap();
                } else {
                    old.let_go();
                }
                new.copy();
                hear(&mut relay, side);
                assert!(new.has_it(), "{} ends {ends}: taken away", SIDE_NAMES[side]);
                quiet(&mut relay, &mut [&mut new]);
                for on in [ENGINE, DESK] {
                    assert_eq!(
                        paste(&mut relay, &mut [&mut new], x[on]).as_deref(),
                        Some("new"),
                        "{} ends {ends}: pasted on {}",
                        SIDE_NAMES[side],
                        SIDE_NAMES[on]
                    );
                }
            }
        }
    }

    /// A program copies just after the relay took the selection on its display,
    /// in the same millisecond: the event's number tells that it came later.
    #[test]
    fn a_copy_in_the_millisecond_after_ours_counts() {
        for side in [ENGINE, DESK] {
            let Some((a, b, mut relay)) = relay_pair() else {
                return;
            };
            let x = [&a, &b];
            let mut first = Program::new(x[other(side)], "first");
            let mut second = Program::new(x[side], "second");
            first.copy();
            quiet(&mut relay, &mut [&mut first]);
            let ours = relay.sels[0].since[side].expect("the relay has it");
            second.set(second.win, ours);
            quiet(&mut relay, &mut [&mut first, &mut second]);
            for on in [ENGINE, DESK] {
                assert_eq!(
                    paste(&mut relay, &mut [&mut first, &mut second], x[on]).as_deref(),
                    Some("second"),
                    "copied on {}, pasted on {}",
                    SIDE_NAMES[side],
                    SIDE_NAMES[on]
                );
            }
        }
    }

    /// A display where the selection was let go of after the time at which a
    /// program on the other one takes it (a click's, which is older than the
    /// request) hears of it all the same, whether the relay knows of the
    /// letting go by then or not.
    #[test]
    fn an_older_time_than_the_last_change_is_relayed() {
        for side in [ENGINE, DESK] {
            for known in [true, false] {
                let Some((a, b, mut relay)) = relay_pair() else {
                    return;
                };
                let x = [&a, &b];
                let mut old = Program::new(x[side], "old");
                let mut new = Program::new(x[other(side)], "new");
                old.copy();
                quiet(&mut relay, &mut [&mut old]);
                let click = new.now();
                old.let_go();
                if known {
                    quiet(&mut relay, &mut [&mut old]);
                }
                new.set(new.win, click);
                hear(&mut relay, other(side));
                quiet(&mut relay, &mut [&mut new]);
                assert!(new.has_it());
                assert_eq!(
                    paste(&mut relay, &mut [&mut new], x[side]).as_deref(),
                    Some("new"),
                    "pasted on {}, known {known}",
                    SIDE_NAMES[side]
                );
            }
        }
    }

    /// A program copies while the one before it still answers a reader: that
    /// reader gets the old text it asked for, the next one the new.
    #[test]
    fn a_late_answer_of_the_previous_owner_is_not_kept_for_the_new_one() {
        for side in [ENGINE, DESK] {
            let Some((a, b, mut relay)) = relay_pair() else {
                return;
            };
            let x = [&a, &b];
            let mut old = Program::new(x[side], "old");
            let mut new = Program::new(x[side], "new");
            old.busy = true;
            old.copy();
            quiet(&mut relay, &mut [&mut old]);
            let mut reader = ask(x[other(side)]);
            quiet(&mut relay, &mut [&mut old]);
            assert_eq!(
                old.asked.len(),
                1,
                "the relay asked the program that has it"
            );
            new.copy();
            quiet(&mut relay, &mut [&mut old]);
            old.answer();
            quiet(&mut relay, &mut [&mut old]);
            reader.conn.sync().unwrap();
            while let Some(ev) = reader.conn.poll_for_event().unwrap() {
                reader.on_event(&ev);
            }
            assert_eq!(
                reader.got, b"old",
                "who asked before gets what it asked for"
            );
            assert_eq!(
                paste(&mut relay, &mut [&mut old, &mut new], x[other(side)]).as_deref(),
                Some("new"),
                "{}",
                SIDE_NAMES[side]
            );
        }
    }

    /// The other display is told why nobody has the selection any more, which
    /// mutter goes by: a program that let go of it empties the clipboard, one
    /// that ended leaves its text to mutter's clipboard manager.
    #[test]
    fn a_program_that_ends_is_told_from_one_that_lets_go() {
        for side in [ENGINE, DESK] {
            for ends in [false, true] {
                let Some((a, b, mut relay)) = relay_pair() else {
                    return;
                };
                let x = [&a, &b];
                let mut p = Program::new(x[side], "text");
                let mut watcher = Program::new(x[other(side)], "");
                p.copy();
                quiet(&mut relay, &mut [&mut p, &mut watcher]);
                assert!(watcher.heard.is_some_and(|(w, _)| w != NONE));
                if ends {
                    p.conn.destroy_window(p.win).unwrap().check().unwrap();
                } else {
                    p.let_go();
                }
                quiet(&mut relay, &mut [&mut p, &mut watcher]);
                let (owner, how) = watcher.heard.unwrap();
                assert_eq!(owner, NONE);
                assert_eq!(
                    how != SelectionEvent::SET_SELECTION_OWNER,
                    ends,
                    "{}: {how:?}",
                    SIDE_NAMES[side]
                );
            }
        }
    }

    fn entry(family: u16, number: &str, name: &str, data: &[u8]) -> Vec<u8> {
        let mut v = family.to_be_bytes().to_vec();
        for f in [b"host".as_slice(), number.as_bytes(), name.as_bytes(), data] {
            v.extend((f.len() as u16).to_be_bytes());
            v.extend_from_slice(f);
        }
        v
    }

    #[test]
    fn the_cookie_for_the_display_is_found() {
        let mut file = entry(256, "1", "MIT-MAGIC-COOKIE-1", &[1, 2]);
        file.extend(entry(0, "0", "MIT-MAGIC-COOKIE-1", &[3, 4])); // an internet entry
        file.extend(entry(256, "0", "XDM-AUTHORIZATION-1", &[5, 6]));
        file.extend(entry(256, "0", "MIT-MAGIC-COOKIE-1", &[7, 8]));
        assert_eq!(
            cookie_for(&file, 0),
            Some((b"MIT-MAGIC-COOKIE-1".to_vec(), vec![7, 8]))
        );
        assert_eq!(cookie_for(&file, 1).map(|c| c.1), Some(vec![1, 2]));
        assert_eq!(cookie_for(&file, 5), None);
        // a wildcard entry with no number matches any display
        let wild = entry(65535, "", "MIT-MAGIC-COOKIE-1", &[9]);
        assert_eq!(cookie_for(&wild, 7).map(|c| c.1), Some(vec![9]));
        // truncated data ends the search instead of panicking
        assert_eq!(cookie_for(&file[..5], 0), None);
    }
}
