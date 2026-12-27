//! Streaming X selection transfers, shared by the clipboard relay and drag and
//! drop: a value read from an owner (X -> fd) or served to a requestor (fd ->
//! X) without ever holding more than one chunk of it.
//!
//! The caller owns the X connection and drives the engine: it feeds it the X
//! events it reads, polls the fds [`Engine::fds`] names and calls
//! [`Engine::on_ready`], and wakes it at [`Engine::next_deadline`]. The engine
//! starts no threads and never waits; values too large for one request go by
//! INCR, a chunk at a time, and a chunk is read (or the property deleted to ask
//! for the next one) only once the previous one has been written.
//!
//! Conventions follow [`super::xrelay`]: [`CHUNK`] bytes per INCR step, and a
//! transfer that makes no progress for [`TIMEOUT`] is dropped.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::time::{Duration, Instant};

use x11rb::NONE;
use x11rb::connection::Connection as _;
use x11rb::connection::RequestConnection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, EventMask, PropMode, Property, SELECTION_NOTIFY_EVENT,
    SelectionNotifyEvent, SelectionRequestEvent, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::AnyError;
use super::heard::Heard;

/// How much of a large value goes per INCR step.
pub const CHUNK: usize = 256 * 1024;
/// A transfer that makes no progress for this long is dropped.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// Room a request's header and padding need.
const HEADER: usize = 1024;
/// The size of a temporary read buffer.
const READ_BUF: usize = 64 * 1024;

/// Which way the caller polls an fd for the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interest {
    Read,
    Write,
}

/// The atoms the engine needs, interned on the caller's connection.
#[derive(Clone, Copy, Debug)]
pub struct Atoms {
    pub incr: Atom,
}

impl Atoms {
    pub fn intern(conn: &RustConnection) -> Result<Atoms, AnyError> {
        let incr = conn.intern_atom(false, b"INCR")?.reply()?.atom;
        Ok(Atoms { incr })
    }
}

/// A read from an owner, X -> fd.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadId(pub u64);

/// A value served to a requestor, fd -> X.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteId(pub u64);

/// A finished transfer. Its fd has been closed.
#[derive(Debug)]
pub enum Done {
    Read(ReadId, Result<(), AnyError>),
    Write(WriteId, Result<(), AnyError>),
}

impl Done {
    pub fn id(&self) -> u64 {
        match self {
            Done::Read(ReadId(id), _) | Done::Write(WriteId(id), _) => *id,
        }
    }

    pub fn is_ok(&self) -> bool {
        match self {
            Done::Read(_, r) | Done::Write(_, r) => r.is_ok(),
        }
    }
}

enum ReadPhase {
    /// Our conversion is out; the owner has not answered yet.
    Waiting,
    /// A whole value is being written to the fd.
    Whole { data: Vec<u8>, offset: usize },
    /// An INCR answer: `data` is the chunk being written, and the property is
    /// deleted (asking for the next chunk) only once it is all in the fd.
    Incr { data: Vec<u8>, offset: usize },
}

struct Read {
    id: ReadId,
    requestor: Window,
    selection: Atom,
    target: Atom,
    property: Atom,
    fd: OwnedFd,
    phase: ReadPhase,
    since: Instant,
}

enum WritePhase {
    /// Reading the fd to learn whether the value fits one request.
    Probe { out: Vec<u8>, limit: usize },
    /// INCR: `out` holds bytes read from the fd but not yet sent.
    Incr {
        out: Vec<u8>,
        offset: usize,
        eof: bool,
        /// The property was written; the requestor now owes us a deletion.
        waiting: bool,
    },
}

struct Write {
    id: WriteId,
    requestor: Window,
    selection: Atom,
    target: Atom,
    property: Atom,
    time: u32,
    fd: OwnedFd,
    phase: WritePhase,
    since: Instant,
}

/// Selection transfer engine on a caller-owned connection.
pub struct Engine {
    atoms: Atoms,
    /// What the caller's connection hears of the windows: a requestor can be
    /// a window that others listen to.
    heard: Rc<Heard>,
    reads: Vec<Read>,
    writes: Vec<Write>,
    next_id: u64,
    clock: Box<dyn Fn() -> Instant>,
}

impl Engine {
    pub fn new(atoms: Atoms, heard: Rc<Heard>) -> Engine {
        Engine {
            atoms,
            heard,
            reads: Vec::new(),
            writes: Vec::new(),
            next_id: 1,
            clock: Box::new(Instant::now),
        }
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Asks the owner of `selection` for `target` into `property` on
    /// `requestor`, and writes what it answers to `fd`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_read(
        &mut self,
        conn: &RustConnection,
        selection: Atom,
        target: Atom,
        property: Atom,
        requestor: Window,
        time: u32,
        fd: OwnedFd,
    ) -> Result<ReadId, AnyError> {
        nonblocking(fd.as_raw_fd())?;
        self.heard
            .keep(conn, requestor, EventMask::PROPERTY_CHANGE)?;
        conn.convert_selection(requestor, selection, target, property, time)?;
        conn.flush()?;
        let id = ReadId(self.id());
        self.reads.push(Read {
            id,
            requestor,
            selection,
            target,
            property,
            fd,
            phase: ReadPhase::Waiting,
            since: self.now(),
        });
        Ok(id)
    }

    /// Answers `request` by reading `fd`, as the owner of the selection.
    pub fn answer(
        &mut self,
        conn: &RustConnection,
        request: &SelectionRequestEvent,
        fd: OwnedFd,
    ) -> Result<WriteId, AnyError> {
        nonblocking(fd.as_raw_fd())?;
        // An obsolete requestor leaves the property out: the target names it.
        let property = if request.property == NONE {
            request.target
        } else {
            request.property
        };
        let limit = conn.maximum_request_bytes().saturating_sub(HEADER);
        let id = WriteId(self.id());
        self.writes.push(Write {
            id,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property,
            time: request.time,
            fd,
            phase: WritePhase::Probe {
                out: Vec::new(),
                limit,
            },
            since: self.now(),
        });
        Ok(id)
    }

    /// The fds the caller must poll, and which way. A transfer waiting for an
    /// X event (a conversion answer, an INCR step) has no fd to poll.
    pub fn fds(&self) -> Vec<(RawFd, Interest)> {
        let reads = self.reads.iter().filter_map(|r| match &r.phase {
            ReadPhase::Waiting => None,
            ReadPhase::Whole { .. } => Some((r.fd.as_raw_fd(), Interest::Write)),
            ReadPhase::Incr { data, .. } if !data.is_empty() => {
                Some((r.fd.as_raw_fd(), Interest::Write))
            }
            ReadPhase::Incr { .. } => None,
        });
        let writes = self.writes.iter().filter_map(|w| match &w.phase {
            WritePhase::Probe { .. } => Some((w.fd.as_raw_fd(), Interest::Read)),
            WritePhase::Incr { waiting: false, .. } => Some((w.fd.as_raw_fd(), Interest::Read)),
            WritePhase::Incr { .. } => None,
        });
        reads.chain(writes).collect()
    }

    /// Bytes of values currently held by the engine (one chunk per INCR
    /// transfer; a value that still fits one request while probing).
    pub fn buffered_bytes(&self) -> usize {
        let reads = self.reads.iter().map(|r| match &r.phase {
            ReadPhase::Waiting => 0,
            ReadPhase::Whole { data, .. } | ReadPhase::Incr { data, .. } => data.len(),
        });
        let writes = self.writes.iter().map(|w| match &w.phase {
            WritePhase::Probe { out, .. } => out.len(),
            WritePhase::Incr { out, .. } => out.len(),
        });
        reads.sum::<usize>() + writes.sum::<usize>()
    }

    /// The earliest instant [`on_deadline`](Self::on_deadline) has work for.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.reads
            .iter()
            .map(|r| r.since)
            .chain(self.writes.iter().map(|w| w.since))
            .map(|since| since + TIMEOUT)
            .min()
    }

    /// Drops transfers that made no progress for [`TIMEOUT`].
    pub fn on_deadline(&mut self, conn: &RustConnection, now: Instant) -> Vec<Done> {
        let mut done = Vec::new();
        for idx in (0..self.reads.len()).rev() {
            if now.saturating_duration_since(self.reads[idx].since) >= TIMEOUT {
                done.push(self.finish_read(conn, idx, Err(timeout("read"))));
            }
        }
        for idx in (0..self.writes.len()).rev() {
            if now.saturating_duration_since(self.writes[idx].since) >= TIMEOUT {
                done.push(self.finish_write(conn, idx, Err(timeout("write"))));
            }
        }
        done
    }

    /// Feeds one X event. Finished transfers are returned.
    pub fn on_event(&mut self, conn: &RustConnection, event: &Event) -> Vec<Done> {
        match event {
            Event::SelectionNotify(e) => self.selection_notify(conn, e),
            Event::PropertyNotify(e) if e.state == Property::NEW_VALUE => {
                self.property_new_value(conn, e.window, e.atom)
            }
            Event::PropertyNotify(e) if e.state == Property::DELETE => {
                self.property_delete(conn, e.window, e.atom)
            }
            Event::DestroyNotify(e) => self.requestor_gone(conn, e.window),
            Event::Error(e) => self.x_error(conn, e.bad_value),
            _ => Vec::new(),
        }
    }

    /// The caller saw `fd` ready: makes as much progress as it can without
    /// blocking.
    pub fn on_ready(&mut self, conn: &RustConnection, fd: RawFd) -> Vec<Done> {
        if let Some(idx) = self.reads.iter().position(|r| r.fd.as_raw_fd() == fd) {
            return self.reader_write(conn, idx).into_iter().collect();
        }
        if let Some(idx) = self.writes.iter().position(|w| w.fd.as_raw_fd() == fd) {
            return self.write_pump(conn, idx).into_iter().collect();
        }
        Vec::new()
    }

    fn selection_notify(&mut self, conn: &RustConnection, e: &SelectionNotifyEvent) -> Vec<Done> {
        let Some(idx) = self.reads.iter().position(|r| {
            r.requestor == e.requestor
                && r.selection == e.selection
                && (e.property != NONE || r.target == e.target)
                && (e.property == NONE || r.property == e.property)
        }) else {
            return Vec::new();
        };
        let now = self.now();
        let words = (conn.maximum_request_bytes() / 4) as u32;
        let step = {
            let r = &mut self.reads[idx];
            r.since = now;
            match conn.get_property(true, r.requestor, e.property, AtomEnum::ANY, 0, words) {
                Err(e) => Err(e.into()),
                Ok(c) => match c.reply() {
                    Err(e) => Err(e.into()),
                    Ok(p) if p.type_ == self.atoms.incr => Ok(None),
                    Ok(p) if p.bytes_after > 0 => Err(refused()),
                    Ok(p) => Ok(Some(p.value)),
                },
            }
        };
        match step {
            Ok(None) => {
                // The read above deleted the property: that asks the owner
                // for its first chunk.
                self.reads[idx].phase = ReadPhase::Incr {
                    data: Vec::new(),
                    offset: 0,
                };
                Vec::new()
            }
            Ok(Some(data)) => {
                self.reads[idx].phase = ReadPhase::Whole { data, offset: 0 };
                self.reader_write(conn, idx).into_iter().collect()
            }
            Err(e) => vec![self.finish_read(conn, idx, Err(e))],
        }
    }

    fn property_new_value(
        &mut self,
        conn: &RustConnection,
        window: Window,
        property: Atom,
    ) -> Vec<Done> {
        let Some(idx) = self.reads.iter().position(|r| {
            r.requestor == window
                && r.property == property
                && matches!(r.phase, ReadPhase::Incr { .. })
        }) else {
            return Vec::new();
        };
        let now = self.now();
        let words = (conn.maximum_request_bytes() / 4) as u32;
        let p = match conn.get_property(false, window, property, AtomEnum::ANY, 0, words) {
            Err(e) => return vec![self.finish_read(conn, idx, Err(e.into()))],
            Ok(c) => match c.reply() {
                Ok(p) => p,
                Err(e) => return vec![self.finish_read(conn, idx, Err(e.into()))],
            },
        };
        if p.bytes_after > 0 {
            // A chunk bigger than one request cannot be read whole: the owner
            // is not following INCR.
            return vec![self.finish_read(conn, idx, Err(refused()))];
        }
        let value = p.value;
        self.reads[idx].since = now;
        if value.is_empty() {
            // The final, zero-length step.
            let _ = conn.delete_property(window, property);
            let _ = conn.flush();
            return vec![self.finish_read(conn, idx, Ok(()))];
        }
        if let ReadPhase::Incr { data, .. } = &mut self.reads[idx].phase {
            data.extend_from_slice(&value);
        }
        self.reader_write(conn, idx).into_iter().collect()
    }

    fn property_delete(
        &mut self,
        conn: &RustConnection,
        window: Window,
        property: Atom,
    ) -> Vec<Done> {
        let Some(idx) = self.writes.iter().position(|w| {
            w.requestor == window
                && w.property == property
                && matches!(w.phase, WritePhase::Incr { waiting: true, .. })
        }) else {
            return Vec::new();
        };
        let now = self.now();
        if let WritePhase::Incr { waiting, .. } = &mut self.writes[idx].phase {
            *waiting = false;
        }
        self.writes[idx].since = now;
        self.write_pump(conn, idx).into_iter().collect()
    }

    fn requestor_gone(&mut self, conn: &RustConnection, window: Window) -> Vec<Done> {
        let mut done = Vec::new();
        for idx in (0..self.writes.len()).rev() {
            if self.writes[idx].requestor == window {
                done.push(self.finish_write(conn, idx, Err(gone())));
            }
        }
        for idx in (0..self.reads.len()).rev() {
            if self.reads[idx].requestor == window {
                done.push(self.finish_read(conn, idx, Err(gone())));
            }
        }
        done
    }

    fn x_error(&mut self, conn: &RustConnection, bad_value: u32) -> Vec<Done> {
        let mut done = Vec::new();
        for idx in (0..self.writes.len()).rev() {
            if self.writes[idx].requestor == bad_value {
                done.push(self.finish_write(conn, idx, Err(gone())));
            }
        }
        for idx in (0..self.reads.len()).rev() {
            if self.reads[idx].requestor == bad_value {
                done.push(self.finish_read(conn, idx, Err(gone())));
            }
        }
        done
    }

    /// Writes what a read has for its fd, as far as the fd takes it.
    fn reader_write(&mut self, conn: &RustConnection, idx: usize) -> Option<Done> {
        let now = self.now();
        let result: Result<bool, AnyError> = {
            let r = &mut self.reads[idx];
            r.since = now;
            let raw = r.fd.as_raw_fd();
            match &mut r.phase {
                ReadPhase::Waiting => Ok(false),
                ReadPhase::Whole { data, offset } => match write_all(raw, data, offset) {
                    Ok(()) => Ok(true),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
                    Err(e) => Err(e.into()),
                },
                ReadPhase::Incr { data, offset } => {
                    match write_all(raw, data, offset) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return None,
                        Err(e) => return Some(self.finish_read(conn, idx, Err(e.into()))),
                    }
                    if data.is_empty() {
                        Ok(false)
                    } else {
                        // The chunk is in the fd: deleting the property asks
                        // the owner for the next one (the backpressure that
                        // bounds our memory).
                        data.clear();
                        *offset = 0;
                        match conn.delete_property(r.requestor, r.property) {
                            Ok(_) => {
                                let _ = conn.flush();
                                Ok(false)
                            }
                            Err(e) => Err(e.into()),
                        }
                    }
                }
            }
        };
        match result {
            Ok(true) => Some(self.finish_read(conn, idx, Ok(()))),
            Ok(false) => None,
            Err(e) => Some(self.finish_read(conn, idx, Err(e))),
        }
    }

    /// Serves more of a write's fd to its requestor.
    fn write_pump(&mut self, conn: &RustConnection, idx: usize) -> Option<Done> {
        let now = self.now();
        self.writes[idx].since = now;
        let probing = matches!(self.writes[idx].phase, WritePhase::Probe { .. });
        let result = if probing {
            self.pump_probe(conn, idx)
        } else {
            self.pump_incr(conn, idx)
        };
        match result {
            Ok(true) => Some(self.finish_write(conn, idx, Ok(()))),
            Ok(false) => None,
            Err(e) => Some(self.finish_write(conn, idx, Err(e))),
        }
    }

    /// Reads a probe until the value is known to fit one request, or to be
    /// too large. `Ok(true)` means the whole value was sent.
    fn pump_probe(&mut self, conn: &RustConnection, idx: usize) -> Result<bool, AnyError> {
        let mut eof = false;
        let mut whole = None;
        {
            let w = &mut self.writes[idx];
            let WritePhase::Probe { out, limit } = &mut w.phase else {
                return Ok(false);
            };
            let mut buf = [0u8; READ_BUF];
            loop {
                let room = limit.saturating_add(1).saturating_sub(out.len());
                if room == 0 {
                    break;
                }
                let want = room.min(buf.len());
                match read_fd(w.fd.as_raw_fd(), &mut buf[..want]) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e.into()),
                }
            }
            if eof && out.len() <= *limit {
                whole = Some(std::mem::take(out));
            }
        }
        if let Some(data) = whole {
            let w = &self.writes[idx];
            conn.change_property(
                PropMode::REPLACE,
                w.requestor,
                w.property,
                w.target,
                8,
                data.len() as u32,
                &data,
            )?;
            notify(conn, w, w.property)?;
            let _ = conn.flush();
            return Ok(true);
        }
        let too_big = match &self.writes[idx].phase {
            WritePhase::Probe { out, limit } => out.len() > *limit,
            WritePhase::Incr { .. } => false,
        };
        if too_big {
            self.start_incr(conn, idx, eof)?;
        }
        Ok(false)
    }

    /// Switches a probe to INCR once the value is known not to fit one
    /// request; the bytes read so far are its lower-bound size and first data.
    fn start_incr(&mut self, conn: &RustConnection, idx: usize, eof: bool) -> Result<(), AnyError> {
        let data = {
            let w = &mut self.writes[idx];
            let WritePhase::Probe { out, .. } = &mut w.phase else {
                return Ok(());
            };
            std::mem::take(out)
        };
        let w = &self.writes[idx];
        self.heard.transfer(
            conn,
            w.requestor,
            EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY,
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            w.requestor,
            w.property,
            self.atoms.incr,
            &[data.len() as u32],
        )?;
        notify(conn, w, w.property)?;
        let _ = conn.flush();
        self.writes[idx].phase = WritePhase::Incr {
            out: data,
            offset: 0,
            eof,
            waiting: true,
        };
        Ok(())
    }

    /// Serves the next INCR step. `Ok(true)` means the final zero-length step
    /// went out.
    fn pump_incr(&mut self, conn: &RustConnection, idx: usize) -> Result<bool, AnyError> {
        let w = &mut self.writes[idx];
        let WritePhase::Incr {
            out,
            offset,
            eof,
            waiting,
        } = &mut w.phase
        else {
            return Ok(false);
        };
        if *waiting {
            return Ok(false);
        }
        if *offset >= out.len() {
            out.clear();
            *offset = 0;
            let mut buf = [0u8; READ_BUF];
            while out.len() < CHUNK && !*eof {
                let want = (CHUNK - out.len()).min(buf.len());
                match read_fd(w.fd.as_raw_fd(), &mut buf[..want]) {
                    Ok(0) => *eof = true,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if out.is_empty() {
            if *eof {
                conn.change_property(
                    PropMode::REPLACE,
                    w.requestor,
                    w.property,
                    w.target,
                    8,
                    0,
                    &[],
                )?;
                let _ = conn.flush();
                return Ok(true);
            }
            return Ok(false);
        }
        let end = (*offset + CHUNK).min(out.len());
        let chunk = &out[*offset..end];
        conn.change_property(
            PropMode::REPLACE,
            w.requestor,
            w.property,
            w.target,
            8,
            chunk.len() as u32,
            chunk,
        )?;
        let _ = conn.flush();
        *offset = end;
        *waiting = true;
        Ok(false)
    }

    fn finish_read(
        &mut self,
        conn: &RustConnection,
        idx: usize,
        result: Result<(), AnyError>,
    ) -> Done {
        let _ = conn;
        let r = self.reads.remove(idx);
        Done::Read(r.id, result)
    }

    fn finish_write(
        &mut self,
        conn: &RustConnection,
        idx: usize,
        result: Result<(), AnyError>,
    ) -> Done {
        let w = self.writes.remove(idx);
        self.release(conn, w.requestor);
        Done::Write(w.id, result)
    }

    /// Ends what the transfers hear of the requestor's window, unless
    /// another one still watches it.
    fn release(&self, conn: &RustConnection, window: Window) {
        if self.reads.iter().any(|r| r.requestor == window)
            || self.writes.iter().any(|w| w.requestor == window)
        {
            return;
        }
        let _ = self.heard.transfer_over(conn, window);
        let _ = conn.flush();
    }
}

fn read_fd(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(e);
    }
}

fn write_all(fd: RawFd, data: &[u8], offset: &mut usize) -> io::Result<()> {
    while *offset < data.len() {
        let n = unsafe { libc::write(fd, data[*offset..].as_ptr().cast(), data.len() - *offset) };
        if n > 0 {
            *offset += n as usize;
            continue;
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(e);
    }
    Ok(())
}

fn nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn notify(conn: &RustConnection, w: &Write, property: Atom) -> Result<(), AnyError> {
    conn.send_event(
        false,
        w.requestor,
        EventMask::NO_EVENT,
        SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: w.time,
            requestor: w.requestor,
            selection: w.selection,
            target: w.target,
            property,
        },
    )?;
    Ok(())
}

fn timeout(what: &'static str) -> AnyError {
    Box::new(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("selection {what} timed out"),
    ))
}

fn refused() -> AnyError {
    Box::new(io::Error::other("selection conversion refused"))
}

fn gone() -> AnyError {
    Box::new(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "selection requestor went away",
    ))
}

#[cfg(test)]
mod tests {
    use std::os::fd::FromRawFd;

    use x11rb::CURRENT_TIME;
    use x11rb::protocol::xproto::{
        ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
        SelectionRequestEvent, Window, WindowClass,
    };

    use super::*;
    use crate::xvfb::tests::TestXvfb;

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn intern(conn: &RustConnection, name: &str) -> Atom {
        conn.intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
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
            &CreateWindowAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
        )
        .unwrap();
        conn.flush().unwrap();
        win
    }

    fn data(n: usize, seed: u64) -> Vec<u8> {
        (0..n)
            .map(|i| ((i as u64).wrapping_mul(31).wrapping_add(seed) % 251) as u8)
            .collect()
    }

    fn checksum(data: &[u8]) -> (usize, u64) {
        let sum = data.iter().enumerate().fold(0u64, |a, (i, &b)| {
            a.wrapping_add((b as u64 + 1).wrapping_mul(i as u64 + 1))
        });
        (data.len(), sum)
    }

    fn set_nonblocking(fd: RawFd) {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0);
    }

    fn read_avail(fd: RawFd, out: &mut Vec<u8>, limit: usize) {
        let mut buf = [0u8; READ_BUF];
        let mut left = limit;
        while left > 0 {
            let want = left.min(buf.len());
            match read_fd(fd, &mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    left -= n;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("read: {e}"),
            }
        }
    }

    fn feed(fd: RawFd, value: &[u8], offset: &mut usize) {
        while *offset < value.len() {
            let n =
                unsafe { libc::write(fd, value[*offset..].as_ptr().cast(), value.len() - *offset) };
            if n > 0 {
                *offset += n as usize;
                continue;
            }
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                break;
            }
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            panic!("write: {e}");
        }
    }

    fn engine_step(engine: &mut Engine, conn: &RustConnection) -> Vec<Done> {
        let mut done = Vec::new();
        while let Some(ev) = conn.poll_for_event().unwrap() {
            done.extend(engine.on_event(conn, &ev));
        }
        for (fd, _) in engine.fds() {
            done.extend(engine.on_ready(conn, fd));
        }
        done
    }

    struct Owner<'a> {
        conn: &'a RustConnection,
        win: Window,
        incr: Atom,
        value: Vec<u8>,
        offset: usize,
        requestor: Window,
        target: Atom,
        property: Atom,
        force_incr: bool,
        answer_chunks: bool,
    }

    impl<'a> Owner<'a> {
        fn new(conn: &'a RustConnection, selection: Atom, value: Vec<u8>, incr: Atom) -> Owner<'a> {
            let win = window(conn);
            conn.set_selection_owner(win, selection, CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
            Owner {
                conn,
                win,
                incr,
                value,
                offset: 0,
                requestor: NONE,
                target: 0,
                property: 0,
                force_incr: false,
                answer_chunks: true,
            }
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
                Event::SelectionRequest(e) if e.owner == self.win => {
                    self.requestor = e.requestor;
                    self.target = e.target;
                    self.property = if e.property == NONE {
                        e.target
                    } else {
                        e.property
                    };
                    self.offset = 0;
                    // The owner watches the requestor's property to learn
                    // when it may send the next INCR chunk.
                    self.conn
                        .change_window_attributes(
                            e.requestor,
                            &ChangeWindowAttributesAux::new()
                                .event_mask(EventMask::PROPERTY_CHANGE),
                        )
                        .unwrap();
                    if self.force_incr
                        || self.value.len() + HEADER > self.conn.maximum_request_bytes()
                    {
                        self.conn
                            .change_property32(
                                PropMode::REPLACE,
                                e.requestor,
                                self.property,
                                self.incr,
                                &[self.value.len() as u32],
                            )
                            .unwrap();
                        self.notify(e, self.property);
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
                    }
                    self.conn.flush().unwrap();
                }
                Event::PropertyNotify(e)
                    if e.state == Property::DELETE
                        && e.window == self.requestor
                        && e.atom == self.property =>
                {
                    if !self.answer_chunks {
                        return;
                    }
                    let end = (self.offset + CHUNK).min(self.value.len());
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
                    self.conn.flush().unwrap();
                }
                _ => {}
            }
        }
    }

    fn peer_step(peer: &RustConnection, owners: &mut [&mut Owner<'_>]) {
        while let Some(ev) = peer.poll_for_event().unwrap() {
            for owner in owners.iter_mut() {
                owner.on_event(&ev);
            }
        }
    }

    fn read_case(xvfb: &TestXvfb, value: Vec<u8>, slow: bool) -> Vec<u8> {
        let engine_conn = xvfb.connect();
        let peer = xvfb.connect();
        let atoms = Atoms::intern(&engine_conn).unwrap();
        let selection = intern(&peer, "XWL_XSEL_TEST");
        let target = intern(&peer, "UTF8_STRING");
        let property = intern(&engine_conn, "_XWL_XSEL_TEST");
        let mut owner = Owner::new(&peer, selection, value.clone(), atoms.incr);
        let requestor = window(&engine_conn);
        let (rd, wr) = pipe();
        set_nonblocking(rd.as_raw_fd());
        let mut engine = Engine::new(atoms, Rc::default());
        let id = engine
            .start_read(
                &engine_conn,
                selection,
                target,
                property,
                requestor,
                CURRENT_TIME,
                wr,
            )
            .unwrap();
        assert_eq!(id.0, 1);
        assert!(engine.next_deadline().is_some());
        let mut got = Vec::with_capacity(value.len());
        let start = Instant::now();
        let mut finished = false;
        while !finished {
            let done = engine_step(&mut engine, &engine_conn);
            peer_step(&peer, &mut [&mut owner]);
            if slow {
                read_avail(rd.as_raw_fd(), &mut got, READ_BUF);
                assert!(
                    engine.buffered_bytes() <= 2 * CHUNK,
                    "engine held {} bytes",
                    engine.buffered_bytes()
                );
            } else {
                read_avail(rd.as_raw_fd(), &mut got, usize::MAX);
            }
            for d in done {
                assert!(d.is_ok(), "transfer {:x} failed", d.id());
                match d {
                    Done::Read(_, r) => {
                        r.unwrap();
                        finished = true;
                    }
                    Done::Write(..) => panic!("unexpected write"),
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "read of {} bytes took too long",
                value.len()
            );
            std::thread::yield_now();
        }
        read_avail(rd.as_raw_fd(), &mut got, usize::MAX);
        assert!(engine.fds().is_empty());
        assert_eq!(engine.buffered_bytes(), 0);
        got
    }

    #[test]
    fn reads_values_of_every_size_through_the_engine() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let max = xvfb.connect().maximum_request_bytes();
        let limit = max - HEADER;
        for (k, n) in [0, 1, limit - 1, limit, max - 1, max, (64 << 20) + 1]
            .into_iter()
            .enumerate()
        {
            let value = data(n, k as u64);
            let got = read_case(&xvfb, value.clone(), false);
            assert_eq!(checksum(&got), checksum(&value), "read of {n} bytes");
        }
    }

    struct Requester {
        window: Window,
        property: Atom,
        incr: Atom,
        got: Vec<u8>,
        saw_incr: bool,
        done: bool,
    }

    impl Requester {
        fn on_event(&mut self, conn: &RustConnection, ev: &Event) {
            let property = match ev {
                Event::SelectionNotify(e) if e.requestor == self.window => {
                    assert_ne!(e.property, NONE, "the owner refused");
                    e.property
                }
                Event::PropertyNotify(e)
                    if self.saw_incr
                        && e.state == Property::NEW_VALUE
                        && e.window == self.window
                        && e.atom == self.property =>
                {
                    e.atom
                }
                _ => return,
            };
            let words = (conn.maximum_request_bytes() / 4) as u32;
            let p = conn
                .get_property(true, self.window, property, AtomEnum::ANY, 0, words)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(p.bytes_after, 0);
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

    fn write_case(xvfb: &TestXvfb, value: Vec<u8>) -> (Vec<u8>, bool) {
        let engine_conn = xvfb.connect();
        let peer = xvfb.connect();
        let atoms = Atoms::intern(&engine_conn).unwrap();
        let selection = intern(&peer, "XWL_XSEL_TEST");
        let target = intern(&peer, "UTF8_STRING");
        let property = intern(&peer, "_XWL_XSEL_TEST");
        let owner = window(&engine_conn);
        engine_conn
            .set_selection_owner(owner, selection, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        let requestor = window(&peer);
        let (rd, wr) = pipe();
        set_nonblocking(wr.as_raw_fd());
        let mut engine = Engine::new(atoms, Rc::default());
        let mut requester = Requester {
            window: requestor,
            property,
            incr: atoms.incr,
            got: Vec::new(),
            saw_incr: false,
            done: false,
        };
        peer.convert_selection(requestor, selection, target, property, CURRENT_TIME)
            .unwrap();
        peer.flush().unwrap();
        let mut read_end = Some(rd);
        let mut write_end = Some(wr);
        let mut fed = 0;
        let start = Instant::now();
        while !requester.done {
            if let Some(fd) = write_end.as_ref() {
                feed(fd.as_raw_fd(), &value, &mut fed);
                if fed == value.len() {
                    write_end = None;
                }
            }
            while let Some(ev) = engine_conn.poll_for_event().unwrap() {
                match ev {
                    Event::SelectionRequest(e) => {
                        let fd = read_end.take().expect("one selection request");
                        engine.answer(&engine_conn, &e, fd).unwrap();
                    }
                    _ => {
                        engine.on_event(&engine_conn, &ev);
                    }
                }
            }
            for (fd, _) in engine.fds() {
                engine.on_ready(&engine_conn, fd);
            }
            while let Some(ev) = peer.poll_for_event().unwrap() {
                requester.on_event(&peer, &ev);
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "write of {} bytes took too long",
                value.len()
            );
            std::thread::yield_now();
        }
        assert!(read_end.is_none());
        (requester.got, requester.saw_incr)
    }

    #[test]
    fn writes_values_of_every_size_through_the_engine() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let max = xvfb.connect().maximum_request_bytes();
        let limit = max - HEADER;
        for (k, n) in [0, 1, limit - 1, limit, max - 1, max, (64 << 20) + 1]
            .into_iter()
            .enumerate()
        {
            let value = data(n, k as u64 + 7);
            let (got, _) = write_case(&xvfb, value.clone());
            assert_eq!(checksum(&got), checksum(&value), "write of {n} bytes");
        }
    }

    #[test]
    fn a_slow_reader_keeps_the_engine_to_at_most_two_chunks() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let value = data(64 << 20, 11);
        let got = read_case(&xvfb, value.clone(), true);
        assert_eq!(checksum(&got), checksum(&value));
    }

    fn poll_revents(fd: RawFd, events: i16) -> i16 {
        let mut p = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        assert!(unsafe { libc::poll(&mut p, 1, 0) } >= 0);
        p.revents
    }

    /// Whether `fd` (a pipe's read end) sees its writer gone within 2 s: a
    /// test thread that has just forked, and not exec'd yet, holds a copy of
    /// every fd for a moment, so the hang-up can come a little later than the
    /// engine's close.
    fn hung_up(fd: RawFd) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let mut p = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            assert!(unsafe { libc::poll(&mut p, 1, 50) } >= 0);
            if p.revents & libc::POLLHUP != 0 {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
        }
    }

    /// Whether the pipe whose write end is `fd` has no reader any more,
    /// within 30 s: as in [`hung_up`], a test thread that has just forked
    /// holds a copy of the read end until its child execs, so the engine's
    /// close is not the last one for a moment.
    fn unread(fd: RawFd) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while poll_revents(fd, libc::POLLOUT) & libc::POLLERR == 0 {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    #[test]
    fn a_destroyed_requestor_stops_an_incr_write() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let engine_conn = xvfb.connect();
        let peer = xvfb.connect();
        let atoms = Atoms::intern(&engine_conn).unwrap();
        let selection = intern(&peer, "XWL_XSEL_TEST");
        let target = intern(&peer, "UTF8_STRING");
        let property = intern(&peer, "_XWL_XSEL_TEST");
        let owner = window(&engine_conn);
        engine_conn
            .set_selection_owner(owner, selection, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        let requestor = window(&peer);
        let (rd, wr) = pipe();
        set_nonblocking(wr.as_raw_fd());
        let raw_write = wr.as_raw_fd();
        let now = Rc::new(std::cell::Cell::new(Instant::now()));
        let mut engine = Engine::new(atoms, Rc::default());
        let clock = now.clone();
        engine.clock = Box::new(move || clock.get());
        let mut requester = Requester {
            window: requestor,
            property,
            incr: atoms.incr,
            got: Vec::new(),
            saw_incr: false,
            done: false,
        };
        let value = data(engine_conn.maximum_request_bytes() + 2 * CHUNK, 3);
        peer.convert_selection(requestor, selection, target, property, CURRENT_TIME)
            .unwrap();
        peer.flush().unwrap();
        let mut read_end = Some(rd);
        let write_end = Some(wr);
        let mut fed = 0;
        let mut destroyed = false;
        let mut result = None;
        let deadline = Instant::now() + Duration::from_secs(30);
        while result.is_none() {
            if let (false, Some(fd)) = (destroyed, write_end.as_ref()) {
                feed(fd.as_raw_fd(), &value, &mut fed);
            }
            while let Some(ev) = engine_conn.poll_for_event().unwrap() {
                match ev {
                    Event::SelectionRequest(e) if result.is_none() && read_end.is_some() => {
                        let fd = read_end.take().unwrap();
                        engine.answer(&engine_conn, &e, fd).unwrap();
                    }
                    _ => {
                        if result.is_none() {
                            result = engine.on_event(&engine_conn, &ev).into_iter().next();
                        }
                    }
                }
            }
            for (fd, _) in engine.fds() {
                if result.is_none() {
                    result = engine.on_ready(&engine_conn, fd).into_iter().next();
                }
            }
            while let Some(ev) = peer.poll_for_event().unwrap() {
                requester.on_event(&peer, &ev);
            }
            if !destroyed && requester.saw_incr && !requester.got.is_empty() {
                peer.destroy_window(requestor).unwrap();
                // The round trip proves the server applied the destruction and
                // queued its DestroyNotify before the engine is expected to act
                // on it. Whether the engine has read it is the real condition:
                // wait for its result, not for a number of loop passes.
                peer.sync().unwrap();
                destroyed = true;
            }
            assert!(
                Instant::now() < deadline,
                "the engine did not see the destroyed requestor within 30 s"
            );
            std::thread::yield_now();
        }
        let done = result.unwrap();
        assert!(!done.is_ok());
        let _ = done.id();
        match done {
            Done::Write(_, r) => {
                let e = r.unwrap_err();
                let kind = e
                    .downcast_ref::<io::Error>()
                    .map(io::Error::kind)
                    .expect("an io error");
                assert_eq!(kind, io::ErrorKind::BrokenPipe, "the requestor went away");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(engine.fds().is_empty());
        assert!(unread(raw_write), "the engine did not close its fd");
        drop(write_end);
    }

    /// A transfer adds to what others hear of its requestor's window on the
    /// same connection, and gives that back: a read, a write by INCR, and a
    /// write that never needed to hear of it.
    #[test]
    fn transfers_leave_what_others_hear_of_a_window() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let conn = xvfb.connect();
        let peer = xvfb.connect();
        let atoms = Atoms::intern(&conn).unwrap();
        let heard = Rc::<Heard>::default();
        let mut engine = Engine::new(atoms, heard.clone());
        let mask = |w: Window| {
            let c = conn.get_window_attributes(w).unwrap();
            c.reply().unwrap().your_event_mask
        };
        let (focus, property) = (EventMask::FOCUS_CHANGE, EventMask::PROPERTY_CHANGE);
        let own = window(&conn);
        heard.keep(&conn, own, focus).unwrap();
        let (_rd, wr) = pipe();
        let [selection, target] = [intern(&peer, "XWL_XSEL_TEST"), atoms.incr];
        // (an owner that never answers: the read goes on)
        peer.set_selection_owner(window(&peer), selection, CURRENT_TIME)
            .unwrap();
        peer.sync().unwrap();
        engine
            .start_read(&conn, selection, target, target, own, CURRENT_TIME, wr)
            .unwrap();
        assert_eq!(mask(own), focus | property, "a read");

        let requestor = window(&peer);
        peer.sync().unwrap();
        heard.keep(&conn, requestor, focus).unwrap();
        for large in [false, true] {
            let request = SelectionRequestEvent {
                response_type: 0,
                sequence: 0,
                time: CURRENT_TIME,
                owner: own,
                requestor,
                selection,
                target,
                property: target,
            };
            let (rd, wr) = pipe();
            engine.answer(&conn, &request, rd).unwrap();
            let start = Instant::now();
            if large {
                set_nonblocking(wr.as_raw_fd());
                let value = data(conn.maximum_request_bytes() + CHUNK, 1);
                let mut fed = 0;
                while engine.fds().len() == 1 {
                    feed(wr.as_raw_fd(), &value, &mut fed);
                    engine_step(&mut engine, &conn);
                    assert!(start.elapsed() < Duration::from_secs(30), "no INCR");
                }
                let transfer = property | EventMask::STRUCTURE_NOTIFY;
                assert_eq!(mask(requestor), focus | transfer, "by INCR");
                let late = Instant::now() + 2 * TIMEOUT;
                assert_eq!(engine.on_deadline(&conn, late).len(), 2);
            } else {
                drop(wr);
                while engine.fds().len() == 1 {
                    engine_step(&mut engine, &conn);
                    assert!(start.elapsed() < Duration::from_secs(30), "not sent");
                }
            }
            assert_eq!(mask(requestor), focus, "after it (large: {large})");
        }
        assert_eq!(mask(own), focus | property, "the reads' window");
    }

    #[test]
    fn a_silent_owner_times_a_read_out() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let engine_conn = xvfb.connect();
        let peer = xvfb.connect();
        let atoms = Atoms::intern(&engine_conn).unwrap();
        let selection = intern(&peer, "XWL_XSEL_TEST");
        let target = intern(&peer, "UTF8_STRING");
        let property = intern(&engine_conn, "_XWL_XSEL_TEST");
        let value = data(4 * CHUNK, 5);
        let mut owner = Owner::new(&peer, selection, value, atoms.incr);
        owner.force_incr = true;
        owner.answer_chunks = false;
        let requestor = window(&engine_conn);
        let (rd, wr) = pipe();
        let raw_read = rd.as_raw_fd();
        let now = Rc::new(std::cell::Cell::new(Instant::now()));
        let mut engine = Engine::new(atoms, Rc::default());
        let clock = now.clone();
        engine.clock = Box::new(move || clock.get());
        engine
            .start_read(
                &engine_conn,
                selection,
                target,
                property,
                requestor,
                CURRENT_TIME,
                wr,
            )
            .unwrap();
        let start = Instant::now();
        while owner.property == 0 {
            let _ = engine_step(&mut engine, &engine_conn);
            peer_step(&peer, &mut [&mut owner]);
            assert!(start.elapsed() < Duration::from_secs(30), "no request");
            std::thread::yield_now();
        }
        for _ in 0..3 {
            let _ = engine_step(&mut engine, &engine_conn);
            peer_step(&peer, &mut [&mut owner]);
        }
        assert!(engine.next_deadline().is_some());
        let deadline = now.get() + TIMEOUT + Duration::from_secs(1);
        let done = engine.on_deadline(&engine_conn, deadline);
        assert_eq!(done.len(), 1);
        assert!(!done[0].is_ok());
        let _ = done[0].id();
        match &done[0] {
            Done::Read(_, r) => assert!(r.is_err()),
            other => panic!("unexpected {other:?}"),
        }
        assert!(engine.fds().is_empty());
        assert!(hung_up(raw_read), "the engine did not close its fd");
    }

    #[test]
    fn two_reads_do_not_mix_their_bytes() {
        let Some(xvfb) = TestXvfb::start() else {
            return;
        };
        let engine_conn = xvfb.connect();
        let peer = xvfb.connect();
        let atoms = Atoms::intern(&engine_conn).unwrap();
        let target = intern(&peer, "UTF8_STRING");
        let property = intern(&engine_conn, "_XWL_XSEL_TEST");
        let sel_a = intern(&peer, "XWL_XSEL_A");
        let sel_b = intern(&peer, "XWL_XSEL_B");
        let a = data(3 * CHUNK + 17, 21);
        let b = data(2 * CHUNK + 5, 99);
        let mut owner_a = Owner::new(&peer, sel_a, a.clone(), atoms.incr);
        let mut owner_b = Owner::new(&peer, sel_b, b.clone(), atoms.incr);
        owner_a.force_incr = true;
        owner_b.force_incr = true;
        let req_a = window(&engine_conn);
        let req_b = window(&engine_conn);
        let (rd_a, wr_a) = pipe();
        let (rd_b, wr_b) = pipe();
        set_nonblocking(rd_a.as_raw_fd());
        set_nonblocking(rd_b.as_raw_fd());
        let mut engine = Engine::new(atoms, Rc::default());
        let id_a = engine
            .start_read(
                &engine_conn,
                sel_a,
                target,
                property,
                req_a,
                CURRENT_TIME,
                wr_a,
            )
            .unwrap();
        let id_b = engine
            .start_read(
                &engine_conn,
                sel_b,
                target,
                property,
                req_b,
                CURRENT_TIME,
                wr_b,
            )
            .unwrap();
        assert_ne!(id_a, id_b);
        let (mut got_a, mut got_b) = (Vec::new(), Vec::new());
        let (mut done_a, mut done_b) = (false, false);
        let start = Instant::now();
        while !done_a || !done_b {
            let done = engine_step(&mut engine, &engine_conn);
            peer_step(&peer, &mut [&mut owner_a, &mut owner_b]);
            read_avail(rd_a.as_raw_fd(), &mut got_a, usize::MAX);
            read_avail(rd_b.as_raw_fd(), &mut got_b, usize::MAX);
            for d in done {
                assert!(d.is_ok(), "transfer {:x} failed", d.id());
                match d {
                    Done::Read(id, r) => {
                        r.unwrap();
                        if id == id_a {
                            done_a = true;
                        } else {
                            assert_eq!(id, id_b);
                            done_b = true;
                        }
                    }
                    Done::Write(..) => panic!("unexpected write"),
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "reads took too long"
            );
            std::thread::yield_now();
        }
        read_avail(rd_a.as_raw_fd(), &mut got_a, usize::MAX);
        read_avail(rd_b.as_raw_fd(), &mut got_b, usize::MAX);
        assert_eq!(checksum(&got_a), checksum(&a));
        assert_eq!(checksum(&got_b), checksum(&b));
    }
}
