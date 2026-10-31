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
//! there by converting from the real owner on demand. The first conversion of
//! a target fetches the whole value from the owner and keeps it (up to
//! [`MAX_SELECTION_BYTES`], the cache as a whole within [`INFLIGHT_CAP`]), so
//! every later reader is served from that copy while the owner is the same: a
//! reader that stops early cannot cut the next one short. Atoms are per
//! display, so target names, property types and atom-valued data (TARGETS) are
//! translated by name. Values larger than one request go out incrementally
//! (INCR), and INCR answers are read the same way; one that ends with no bytes
//! is a 0-byte value, answered as a 0-length property at once, and an owner
//! that goes away mid-transfer is refused at once, not when a timeout expires.
//! An INCR answer over [`MAX_SELECTION_BYTES`] is not collected: it is streamed
//! straight through to the requestor, one chunk at a time, each asked from the
//! owner only once the requestor has taken the previous one. The owner's
//! 0-length chunk ends it; an aborted stream is never terminated.
//!
//! Our own ownership comes back from each display as an owner change naming
//! our window, which is how the relay tells it from a real one (no loop).

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent,
    Window, WindowClass,
};
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use super::AnyError;
use crate::bridge::Server;
use crate::bridge::clipboard::MAX_SELECTION_BYTES;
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
}

/// Translates `atom` of display `from` to the same-named atom of `to`.
fn translate(sides: &mut [Side; 2], from: usize, atom: Atom) -> Result<Atom, AnyError> {
    if atom <= LAST_PREDEFINED {
        return Ok(atom);
    }
    let name = sides[from].name(atom)?;
    sides[other(from)].atom(&name)
}

/// A conversion asked of the real owner on `src`, for a requestor on the
/// other display.
struct Forward {
    sel: usize,
    src: usize,
    /// The property of the latest ask (and of the attempt that answered).
    prop: Atom,
    /// Every property this conversion has been asked on: a retry uses a
    /// fresh one, so the other attempts must not be reused while their
    /// answers may still arrive.
    props: Vec<Atom>,
    /// The target asked of the owner (an atom of `src`).
    target: Atom,
    req: SelectionRequestEvent,
    since: Instant,
    /// When it was (last) asked, and how often it was asked again.
    asked: Instant,
    retries: u32,
    /// The value so far, once the owner answered with INCR: (type, format, bytes).
    incr: Option<(Atom, u8, Vec<u8>)>,
    /// An INCR answer over [`MAX_SELECTION_BYTES`] is streamed straight to the
    /// requestor instead of being collected: the incoming and outgoing INCR
    /// transfers are paced by each other, so `incr` stays unused and at most
    /// one chunk waits here.
    stream: Option<StreamIn>,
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

#[derive(Default, Clone, Copy)]
struct SelState {
    /// The display whose client really owns it; we own it on the other.
    source: Option<usize>,
    /// When (each display's X time) we became the owner there, for TIMESTAMP.
    since: [Option<u32>; 2],
}

struct Relay {
    sides: [Side; 2],
    sels: Vec<SelState>,
    sel_names: Vec<&'static str>,
    forwards: Vec<Forward>,
    outgoing: Vec<Outgoing>,
    /// Transfer properties of conversions that were asked more than once:
    /// a late answer to an earlier ask may still come, so they are not used
    /// again for a while, and what arrives on them is thrown away (an INCR
    /// answer step by step, so the owner isn't left waiting).
    cooling: Vec<(usize, Atom, Instant)>,
    /// Values already fetched from an owner, per selection and target, so
    /// every requestor is served from one copy: a reader that closes early
    /// cannot cut the value short for the next one. Cleared when the owner
    /// changes.
    cache: Vec<CacheEntry>,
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

#[derive(Clone)]
struct CacheEntry {
    src: usize,
    sel: usize,
    /// The target atom of `src`.
    target: Atom,
    type_: Atom,
    format: u8,
    data: Arc<[u8]>,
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
                    let mut relay = Relay {
                        sides: [engine.take().expect("kept between runs"), d],
                        sels: vec![SelState::default(); sels.len()],
                        sel_names: sels.clone(),
                        forwards: Vec::new(),
                        outgoing: Vec::new(),
                        cooling: Vec::new(),
                        cache: Vec::new(),
                        capped: (0, None),
                        #[cfg(test)]
                        test_value_cap: MAX_SELECTION_BYTES,
                        #[cfg(test)]
                        refusal: std::cell::Cell::new(None),
                    };
                    let err = relay.run();
                    let [e, _] = relay.sides;
                    match err {
                        Failed::Engine(err) => {
                            crate::warning!("xvfb: clipboard relay: lost the engine display: {err}");
                            return;
                        }
                        Failed::Desk(err) => {
                            crate::warning!("xvfb: clipboard relay: lost Xwayland ({err}); reconnecting");
                            // nothing on the engine side may keep pointing at a
                            // desktop owner we can no longer reach
                            for &a in &e.sel_atoms {
                                if e.conn.get_selection_owner(a).ok().and_then(|c| c.reply().ok()).map(|r| r.owner)
                                    == Some(e.win)
                                {
                                    let _ = e.conn.set_selection_owner(NONE, a, CURRENT_TIME);
                                }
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
                    let ev = match self.sides[side].conn.poll_for_event() {
                        Ok(Some(ev)) => ev,
                        Ok(None) => break,
                        Err(e) => return fail(side, e.into()),
                    };
                    if let Err(e) = self.handle(side, ev) {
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
    /// person copied last) gets proxied on the other display.
    fn initial_sync(&mut self) -> Result<(), AnyError> {
        for i in 0..self.sels.len() {
            for side in [DESK, ENGINE] {
                let s = &self.sides[side];
                let owner = s.conn.get_selection_owner(s.sel_atoms[i])?.reply()?.owner;
                if owner != NONE && owner != s.win {
                    self.took(side, i)?;
                    break;
                }
            }
        }
        Ok(())
    }

    fn handle(&mut self, side: usize, ev: Event) -> Result<(), AnyError> {
        match ev {
            Event::XfixesSelectionNotify(e) => {
                let Some(i) = self.sides[side].sel_index(e.selection) else {
                    return Ok(());
                };
                if e.owner == self.sides[side].win {
                    // our own proxy ownership coming back
                    self.sels[i].since[side] = Some(e.selection_timestamp);
                } else if e.owner == NONE {
                    if self.sels[i].source == Some(side) {
                        crate::cliplog!(
                            "relay: {} {}: owner gone",
                            SIDE_NAMES[side],
                            self.sel_names[i]
                        );
                        self.owner_gone(side, i);
                        self.sels[i].source = None;
                        self.disown(other(side), i)?;
                    }
                } else {
                    crate::cliplog!(
                        "relay: {} {}: taken by window {:#x}",
                        SIDE_NAMES[side],
                        self.sel_names[i],
                        e.owner
                    );
                    self.took(side, i)?;
                }
            }
            Event::SelectionRequest(e) if e.owner == self.sides[side].win => {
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
            Event::Error(e) => {
                crate::cliplog!("relay: {} X error {:?}", SIDE_NAMES[side], e.error_kind)
            }
            _ => {}
        }
        Ok(())
    }

    /// A client on `side` took selection `i`: own it on the other display.
    fn took(&mut self, side: usize, i: usize) -> Result<(), AnyError> {
        self.sels[i].source = Some(side);
        self.cache.retain(|c| c.sel != i);
        let o = &self.sides[other(side)];
        o.conn
            .set_selection_owner(o.win, o.sel_atoms[i], CURRENT_TIME)?;
        Ok(())
    }

    /// The real owner of selection `i` on `side` went away: every conversion
    /// still waiting for it is refused now, not at [`TRANSFER_TIMEOUT`], so a
    /// requestor (and through it a Wayland reader) sees the failure at once
    /// instead of an empty success after the proxy ownership is dropped.
    fn owner_gone(&mut self, side: usize, i: usize) {
        self.cache.retain(|c| c.sel != i);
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
                let dst = other(f.src);
                if let Some(op) = self.outgoing.iter().position(|o| {
                    o.side == dst
                        && o.requestor == f.req.requestor
                        && o.property == f.req.property
                        && o.stream.is_some()
                }) {
                    self.outgoing.remove(op);
                }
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
                #[cfg(test)]
                self.note_refusal("owner went away");
                let _ = refuse(&self.sides[other(f.src)].conn, &f.req);
            }
        }
    }

    /// Gives up our proxy ownership of selection `i` on `side`, if we still hold it.
    fn disown(&mut self, side: usize, i: usize) -> Result<(), AnyError> {
        let s = &self.sides[side];
        let owner = s.conn.get_selection_owner(s.sel_atoms[i])?.reply()?.owner;
        if owner == s.win {
            s.conn
                .set_selection_owner(NONE, s.sel_atoms[i], CURRENT_TIME)?;
        }
        Ok(())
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
        let in_use: Vec<Atom> = self
            .forwards
            .iter()
            .filter(|f| f.src == src)
            .flat_map(|f| f.props.iter().copied())
            .chain(self.cooling.iter().filter(|c| c.0 == src).map(|c| c.1))
            .collect();
        let Some(&prop) = self.sides[src].ring.iter().find(|p| !in_use.contains(p)) else {
            crate::cliplog!("relay: too many conversions in flight; refusing one");
            #[cfg(test)]
            self.note_refusal("no free ring property");
            return refuse(&self.sides[side].conn, &e);
        };
        let target = translate(&mut self.sides, side, e.target)?;
        if let Some(hit) = self
            .cache
            .iter()
            .rev()
            .find(|c| c.src == src && c.sel == i && c.target == target)
            .cloned()
        {
            let now = Instant::now();
            let f = Forward {
                sel: i,
                src,
                prop: 0,
                props: Vec::new(),
                target,
                req: e,
                since: now,
                asked: now,
                retries: 0,
                incr: None,
                stream: None,
            };
            return self.deliver_shared(f, hit.type_, hit.format, hit.data);
        }
        let s = &self.sides[src];
        s.conn.delete_property(s.win, prop)?;
        s.conn
            .convert_selection(s.win, s.sel_atoms[i], target, prop, CURRENT_TIME)?;
        crate::cliplog!(
            "relay: {} asks {} for {:?}",
            SIDE_NAMES[side],
            SIDE_NAMES[src],
            String::from_utf8_lossy(
                &self.sides[src]
                    .names
                    .get(&target)
                    .cloned()
                    .unwrap_or_default()
            )
        );
        let now = Instant::now();
        self.forwards.push(Forward {
            sel: i,
            src,
            prop,
            props: vec![prop],
            target,
            req: e,
            since: now,
            asked: now,
            retries: 0,
            incr: None,
            stream: None,
        });
        Ok(())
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
            let target_name = self.sides[side].name(n.target)?;
            let mut found = None;
            for (k, f) in self.forwards.iter().enumerate() {
                if f.src == side && Some(f.sel) == i && f.incr.is_none() && f.stream.is_none() {
                    let dst = other(side);
                    if self.sides[dst]
                        .names
                        .get(&f.req.target)
                        .is_some_and(|t| *t == target_name)
                        || f.req.target <= LAST_PREDEFINED && f.req.target == n.target
                    {
                        found = Some(k);
                        break;
                    }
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
                for p in f.props {
                    self.cooling.push((side, p, Instant::now()));
                }
            }
            crate::cliplog!("relay: {} refused", SIDE_NAMES[side]);
            #[cfg(test)]
            self.note_refusal("owner refused");
            return refuse(&self.sides[other(side)].conn, &f.req);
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
            if hint > self.value_cap() {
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
            #[cfg(test)]
            self.note_refusal("bytes after");
            return refuse(&self.sides[other(side)].conn, &f.req);
        }
        let f = self.forwards.remove(pos);
        let type_ = r.type_;
        let format = r.format;
        let data = self.remember(f.src, f.sel, f.target, type_, format, r.value);
        self.deliver_shared(f, type_, format, data)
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
            let data = self.remember(f.src, f.sel, f.target, type_, format, data);
            return self.deliver_shared(f, type_, format, data);
        }
        if held + r.value.len() > INFLIGHT_CAP {
            let f = self.forwards.remove(pos);
            self.over_cap();
            self.cooling.push((side, prop, Instant::now()));
            #[cfg(test)]
            self.note_refusal("inflight cap (incr)");
            return refuse(&self.sides[other(side)].conn, &f.req);
        }
        let f = &mut self.forwards[pos];
        let (type_, format, buf) = f.incr.as_mut().expect("checked above");
        if buf.is_empty() {
            (*type_, *format) = (r.type_, r.format);
        }
        buf.extend_from_slice(&r.value);
        Ok(())
    }

    /// Records a fetched value so later requestors are served from it, and
    /// returns it for the requestor that fetched it.
    fn remember(
        &mut self,
        src: usize,
        sel: usize,
        target: Atom,
        type_: Atom,
        format: u8,
        data: Vec<u8>,
    ) -> Arc<[u8]> {
        let data: Arc<[u8]> = Arc::from(data);
        if data.len() > self.value_cap() {
            return data;
        }
        self.cache
            .retain(|c| !(c.src == src && c.sel == sel && c.target == target));
        let mut held: usize = self.cache.iter().map(|c| c.data.len()).sum();
        while held + data.len() > INFLIGHT_CAP {
            let Some(old) = self.cache.first() else {
                break;
            };
            held = held.saturating_sub(old.data.len());
            self.cache.remove(0);
        }
        self.cache.push(CacheEntry {
            src,
            sel,
            target,
            type_,
            format,
            data: data.clone(),
        });
        data
    }

    /// Hands a value from the owner on `f.src` to the requestor on the other
    /// display, translated to that display's atoms.
    fn deliver_shared(
        &mut self,
        f: Forward,
        type_: Atom,
        format: u8,
        mut data: Arc<[u8]>,
    ) -> Result<(), AnyError> {
        let (src, dst) = (f.src, other(f.src));
        if type_ == NONE {
            if !data.is_empty() {
                #[cfg(test)]
                self.note_refusal("type NONE with data");
                return refuse(&self.sides[dst].conn, &f.req);
            }
            // An INCR answer that ends with no byte at all carries no type in
            // its first and only step. That is a 0-byte value, not a refusal:
            // answer it as a 0-length property of the requested type at once.
            let type_d = f.req.target;
            let d = &self.sides[dst];
            d.conn.change_property(
                PropMode::REPLACE,
                f.req.requestor,
                f.req.property,
                type_d,
                format,
                0,
                &[],
            )?;
            return notify(&d.conn, &f.req, f.req.property);
        }
        let atom_valued = format == 32
            && (type_ == Atom::from(AtomEnum::ATOM)
                || self.sides[src].name(type_)? == b"ATOM_PAIR");
        if atom_valued {
            let mut out = Vec::with_capacity(data.len());
            let drop_multiple = f.req.target == self.sides[dst].targets;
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
                !(o.side == dst && o.requestor == f.req.requestor && o.property == f.req.property)
            });
            if self.held_bytes() + data.len() > INFLIGHT_CAP {
                self.over_cap();
                #[cfg(test)]
                self.note_refusal("inflight cap (deliver)");
                return refuse(&self.sides[dst].conn, &f.req);
            }
            let d = &self.sides[dst];
            // too big for one request: INCR, one step per deletion of the
            // property
            d.conn.change_window_attributes(
                f.req.requestor,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )?;
            d.conn.change_property32(
                PropMode::REPLACE,
                f.req.requestor,
                f.req.property,
                d.incr,
                &[data.len() as u32],
            )?;
            notify(&d.conn, &f.req, f.req.property)?;
            self.outgoing.push(Outgoing {
                side: dst,
                requestor: f.req.requestor,
                property: f.req.property,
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
            f.req.requestor,
            f.req.property,
            type_d,
            format,
            (data.len() / unit) as u32,
            data.as_ref(),
        )?;
        notify(&d.conn, &f.req, f.req.property)
    }

    /// Starts an outgoing INCR to the requestor and keeps the answer's
    /// conversion, so the chunks can be passed on one at a time.
    fn start_stream(
        &mut self,
        mut f: Forward,
        hint: usize,
        first: Option<(Atom, u8, Vec<u8>)>,
    ) -> Result<(), AnyError> {
        f.stream = Some(StreamIn {
            pending: first.into_iter().collect(),
        });
        let dst = other(f.src);
        let (requestor, property) = (f.req.requestor, f.req.property);
        {
            let d = &self.sides[dst];
            d.conn.change_window_attributes(
                requestor,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )?;
            d.conn.change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                d.incr,
                &[hint.min(u32::MAX as usize) as u32],
            )?;
            notify(&d.conn, &f.req, property)?;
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
            (other(f.src), f.req.requestor, f.req.property, f.req.target)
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
            if !self
                .outgoing
                .iter()
                .any(|x| x.side == side && x.requestor == o.requestor)
            {
                let _ = conn.change_window_attributes(
                    o.requestor,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
                );
            }
            return Ok(());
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
    /// answered at all yet, and drops stalled INCR transfers.
    fn expire(&mut self) {
        let mut k = 0;
        while k < self.forwards.len() {
            let f = &mut self.forwards[k];
            if f.since.elapsed() > TRANSFER_TIMEOUT {
                let f = self.forwards.remove(k);
                if f.stream.is_some() {
                    // a stalled stream is abandoned, never terminated: a
                    // truncated value must not look complete
                    let dst = other(f.src);
                    if let Some(op) = self.outgoing.iter().position(|o| {
                        o.side == dst
                            && o.requestor == f.req.requestor
                            && o.property == f.req.property
                            && o.stream.is_some()
                    }) {
                        self.outgoing.remove(op);
                    }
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
                    #[cfg(test)]
                    self.note_refusal("transfer timeout");
                    let _ = refuse(&self.sides[other(f.src)].conn, &f.req);
                }
                continue;
            }
            let retry = f.incr.is_none()
                && f.stream.is_none()
                && f.retries < MAX_RETRIES
                && f.asked.elapsed() >= RETRY_AFTER;
            if retry {
                let src = f.src;
                let in_use: Vec<Atom> = self
                    .forwards
                    .iter()
                    .filter(|g| g.src == src)
                    .flat_map(|g| g.props.iter().copied())
                    .chain(self.cooling.iter().filter(|c| c.0 == src).map(|c| c.1))
                    .collect();
                let Some(&prop) = self.sides[src].ring.iter().find(|p| !in_use.contains(p)) else {
                    crate::cliplog!("relay: no free property to ask again; waiting");
                    k += 1;
                    continue;
                };
                let s = &self.sides[src];
                let _ = s.conn.delete_property(s.win, prop);
                let f = &mut self.forwards[k];
                f.asked = Instant::now();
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
                // the requestor stopped reading: stop pulling chunks from the
                // owner too, and leave the stream without an end
                let src = other(o.side);
                if let Some(fp) = self.forwards.iter().position(|f| {
                    f.stream.is_some()
                        && f.src == src
                        && f.req.requestor == o.requestor
                        && f.req.property == o.property
                }) {
                    let f = self.forwards.remove(fp);
                    self.cooling.push((f.src, f.prop, Instant::now()));
                    crate::cliplog!(
                        "relay: {} {}: requestor stopped reading the stream; abandoned (no end)",
                        SIDE_NAMES[src],
                        self.sel_names[f.sel]
                    );
                }
            }
        }
        self.cooling.retain(|c| c.2.elapsed() <= TRANSFER_TIMEOUT);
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

    #[derive(Clone, Copy, PartialEq, Eq)]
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
        empty_incr: bool,
        force_incr: bool,
        /// The INCR size hint, lower than the value unless set.
        hint: Option<usize>,
        destroy_after_first_chunk: bool,
        answer_once: bool,
        answered: bool,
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
                empty_incr,
                force_incr: false,
                hint: None,
                destroy_after_first_chunk: false,
                answer_once: false,
                answered: false,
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
                    // a RETRY_AFTER re-ask while the first transfer is under
                    // way: the in-flight transfer goes on being answered; a
                    // request is refused only once it has ended (answer_once)
                    if self.answered && !matches!(self.mode, Mode::Idle) {
                        return;
                    }
                    if self.answer_once && self.answered {
                        self.conn
                            .send_event(
                                false,
                                e.requestor,
                                EventMask::NO_EVENT,
                                SelectionNotifyEvent {
                                    response_type: SELECTION_NOTIFY_EVENT,
                                    sequence: 0,
                                    time: e.time,
                                    requestor: e.requestor,
                                    selection: e.selection,
                                    target: e.target,
                                    property: NONE,
                                },
                            )
                            .unwrap();
                        self.conn.flush().unwrap();
                        return;
                    }
                    self.answered = true;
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
                            let end = (self.offset + 256 * 1024).min(self.value.len());
                            let chunk = &self.value[self.offset..end];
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
        let mut relay = Relay {
            sides: [
                Side::new(a.connect(), 0, &sels).unwrap(),
                Side::new(b.connect(), 0, &sels).unwrap(),
            ],
            sels: vec![SelState::default()],
            sel_names: sels.to_vec(),
            forwards: Vec::new(),
            outgoing: Vec::new(),
            cooling: Vec::new(),
            cache: Vec::new(),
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
                std::iter::from_fn(|| conn.poll_for_event().unwrap()).collect()
            };
            for ev in events {
                relay.handle(side, ev).unwrap();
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
                    == relay.sides[dst].win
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

    #[test]
    fn a_reader_that_closes_early_does_not_cut_the_next_one_short() {
        let Some((a, b, mut relay)) = relay_pair() else {
            return;
        };
        let (owner_side, requester_side) = (ENGINE, DESK);
        // larger than one X request on the requestor's display (lowered to
        // 32 KiB here), so the relay serves it in INCR steps and the first
        // reader can stop after one; small enough to stay far under
        // TRANSFER_TIMEOUT on a loaded run
        relay.sides[requester_side].max_req = 32 << 10;
        let value = vec![b'z'; 128 << 10];
        let sel_owner = relay.sides[owner_side].sel_atoms[0];
        let mut owner = Owner::new(a.connect(), sel_owner, value.clone(), false);
        owner.force_incr = true;
        owner.answer_once = true;
        let incr = relay.sides[requester_side].incr;
        let first_conn = b.connect();
        let first_win = window(&first_conn);
        let mut first = Requester::new(first_conn, first_win, incr);
        let property = intern(&first.conn, "_XWLBRIDGE_TEST");
        let target = intern(&first.conn, "UTF8_STRING");
        settle(&mut relay, &mut owner, &mut first, owner_side);
        first
            .conn
            .convert_selection(
                first.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        first.conn.flush().unwrap();
        // generous deadlines: the relay fetches the whole value from the owner in
        // INCR steps before the first chunk goes out, and the parallel test
        // run can make that take seconds (measured: over 5 s under load)
        let start = Instant::now();
        while first.got.is_empty() || !first.saw_incr {
            pump(&mut relay, &mut owner, &mut first);
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the first reader got no chunk"
            );
            std::thread::yield_now();
        }
        // the first reader stops after one chunk and goes away
        assert_eq!(relay.cache.len(), 1, "the value was fetched once");
        first.conn.destroy_window(first.win).unwrap();
        first.conn.flush().unwrap();
        drop(first);

        let second_conn = b.connect();
        let second_win = window(&second_conn);
        let mut second = Requester::new(second_conn, second_win, incr);
        let property = intern(&second.conn, "_XWLBRIDGE_TEST2");
        second
            .conn
            .convert_selection(
                second.win,
                relay.sides[requester_side].sel_atoms[0],
                target,
                property,
                CURRENT_TIME,
            )
            .unwrap();
        second.conn.flush().unwrap();
        let start = Instant::now();
        while !second.done {
            pump(&mut relay, &mut owner, &mut second);
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the second reader was not served"
            );
            std::thread::yield_now();
        }
        assert!(
            !second.refused,
            "the second reader must not be refused (refusal: {:?})",
            relay.refusal.get()
        );
        assert_eq!(second.got, value, "the second reader gets the whole value");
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
        assert!(relay.cache.is_empty(), "a streamed value is not cached");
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
        assert!(relay.cache.is_empty(), "a streamed value is not cached");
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
    fn a_value_at_the_cap_still_goes_the_cached_path() {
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
        assert_eq!(relay.cache.len(), 1, "a value at the cap is still cached");
        assert!(
            relay.forwards.iter().all(|f| f.stream.is_none()),
            "a value at the cap uses the buffered path"
        );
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
