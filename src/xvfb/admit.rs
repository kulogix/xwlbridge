//! Our own user's X clients on a stock engine's display, from its first moment.
//!
//! The engine's X server requires a cookie, and it lets clients of our uid in
//! without it once it has been told so ([`requests`]). An X server listens
//! before it has initialised and works what waits on its sockets when it is
//! done, in the order it came. A client that connected in between was refused
//! ("Authorization required"), as the bridge connected only after `-displayfd`,
//! at the back of that queue. Between the two lie the server's initialisation
//! (tens of milliseconds, seconds on a busy host) and what the bridge did before
//! it connected.
//!
//! So the bridge knocks as soon as the server listens ([`Door::knock`]). It
//! sends all it has to say at once, without waiting for an answer: the cookie,
//! then the two ChangeHosts. The server accepts one client per listening socket
//! in each round and works a client's setup in two turns, the later clients'
//! turns first (dix/dispatch.c: Dispatch, SmartScheduleClient,
//! ProcInitialConnection). It listens on two sockets, the abstract one and the
//! file. With us at the head of both, our second turn, which has all our
//! requests, comes before that of anybody behind us.
//!
//! A turn also ends when the server's slice of 5 ms runs out in it, on a busy
//! host in the middle of our requests (the first setup makes it read the
//! authority file, too), and others come before the rest of them. So there are
//! [`EACH`] of us on each socket. By the order above three on both are six
//! second turns before any other client's; two would be two, as the server has
//! let the first others in by the time it comes to the second of ours.
//!
//! What remains is a client that connects between the server's listen(2) and
//! our knock, [`EVERY`] at most while we get to run. That could only be closed
//! by listening ourselves, connecting first and handing the server the sockets
//! (`-listenfd`, which Xwayland alone has, or systemd's socket activation, which
//! depends on how the server was built). An authority file can't do it: with
//! one that has no entry yet, Xvfb and Xvnc let in every local user, not ours
//! alone (os/auth.c, CheckAuthorization; os/access.c, EnableLocalAccess).
//!
//! Nothing is opened that was closed: the same two entries, our uid and root's,
//! go to the same server, and the cookie goes to no other. Before the server
//! has said that the display is its own, the kernel says who listens there
//! (SO_PEERCRED: the process that called listen(2)). If that is another process
//! (a script of the user's that runs the X server, `-xserver`), we knock there
//! no more, as each connection stays in the server's queue until it serves,
//! ahead of the user's clients. Such a server is told once it serves.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use x11rb::protocol::xproto::{ChangeHostsRequest, Family, GetInputFocusRequest, HostMode};
use x11rb::x11_utils::Serialize as _;

use super::{AnyError, MIT_MAGIC_COOKIE};

/// How long the X server may take to start.
const START: Duration = Duration::from_secs(15);

/// How often we look whether the starting X server listens.
const EVERY: Duration = Duration::from_micros(100);

/// How long we look for its second socket without a pause once we are on the
/// first: it makes the two one right after the other, and in a pause between
/// them a client could come first.
const BETWEEN: Duration = Duration::from_millis(5);

/// How many of us are on each of its sockets.
const EACH: usize = 3;

/// How long the X server may take to answer us once it serves.
const ANSWER: Duration = Duration::from_secs(5);

/// Our place in front of a starting X server's clients.
pub(super) struct Door {
    /// The X server's process.
    pid: u32,
    /// Its socket file, whose name its abstract socket has too.
    path: PathBuf,
    /// What we send.
    says: Vec<u8>,
    /// Our connections: on the abstract socket and the file.
    on: [Vec<UnixStream>; 2],
    /// Whether another process listens there: on each of the two.
    anothers: [bool; 2],
}

impl Door {
    /// For the X server with process id `pid`, about to listen as `path`; it
    /// requires `cookie`.
    pub fn new(pid: u32, path: &Path, cookie: &[u8; 16]) -> Door {
        Door {
            pid,
            path: path.to_owned(),
            says: requests(cookie),
            on: [Vec::new(), Vec::new()],
            anothers: [false; 2],
        }
    }

    /// Connects to each of the X server's sockets that we are not on yet, if it
    /// listens there, and says what we want. One where another process listens
    /// is connected to once and never again.
    pub fn knock(&mut self) {
        for (i, on) in self.on.iter_mut().enumerate() {
            while on.len() < EACH && !self.anothers[i] {
                let Some(mut s) = connect(&self.path, i == 0) else {
                    break;
                };
                if listener(&s) != Some(self.pid) {
                    self.anothers[i] = true;
                    break;
                }
                // (short enough for any socket buffer: this never waits)
                if s.write_all(&self.says).is_err() {
                    break;
                }
                on.push(s);
            }
        }
    }

    /// Waits until the X server serves, which it says on `displayfd` with its
    /// display number, and knocks as soon as it listens.
    pub fn wait(&mut self, displayfd: OwnedFd) -> io::Result<u32> {
        let end = Instant::now() + START;
        let mut on_one = None;
        loop {
            self.knock();
            let now = Instant::now();
            let left = end.saturating_duration_since(now);
            let mut sockets = self.on.iter().zip(self.anothers);
            let wait = if sockets.all(|(on, anothers)| on.len() == EACH || anothers) {
                left
            } else if self.on.iter().any(|on| !on.is_empty())
                && now < *on_one.get_or_insert(now) + BETWEEN
            {
                Duration::ZERO
            } else {
                left.min(EVERY)
            };
            if readable(&displayfd, wait) {
                return super::read_display(displayfd);
            }
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the X server didn't start",
                ));
            }
        }
    }

    /// Whether the X server, which serves now, has let our user in.
    pub fn let_in(self) -> bool {
        self.on.into_iter().flatten().any(|s| match answers(s) {
            Ok(()) => true,
            Err(e) => {
                crate::vlog!("xvfb: asked while the X server started: {e}");
                false
            }
        })
    }
}

/// Whether there is something to read on `fd` within `wait`.
fn readable(fd: &OwnedFd, wait: Duration) -> bool {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ts = libc::timespec {
        tv_sec: wait.as_secs() as libc::time_t,
        tv_nsec: wait.subsec_nanos() as libc::c_long,
    };
    // SAFETY: one pollfd, a timespec, and no signal mask
    unsafe { libc::ppoll(&mut pfd, 1, &ts, std::ptr::null()) > 0 }
}

/// A connection to the socket `path` (to the abstract one of that name with
/// `is_abstract`), if somebody listens there.
fn connect(path: &Path, is_abstract: bool) -> Option<UnixStream> {
    if is_abstract {
        let name = path.as_os_str().as_encoded_bytes();
        UnixStream::connect_addr(&SocketAddr::from_abstract_name(name).ok()?).ok()
    } else {
        UnixStream::connect(path).ok()
    }
}

/// The process that called listen(2) on the socket `stream` is connected to.
fn listener(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` is a ucred, and `len` says how large it is
    let r = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    (r == 0).then_some(u32::try_from(cred.pid).ok()?)
}

/// The access entries that let clients of our own uid in, and root's
/// (ServerInterpreted "localuser", what `xhost +si:localuser:NAME` adds: the
/// server checks the connecting process's uid).
pub(super) fn entries() -> Vec<String> {
    // SAFETY: getuid cannot fail
    let uid = unsafe { libc::getuid() };
    let mut uids = vec![uid];
    if uid != 0 {
        uids.push(0);
    }
    // a numeric uid ('#'), so no user database is needed
    let entry = |u| format!("localuser\0#{u}");
    uids.into_iter().map(entry).collect()
}

/// An X client's whole life in one go: the connection setup with `cookie`, a
/// ChangeHosts for each of [`entries`], and a request whose reply says that the
/// server has worked them.
fn requests(cookie: &[u8; 16]) -> Vec<u8> {
    let setup = x11rb::protocol::xproto::SetupRequest {
        byte_order: if cfg!(target_endian = "little") {
            b'l'
        } else {
            b'B'
        },
        protocol_major_version: 11,
        protocol_minor_version: 0,
        authorization_protocol_name: MIT_MAGIC_COOKIE.to_vec(),
        authorization_protocol_data: cookie.to_vec(),
    };
    let mut out = setup.serialize();
    for entry in entries() {
        let request = ChangeHostsRequest {
            mode: HostMode::INSERT,
            family: Family::SERVER_INTERPRETED,
            address: entry.as_bytes().into(),
        };
        for part in request.serialize().0 {
            out.extend_from_slice(&part);
        }
    }
    for part in GetInputFocusRequest.serialize().0 {
        out.extend_from_slice(&part);
    }
    out
}

/// Reads the X server's answers to [`requests`]; an error if it refused us or
/// one of them.
fn answers(mut stream: UnixStream) -> Result<(), AnyError> {
    stream.set_read_timeout(Some(ANSWER))?;
    let mut head = [0u8; 8];
    stream.read_exact(&mut head)?;
    let mut rest = vec![0u8; 4 * usize::from(u16::from_ne_bytes([head[6], head[7]]))];
    stream.read_exact(&mut rest)?;
    if head[0] != 1 {
        let why = &rest[..rest.len().min(head[1].into())];
        return Err(format!("refused: {}", String::from_utf8_lossy(why).trim()).into());
    }
    let mut refused = None;
    loop {
        let mut message = [0u8; 32];
        stream.read_exact(&mut message)?;
        match message[0] {
            0 => refused = Some(format!("X error {} on ChangeHosts", message[1])),
            1 => return refused.map_or(Ok(()), |e| Err(e.into())),
            // (an event: we asked for none)
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EngineType;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::net::UnixListener;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::SystemTime;

    /// A client without the cookie: whether it is let in. (It waits for the
    /// server's answer to its connection setup.)
    struct Stranger(UnixStream);

    impl Stranger {
        fn comes(path: &Path, is_abstract: bool) -> Stranger {
            let mut s = connect(path, is_abstract).expect("it listens");
            let mut setup = requests(&[0; 16])[..12].to_vec();
            // (no authorization name, no data)
            setup[6..10].fill(0);
            s.write_all(&setup).unwrap();
            Stranger(s)
        }

        fn let_in(mut self) -> bool {
            self.0
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut first = [0u8; 1];
            self.0.read_exact(&mut first).unwrap();
            first[0] == 1
        }
    }

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        // SAFETY: room for two descriptors, which are ours alone
        unsafe {
            assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC), 0);
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        }
    }

    /// An X server of `start`'s, started and not waited for.
    struct Starting {
        child: Child,
        displayfd: Option<OwnedFd>,
        path: PathBuf,
        _dir: super::super::PrivateDir,
        _host: Option<super::super::wlhost::Host>,
    }

    impl Drop for Starting {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Makes an authority file with a cookie in a directory.
    type MakeAuthority<'a> = dyn Fn(&Path, [u8; 16]) -> PathBuf + 'a;

    /// Starts `engine`'s X server with the product's command line on a free
    /// display (None where it is not installed), and knocks with the cookie, or
    /// with `other`, as soon as it listens. The server gets the authority file
    /// `authority` makes in a directory of the cookie, or the product's.
    fn starting(
        engine: EngineType,
        other: Option<[u8; 16]>,
        authority: Option<&MakeAuthority<'_>>,
    ) -> Option<(Starting, Door)> {
        let path = std::env::var_os("PATH");
        let program = match super::super::xserver::resolve(engine, None, path.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("skipped {engine:?}: {e}");
                return None;
            }
        };
        let dir = super::super::PrivateDir(
            super::super::mkdtemp(&std::env::temp_dir().join("xwlbridge-test-admit-XXXXXX"))
                .unwrap(),
        );
        let auth = super::super::Auth::create(&dir.0).unwrap();
        let _ = std::fs::create_dir_all("/tmp/.X11-unix");
        let (mut host, mut wayland) = (None, None);
        if engine == EngineType::Xwayland {
            let (h, sock) = super::super::wlhost::Host::start(640, 480).unwrap();
            (host, wayland) = (Some(h), Some(sock));
        }
        let (rd, wr) = pipe();
        // (far from the numbers the other tests' X servers find for themselves,
        // from 0 up: one of them would take it before ours has it)
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let first = 2000 + std::process::id() % 1000 * 50;
        let n = std::iter::repeat_with(|| first + NEXT.fetch_add(1, Ordering::Relaxed))
            .find(|n| crate::xdisplay::check_free(*n).is_ok())
            .unwrap();
        let rfb = dir.0.join("rfb.sock");
        let mut cmd = Command::new(program);
        cmd.args(super::super::server_args(
            engine,
            n,
            wr.as_raw_fd(),
            &authority.map_or(auth.file.clone(), |make| make(&dir.0, auth.cookie)),
            &rfb,
            (640, 480),
        ))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        let mut keep = vec![wr.as_raw_fd()];
        if let Some(sock) = &wayland {
            cmd.env("WAYLAND_SOCKET", sock.as_raw_fd().to_string())
                .env_remove("WAYLAND_DISPLAY");
            keep.push(sock.as_raw_fd());
        }
        // SAFETY: fcntl(2) is async-signal-safe
        unsafe {
            cmd.pre_exec(move || {
                for fd in &keep {
                    libc::fcntl(*fd, libc::F_SETFD, 0);
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        let path = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
        let mut door = Door::new(child.id(), &path, &other.unwrap_or(auth.cookie));
        let starting = Starting {
            child,
            displayfd: Some(rd),
            path,
            _dir: dir,
            _host: host,
        };
        let end = Instant::now() + Duration::from_secs(30);
        while door.on[1].is_empty() {
            assert!(Instant::now() < end, "{engine:?} does not listen");
            std::thread::sleep(EVERY);
            door.knock();
        }
        // (the abstract socket, where the server has one, was there before the file)
        door.knock();
        Some((starting, door))
    }

    /// A client of our user's without the cookie that connects while the X
    /// server initialises is let in, on whichever of the server's sockets, and
    /// so is one after it: the server works our requests before it reads the
    /// client's. (The bridge connected once the server served, behind them:
    /// they were refused.)
    #[test]
    fn a_client_that_comes_while_the_x_server_starts_is_let_in() {
        for engine in [EngineType::Xvfb, EngineType::Xvnc, EngineType::Xwayland] {
            let Some((mut x, mut door)) = starting(engine, None, None) else {
                continue;
            };
            let sockets: Vec<bool> = [true, false]
                .into_iter()
                .filter(|&a| connect(&x.path, a).is_some())
                .collect();
            for is_abstract in [true, false] {
                let ours = door.on[usize::from(!is_abstract)].len();
                let listens = sockets.contains(&is_abstract);
                assert_eq!(
                    ours,
                    if listens { EACH } else { 0 },
                    "{engine:?}: on every socket it has, abstract {is_abstract}"
                );
            }
            let clients: Vec<(bool, Stranger)> = (sockets.iter().chain(&sockets))
                .map(|&a| (a, Stranger::comes(&x.path, a)))
                .collect();
            door.wait(x.displayfd.take().unwrap()).expect("it serves");
            assert!(door.let_in(), "{engine:?} worked what we asked");
            for (is_abstract, client) in clients {
                assert!(client.let_in(), "{engine:?}, abstract {is_abstract}");
            }
            let late = Stranger::comes(&x.path, false);
            assert!(late.let_in(), "{engine:?}: later");
        }
    }

    /// The X server's slice runs out in the middle of our first two setups, as
    /// it can on a busy host: the clients behind us are let in all the same.
    /// (Made with an authority file that takes 20 ms to read, twice.)
    #[test]
    fn a_client_is_let_in_though_the_x_server_is_interrupted_in_our_requests() {
        for engine in [EngineType::Xvfb, EngineType::Xvnc, EngineType::Xwayland] {
            let reads = Arc::new(AtomicU32::new(0));
            let slow = |dir: &Path, cookie: [u8; 16]| {
                slow_authority(&dir.join("slow"), cookie, Arc::clone(&reads))
            };
            let Some((mut x, mut door)) = starting(engine, None, Some(&slow)) else {
                continue;
            };
            let sockets = [true, false].map(|a| !door.on[usize::from(!a)].is_empty());
            let clients: Vec<(bool, Stranger)> = [true, false, true, false]
                .into_iter()
                .filter(|&a| sockets[usize::from(!a)])
                .map(|a| (a, Stranger::comes(&x.path, a)))
                .collect();
            door.wait(x.displayfd.take().unwrap()).expect("it serves");
            for (is_abstract, client) in clients {
                assert!(client.let_in(), "{engine:?}, abstract {is_abstract}");
            }
            assert!(
                reads.load(Ordering::Relaxed) >= 2,
                "{engine:?}: interrupted"
            );
        }
    }

    /// The authority file `path` with `cookie`, as a FIFO: its first two reads
    /// take 20 ms each, and after the first the X server finds it changed and
    /// reads it again. `reads` counts them. The thread that serves it ends once
    /// the file is gone.
    fn slow_authority(path: &Path, cookie: [u8; 16], reads: Arc<AtomicU32>) -> PathBuf {
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a C string
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let changed = |f: &std::fs::File, n: u64| {
            f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000 + n))
                .unwrap();
        };
        let stamp = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path);
        changed(&stamp.unwrap(), 0);
        let path = path.to_owned();
        std::thread::spawn({
            let path = path.clone();
            move || {
                while path.exists() {
                    // (there is no writer's end until the server opens it)
                    let Ok(mut f) = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(&path)
                    else {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    };
                    std::thread::sleep(Duration::from_millis(20));
                    // (an error: it was still closing it after the last read)
                    if f.write_all(&super::super::xauth_entry(&cookie)).is_ok() {
                        reads.fetch_add(1, Ordering::Relaxed);
                        changed(&f, 1);
                    }
                }
            }
        });
        path
    }

    /// The bridge has said all it wants while the X server has not said yet that
    /// it serves: it waits for the two at once.
    #[test]
    fn the_bridge_is_there_before_the_x_server_says_that_it_serves() {
        let dir = super::super::PrivateDir(
            super::super::mkdtemp(&std::env::temp_dir().join("xwlbridge-test-admit-XXXXXX"))
                .unwrap(),
        );
        let path = dir.0.join("X0");
        let (rd, wr) = pipe();
        let mut door = Door::new(std::process::id(), &path, &[7; 16]);
        std::thread::scope(|s| {
            let served = s.spawn(|| door.wait(rd));
            let listener = UnixListener::bind(&path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let end = Instant::now() + Duration::from_secs(10);
            let mut first = loop {
                match listener.accept() {
                    Ok((first, _)) => break first,
                    Err(e) => assert!(Instant::now() < end, "nobody came: {e}"),
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            first
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut said = requests(&[0; 16]);
            first.read_exact(&mut said).unwrap();
            assert_eq!(said, requests(&[7; 16]));
            assert!(!served.is_finished(), "it still waits for the server");
            std::fs::File::from(wr).write_all(b"5\n").unwrap();
            assert_eq!(served.join().unwrap().unwrap(), 5);
        });
    }

    /// The server is closed to a client it was not told of: without us nobody
    /// gets in, and a wrong cookie changes nothing.
    #[test]
    fn nobody_is_let_in_with_another_cookie() {
        let Some((mut x, mut door)) = starting(EngineType::Xvfb, Some([7; 16]), None) else {
            return;
        };
        let client = Stranger::comes(&x.path, false);
        door.wait(x.displayfd.take().unwrap()).expect("it serves");
        assert!(!door.let_in());
        assert!(!client.let_in());
    }

    /// Another process than the one we started listens (a script given with
    /// `-xserver` that does not `exec` the X server) and accepts nobody until
    /// it serves: we knock once on each of its sockets and not again. (One more
    /// connection every 0.1 ms waited in its queue, ahead of the user's
    /// clients.) The display number still comes, and what we had to say is said
    /// later.
    #[test]
    fn nobody_knocks_again_where_another_process_listens() {
        let dir = super::super::PrivateDir(
            super::super::mkdtemp(&std::env::temp_dir().join("xwlbridge-test-admit-XXXXXX"))
                .unwrap(),
        );
        let path = dir.0.join("X0");
        let name = SocketAddr::from_abstract_name(path.as_os_str().as_encoded_bytes()).unwrap();
        let sockets = [
            UnixListener::bind_addr(&name).unwrap(),
            UnixListener::bind(&path).unwrap(),
        ];
        let (rd, wr) = pipe();
        let mut door = Door::new(std::process::id() + 1, &path, &[7; 16]);
        for _ in 0..3 {
            door.knock();
        }
        let display = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                std::fs::File::from(wr).write_all(b"5\n").unwrap();
            });
            door.wait(rd)
        });
        assert_eq!(display.unwrap(), 5);
        assert!(!door.let_in(), "to be asked once it serves");
        let waiting = sockets.map(|l| {
            l.set_nonblocking(true).unwrap();
            std::iter::from_fn(|| l.accept().ok()).count()
        });
        assert_eq!(
            waiting,
            [1, 1],
            "connections on the abstract socket, the file"
        );
    }

    /// Before the X server has the display somebody else may listen there: that
    /// process gets no cookie.
    #[test]
    fn the_cookie_goes_to_our_x_server_alone() {
        let dir = super::super::PrivateDir(
            super::super::mkdtemp(&std::env::temp_dir().join("xwlbridge-test-admit-XXXXXX"))
                .unwrap(),
        );
        let path = dir.0.join("X0");
        let file = UnixListener::bind(&path).unwrap();
        let name = SocketAddr::from_abstract_name(path.as_os_str().as_encoded_bytes()).unwrap();
        let hidden = UnixListener::bind_addr(&name).unwrap();
        let read = |l: &UnixListener, n: usize| {
            let mut got = vec![Vec::new(); n];
            for got in &mut got {
                l.accept().unwrap().0.read_to_end(got).unwrap();
            }
            got
        };
        // our X server would be another process than the one that listens
        let mut door = Door::new(std::process::id() + 1, &path, &[7; 16]);
        door.knock();
        assert!(door.on.iter().all(Vec::is_empty));
        for l in [&file, &hidden] {
            assert_eq!(read(l, 1), [Vec::new()]);
        }
        // and it would be this one here
        let mut door = Door::new(std::process::id(), &path, &[7; 16]);
        door.knock();
        assert!(door.on.iter().all(|on| on.len() == EACH));
        drop(door);
        for l in [&file, &hidden] {
            assert_eq!(read(l, EACH), vec![requests(&[7; 16]); EACH]);
        }
    }
}
