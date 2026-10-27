//! Waiting on a Wayland event queue whose connection another thread reads
//! too, without losing a wake-up.
//!
//! The reverse thread and the ping thread (`spawn_pinger`) read one
//! connection, each for a queue of its own. Whichever of them reads the
//! socket moves every message it finds to the queue it belongs to (and a
//! `wl_display.sync` answer straight to the roundtrip waiting for it).
//! wayland-client 0.31's `EventQueue::blocking_dispatch`, and `roundtrip`
//! which loops on it, first look at their queue and then poll the socket: when
//! the other thread reads this queue's messages in between, the socket is
//! empty and the poll waits for the compositor's next message, which may never
//! come. At start-up that was the reverse thread's second roundtrip: asleep in
//! poll with its answer already read by the ping thread and 28 events waiting
//! in its queue, so `-showwindows` never started (about 1 start in 100 to 200
//! on a busy machine). The same gap could leave a ping that the reverse
//! thread read unanswered, and the compositor then offers to force-quit the
//! bridge. libwayland closes the gap in `wl_display_prepare_read_queue`, which
//! refuses to prepare a read while the queue holds events; wayland-backend's
//! pure-Rust client (0.3.15) has no such check.
//!
//! The wake-up used here is the library's own: `EventQueue::poll_dispatch_pending`
//! dispatches what the queue holds and leaves a waker that, under the queue's
//! lock, any message put on the queue afterwards (by any thread) wakes. That
//! waker makes an eventfd readable, and every wait polls the eventfd beside
//! the socket. A roundtrip's answer wakes it too.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use wayland_client::backend::protocol::Message;
use wayland_client::backend::{Backend, ObjectData, ObjectId, WaylandError};
use wayland_client::protocol::wl_display;
use wayland_client::{Connection, DispatchError, EventQueue};

/// How long a roundtrip waits before it says that the compositor has not
/// answered (it goes on waiting).
pub(super) const SLOW_ROUNDTRIP: Duration = Duration::from_secs(10);

/// An eventfd, readable once it was raised.
struct Signal(OwnedFd);

impl Signal {
    fn raise(&self) {
        let one: u64 = 1;
        // (an eventfd only refuses a write when its counter would overflow)
        unsafe { libc::write(self.0.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }

    /// Back to unreadable (it is non-blocking: nothing to read is no wait).
    fn lower(&self) {
        let mut v: u64 = 0;
        unsafe { libc::read(self.0.as_raw_fd(), (&mut v as *mut u64).cast(), 8) };
    }
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.raise();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.raise();
    }
}

/// A `wl_display.sync` answer: noted, and the waiting thread woken (the
/// answer goes to whichever thread reads it, never through a queue).
struct Done {
    answered: AtomicBool,
    signal: Arc<Signal>,
}

impl ObjectData for Done {
    fn event(
        self: Arc<Self>,
        _: &Backend,
        _: Message<ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData>> {
        // after every message before it was put on its queue (the reading
        // thread takes them in order): whoever sees the answer sees them
        self.answered.store(true, Ordering::Release);
        self.signal.raise();
        None
    }

    fn destroyed(&self, _: ObjectId) {}
}

/// The wake-up of one event queue (one per queue, used by the thread that
/// dispatches it).
pub(super) struct QueueWake {
    signal: Arc<Signal>,
    waker: Waker,
}

impl QueueWake {
    pub(super) fn new() -> io::Result<QueueWake> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let signal = Arc::new(Signal(unsafe { OwnedFd::from_raw_fd(fd) }));
        Ok(QueueWake {
            waker: Waker::from(signal.clone()),
            signal,
        })
    }

    /// Readable once a message came for the queue after the last
    /// [`dispatch_pending`](Self::dispatch_pending), whoever read it: for
    /// the caller's own poll, beside the connection's fd.
    pub(super) fn fd(&self) -> RawFd {
        self.signal.0.as_raw_fd()
    }

    /// Dispatches every event waiting on `queue`, and arms the wake-up: from
    /// here on, a message any thread puts on the queue makes [`fd`](Self::fd)
    /// readable. What `EventQueue::dispatch_pending` does, plus the wake-up.
    pub(super) fn dispatch_pending<S>(
        &self,
        queue: &mut EventQueue<S>,
        state: &mut S,
    ) -> Result<(), DispatchError> {
        // lowered before the queue is looked at: a message queued from here
        // on is either dispatched now or wakes the next wait
        self.signal.lower();
        match queue.poll_dispatch_pending(&mut Context::from_waker(&self.waker), state) {
            Poll::Pending => Ok(()),
            Poll::Ready(Err(e)) => Err(e),
            Poll::Ready(Ok(never)) => match never {},
        }
    }

    /// After [`dispatch_pending`](Self::dispatch_pending) and a flush: waits
    /// until the compositor sent something (read here; what is for other
    /// queues goes to them), another thread queued a message for this queue,
    /// or `timeout` passed (`None`: no limit). `unsent` (the flush could not
    /// send everything) also wakes it once the socket takes more. Returns
    /// whether something came.
    pub(super) fn wait<S>(
        &self,
        queue: &EventQueue<S>,
        timeout: Option<Duration>,
        unsent: bool,
    ) -> Result<bool, WaylandError> {
        // (only the system backend refuses: its own queue needs dispatching)
        let Some(guard) = queue.prepare_read() else {
            return Ok(true);
        };
        let ms = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
        let mut fds = [
            libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN | if unsent { libc::POLLOUT } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: self.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let n = loop {
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) };
            if n >= 0 {
                break n;
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(WaylandError::Io(e));
            }
        };
        if fds[0].revents & !libc::POLLOUT != 0 {
            match guard.read() {
                Ok(_) => {}
                // another thread read it first
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        Ok(n > 0)
    }

    /// Dispatches `queue` until the connection fails (a thread's whole loop:
    /// the ping thread's).
    pub(super) fn serve<S>(&self, queue: &mut EventQueue<S>, state: &mut S) -> DispatchError {
        loop {
            if let Err(e) = self.dispatch_pending(queue, state) {
                return e;
            }
            let unsent = match flush(queue) {
                Ok(sent) => !sent,
                Err(e) => return e.into(),
            };
            if let Err(e) = self.wait(queue, None, unsent) {
                return e.into();
            }
        }
    }

    /// `EventQueue::roundtrip`: sends `wl_display.sync` and dispatches `queue`
    /// until the compositor answered it, every event the compositor sent
    /// before its answer included. When there is no answer after `slow`, that
    /// is logged once (the wait goes on).
    pub(super) fn roundtrip<S>(
        &self,
        conn: &Connection,
        queue: &mut EventQueue<S>,
        state: &mut S,
        slow: Duration,
    ) -> Result<(), DispatchError> {
        let done = Arc::new(Done {
            answered: AtomicBool::new(false),
            signal: self.signal.clone(),
        });
        conn.send_request(
            &conn.display(),
            wl_display::Request::Sync {},
            Some(done.clone()),
        )
        .map_err(|_| WaylandError::Io(io::ErrorKind::BrokenPipe.into()))?;
        let since = Instant::now();
        let mut said = false;
        loop {
            self.dispatch_pending(queue, state)?;
            if done.answered.load(Ordering::Acquire) {
                // the events before the answer were queued before it was
                // noted, maybe after the dispatch above
                return self.dispatch_pending(queue, state);
            }
            let unsent = !flush(queue)?;
            let left = (!said).then(|| slow.saturating_sub(since.elapsed()));
            let came = self.wait(queue, left, unsent)?;
            if !came && !said && since.elapsed() >= slow {
                crate::log!(
                    "-showwindows: the compositor has not answered in {} s; still waiting",
                    slow.as_secs()
                );
                said = true;
            }
        }
    }
}

/// Flushes the connection: whether everything went (false: the compositor is
/// slow to read, the rest stays buffered).
fn flush<S>(queue: &EventQueue<S>) -> Result<bool, WaylandError> {
    match queue.flush() {
        Ok(()) => Ok(true),
        Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    //! A compositor played by the test on a socket pair, so the test decides
    //! when each message reaches the client, and a gate: a `wl_display.sync`
    //! answer whose handler holds the thread that read it (and with it the
    //! connection's read) until the test opens it. That puts the other
    //! thread's read exactly into the gap between a queue's check and its
    //! poll, every time.

    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, Sender, channel};

    use wayland_client::protocol::{wl_callback, wl_registry};
    use wayland_client::{Dispatch, Proxy as _, QueueHandle, delegate_noop};
    use wayland_protocols::xdg::shell::client::xdg_wm_base;

    use super::*;

    /// Long enough for anything that is going to happen, under load.
    const LONG: Duration = Duration::from_secs(10);

    /// The test's end of the socket.
    struct Compositor {
        sock: UnixStream,
        buf: Vec<u8>,
    }

    impl Compositor {
        fn pair() -> (Connection, Compositor) {
            let (client, sock) = UnixStream::pair().unwrap();
            sock.set_read_timeout(Some(LONG)).unwrap();
            let conn = Connection::from_socket(client).unwrap();
            (
                conn,
                Compositor {
                    sock,
                    buf: Vec::new(),
                },
            )
        }

        /// Reads the client's requests until one to `object` with `opcode`,
        /// and returns its first argument (None: nothing such within LONG).
        fn expect(&mut self, object: u32, opcode: u16) -> Option<u32> {
            let until = Instant::now() + LONG;
            loop {
                while self.buf.len() >= 8 {
                    let word =
                        |i: usize| u32::from_ne_bytes(self.buf[i..i + 4].try_into().unwrap());
                    let (id, size_op) = (word(0), word(4));
                    let size = (size_op >> 16) as usize;
                    assert!(size >= 8, "a request of {size} bytes");
                    if self.buf.len() < size {
                        break;
                    }
                    let first = (size >= 12).then(|| word(8));
                    self.buf.drain(..size);
                    if id == object && (size_op & 0xffff) as u16 == opcode {
                        return first;
                    }
                }
                if Instant::now() >= until {
                    return None;
                }
                let mut b = [0u8; 4096];
                match self.sock.read(&mut b) {
                    Ok(0) => return None,
                    Ok(n) => self.buf.extend_from_slice(&b[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return None,
                    Err(e) => panic!("the test compositor's read: {e}"),
                }
            }
        }

        /// The new id of the client's next `wl_display.sync`.
        fn sync_request(&mut self) -> u32 {
            self.expect(1, 0).expect("a wl_display.sync")
        }

        /// Sends an event: `opcode` of `object`, with `args`.
        fn send(&mut self, object: u32, opcode: u16, args: &[u32]) {
            let size = 8 + 4 * args.len() as u32;
            let mut m = Vec::new();
            m.extend_from_slice(&object.to_ne_bytes());
            m.extend_from_slice(&(size << 16 | u32::from(opcode)).to_ne_bytes());
            for a in args {
                m.extend_from_slice(&a.to_ne_bytes());
            }
            self.sock.write_all(&m).unwrap();
        }

        /// `wl_callback.done` of callback `id`.
        fn done(&mut self, id: u32) {
            self.send(id, 0, &[0]);
        }

        /// Something to read, of no meaning to anyone (`wl_display.delete_id`
        /// of an id never used): it gets every waiting reader out of its poll.
        fn nudge(&mut self) {
            self.send(1, 1, &[0xfeff_fff0]);
        }
    }

    /// The gate: a sync answer whose handler signals `entered` and then holds
    /// the reading thread until `open` sends.
    struct Gate {
        entered: Mutex<Sender<()>>,
        open: Mutex<Receiver<()>>,
    }

    impl ObjectData for Gate {
        fn event(
            self: Arc<Self>,
            _: &Backend,
            _: Message<ObjectId, OwnedFd>,
        ) -> Option<Arc<dyn ObjectData>> {
            let _ = self.entered.lock().unwrap().send(());
            let _ = self.open.lock().unwrap().recv_timeout(LONG);
            None
        }

        fn destroyed(&self, _: ObjectId) {}
    }

    /// Closes the gate on the next sync it sends and flushes it; returns the
    /// callback's id, a receiver of "a thread holds the read in it" and the
    /// gate's opener.
    fn gate(conn: &Connection, comp: &mut Compositor) -> (u32, Receiver<()>, Sender<()>) {
        let (entered_tx, entered) = channel();
        let (open, open_rx) = channel();
        let g = Arc::new(Gate {
            entered: Mutex::new(entered_tx),
            open: Mutex::new(open_rx),
        });
        conn.send_request(&conn.display(), wl_display::Request::Sync {}, Some(g))
            .unwrap();
        conn.flush().unwrap();
        let id = comp.sync_request();
        (id, entered, open)
    }

    /// The other reader: a thread dispatching a queue of its own, as the
    /// ping thread does.
    struct Other;

    fn other_reader(conn: &Connection) {
        let mut queue = conn.new_event_queue::<Other>();
        std::thread::spawn(move || {
            let wake = QueueWake::new().unwrap();
            wake.serve(&mut queue, &mut Other);
        });
    }

    /// A queue's own events: what it was given.
    #[derive(Default)]
    struct Main {
        callbacks: u32,
    }

    impl Dispatch<wl_callback::WlCallback, ()> for Main {
        fn event(
            state: &mut Self,
            _: &wl_callback::WlCallback,
            _: wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            state.callbacks += 1;
        }
    }

    /// The reverse thread's start-up roundtrip, against another thread that
    /// reads the answer while the roundtrip is between its check and its
    /// poll (`ours` true: QueueWake's, false: wayland-client's own). Returns
    /// whether it ended within `within` on its own, and how many events of
    /// its queue it dispatched.
    fn roundtrip_with_the_answer_read_elsewhere(ours: bool, within: Duration) -> (bool, u32) {
        let (conn, mut comp) = Compositor::pair();
        other_reader(&conn);
        let (g, entered, open) = gate(&conn, &mut comp);
        // the other thread is the only one waiting to read: it reads the
        // gate's answer and holds the read in the gate
        comp.done(g);
        entered
            .recv_timeout(LONG)
            .expect("the other thread read the gate");
        let (fin_tx, fin) = channel();
        let c = conn.clone();
        let mut queue = conn.new_event_queue::<Main>();
        let qh = queue.handle();
        // an event of the main queue that comes before the answer
        conn.display().sync(&qh, ());
        std::thread::spawn(move || {
            let mut main = Main::default();
            let r = if ours {
                let wake = QueueWake::new().unwrap();
                wake.roundtrip(&c, &mut queue, &mut main, LONG)
            } else {
                queue.roundtrip(&mut main).map(|_| ())
            };
            let _ = fin_tx.send((r.is_ok(), main.callbacks));
        });
        let first = comp.sync_request();
        // the roundtrip's sync has gone: the roundtrip looked at its queue
        // and is on its way to the poll, which waits for the read the other
        // thread holds
        let sync = comp.sync_request();
        comp.done(first);
        comp.done(sync);
        // the other thread now reads both answers too, then lets go
        open.send(()).unwrap();
        if let Ok((ok, callbacks)) = fin.recv_timeout(within) {
            assert!(ok);
            return (true, callbacks);
        }
        // stuck: get it out (the socket becomes readable) to end the test
        comp.nudge();
        let (ok, callbacks) = fin
            .recv_timeout(LONG)
            .expect("out once the socket is readable");
        assert!(ok);
        (false, callbacks)
    }

    #[test]
    fn roundtrip_ends_when_another_thread_read_its_answer() {
        let (alone, callbacks) = roundtrip_with_the_answer_read_elsewhere(true, LONG);
        assert!(
            alone,
            "the roundtrip waited in poll for an answer another thread had read"
        );
        assert_eq!(callbacks, 1, "the event before the answer was dispatched");
    }

    /// The scenario above is the start-up hang: wayland-client's own
    /// roundtrip (0.31.14 on wayland-backend 0.3.15) sleeps through it until
    /// the compositor happens to send something else. If this fails after an
    /// update, the library closed the gap and QueueWake could go.
    #[test]
    fn library_roundtrip_loses_that_wake_up() {
        let (alone, callbacks) =
            roundtrip_with_the_answer_read_elsewhere(false, Duration::from_secs(1));
        assert!(
            !alone,
            "wayland-client's roundtrip no longer loses the wake-up (see this module's doc)"
        );
        assert_eq!(callbacks, 1);
    }

    /// The reverse thread's main loop: armed by `dispatch_pending`, its poll
    /// set (with `fd`) wakes when another thread reads one of its events,
    /// although the socket has nothing left to read.
    #[test]
    fn wait_wakes_for_an_event_another_thread_queued() {
        let (conn, mut comp) = Compositor::pair();
        let mut queue = conn.new_event_queue::<Main>();
        let qh = queue.handle();
        let mut main = Main::default();
        let wake = QueueWake::new().unwrap();
        wake.dispatch_pending(&mut queue, &mut main).unwrap();
        other_reader(&conn);
        conn.display().sync(&qh, ());
        conn.flush().unwrap();
        let id = comp.sync_request();
        comp.done(id);
        // read by the other thread, as nothing else waits to read
        let mut p = libc::pollfd {
            fd: wake.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut p, 1, LONG.as_millis() as i32) };
        assert_eq!(n, 1, "the other thread's read woke this queue");
        let t0 = Instant::now();
        assert!(wake.wait(&queue, Some(LONG), false).unwrap());
        assert!(t0.elapsed() < LONG, "the wait returned at once");
        wake.dispatch_pending(&mut queue, &mut main).unwrap();
        assert_eq!(main.callbacks, 1);
        // and lowered once dispatched: the next wait waits
        assert!(
            !wake
                .wait(&queue, Some(Duration::from_millis(50)), false)
                .unwrap()
        );
    }

    /// A roundtrip the compositor is slow to answer says so once, and still
    /// ends with the answer (15 times later than `slow`: room for a loaded
    /// machine).
    #[test]
    fn slow_roundtrip_is_logged_once() {
        let (conn, mut comp) = Compositor::pair();
        let mut queue = conn.new_event_queue::<Main>();
        let mut main = Main::default();
        let wake = QueueWake::new().unwrap();
        let answer = std::thread::spawn(move || {
            let id = comp.sync_request();
            std::thread::sleep(Duration::from_millis(1500));
            comp.done(id);
            comp
        });
        let (r, lines) = crate::logcap::capture(|| {
            wake.roundtrip(&conn, &mut queue, &mut main, Duration::from_millis(100))
        });
        r.unwrap();
        let _comp = answer.join().unwrap();
        let said = lines
            .iter()
            .filter(|(_, l)| l.contains("the compositor has not answered in"))
            .count();
        assert_eq!(said, 1, "{lines:?}");
    }

    /// The ping thread (`serve_pings`) answers a ping that the reverse
    /// thread read while the ping thread was between its check and its poll:
    /// without the wake-up the ping stays in its queue, unanswered, and the
    /// compositor offers to force-quit the bridge.
    #[test]
    fn ping_read_by_the_reverse_thread_is_answered() {
        struct Reader;
        delegate_noop!(Reader: ignore wl_registry::WlRegistry);
        let (conn, mut comp) = Compositor::pair();
        // the reverse thread's read, held in the gate
        let (g, entered, open) = gate(&conn, &mut comp);
        let c = conn.clone();
        std::thread::spawn(move || {
            let mut queue = c.new_event_queue::<Reader>();
            if let Some(guard) = queue.prepare_read() {
                let mut p = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe { libc::poll(&mut p, 1, LONG.as_millis() as i32) };
                let _ = guard.read();
            }
            let _ = queue.dispatch_pending(&mut Reader);
        });
        comp.done(g);
        entered
            .recv_timeout(LONG)
            .expect("the reverse thread read the gate");
        let pings = conn.new_event_queue::<super::super::Pinger>();
        let registry_queue = conn.new_event_queue::<Reader>();
        let registry = conn.display().get_registry(&registry_queue.handle(), ());
        let wm_base: xdg_wm_base::XdgWmBase = registry.bind(1, 1, &pings.handle(), ());
        super::super::serve_pings(pings).unwrap();
        // not flushed here: the ping thread's own flush sends the bind, after
        // it looked at its queue, on its way to its poll (which waits for the
        // read the reverse thread holds)
        assert_eq!(
            comp.expect(registry.id().protocol_id(), 0),
            Some(1),
            "the bind went"
        );
        let wm = wm_base.id().protocol_id();
        comp.send(wm, 0, &[7]);
        open.send(()).unwrap();
        assert_eq!(comp.expect(wm, 3), Some(7), "the ping thread answered");
    }
}
