//! Whether another X server holds an X display number.
//!
//! An X server keeps others off its display with a lock file, `/tmp/.XN-lock`,
//! which names its process, and by the sockets it listens on. A stock engine
//! can't rely on its X server for this: `-displayfd`, which tells us when it
//! serves, also turns its lock off (the X server's os/utils.c sets `nolock`),
//! so with an explicit number it reads no lock and takes over the other's
//! socket file, unless that server has the abstract socket too. A server
//! without one (`-nolisten local`, or in another network namespace that shares
//! /tmp) would lose every new client to us. So we look before we start.

use std::ffi::OsStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::{fs, io};

/// Fails with `AddrInUse`, saying who holds it, when display `:n` is another X
/// server's: a running process is named in its lock file, or something answers
/// on its socket file or its abstract socket. What a crashed server left (a
/// lock naming no process, a socket file nobody listens on) holds nothing.
/// Changes nothing.
pub(crate) fn check_free(n: u32) -> io::Result<()> {
    check(
        Path::new(&format!("/tmp/.X{n}-lock")),
        Path::new(&format!("/tmp/.X11-unix/X{n}")),
        process_runs,
    )
}

/// [`check_free`] for the display with these two files, asking `runs` whether
/// a process exists.
fn check(lock: &Path, socket: &Path, runs: impl Fn(libc::pid_t) -> bool) -> io::Result<()> {
    let in_use = |why: String| Err(io::Error::new(io::ErrorKind::AddrInUse, why));
    match lock_owner(lock) {
        Ok(Some(pid)) if runs(pid) => {
            return in_use(format!(
                "another X server holds it: its lock file {} names process {pid}{}, which is running \
                 (if that is no X server, remove the file)",
                lock.display(),
                process_name(pid)
            ));
        }
        Ok(_) => {}
        // the X server stops here too (os/utils.c LockServer)
        Err(e) => {
            return in_use(format!("can't read its lock file {}: {e}", lock.display()));
        }
    }
    for (is_abstract, what) in [(false, "socket"), (true, "abstract socket")] {
        let name = socket.display();
        match answers(socket.as_os_str(), is_abstract) {
            Ok(false) => {}
            Ok(true) => {
                return in_use(format!(
                    "another X server holds it: it answers on the {what} {name}"
                ));
            }
            Err(e) => return in_use(format!("can't tell who has its {what} {name}: {e}")),
        }
    }
    Ok(())
}

/// The process the lock file names: none without a file, or with one that
/// names no process (the X server takes such a file for bogus and replaces
/// it).
fn lock_owner(lock: &Path) -> io::Result<Option<libc::pid_t>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    // as the X server opens it (no symlink), and never waiting on a FIFO
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(lock)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // "%10lu\n"
    let mut text = Vec::new();
    file.take(32).read_to_end(&mut text)?;
    Ok(String::from_utf8_lossy(&text)
        .trim()
        .parse()
        .ok()
        .filter(|pid| *pid > 0))
}

/// Whether process `pid` exists, whoever's it is. Never ourselves: we hold no
/// lock, so a file with our pid is an earlier process's (pids repeat when a
/// container starts again).
fn process_runs(pid: libc::pid_t) -> bool {
    if pid as u32 == std::process::id() {
        return false;
    }
    // SAFETY: signal 0 only checks for the process
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// " (Xvnc)", or nothing if the process's name can't be read.
fn process_name(pid: libc::pid_t) -> String {
    let name = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    // (a process names itself, with any bytes it likes)
    let name: String = name.trim().chars().filter(|c| !c.is_control()).collect();
    if name.is_empty() {
        name
    } else {
        format!(" ({name})")
    }
}

/// Whether anything listens on the unix socket `path` (the abstract socket of
/// that name with `is_abstract`). Doesn't wait: a server too busy (or stopped)
/// to take the connection is there all the same.
fn answers(path: &OsStr, is_abstract: bool) -> io::Result<bool> {
    // SAFETY: an all-zero sockaddr_un is a valid value
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let name = path.as_bytes();
    // (an abstract name follows a NUL and ends with the address; a path ends with a NUL)
    let at = usize::from(is_abstract);
    if at + name.len() >= addr.sun_path.len() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    for (to, from) in addr.sun_path[at..].iter_mut().zip(name) {
        *to = *from as libc::c_char;
    }
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + name.len();
    // SAFETY: a plain socket call; the descriptor it returns is ours alone
    let fd = unsafe {
        let fd = libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(fd)
    };
    // SAFETY: `addr` is a sockaddr_un with `len` valid bytes
    let r = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&raw const addr).cast(),
            len as libc::socklen_t,
        )
    };
    if r == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        // nobody listens on it; there is none
        Some(libc::ECONNREFUSED | libc::ENOENT) => Ok(false),
        // its queue of waiting clients is full
        Some(libc::EAGAIN) => Ok(true),
        _ => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener};
    use std::path::PathBuf;
    use std::process::Command;

    /// A display's two files, in a directory of the test's own.
    struct Files {
        dir: PathBuf,
        lock: PathBuf,
        socket: PathBuf,
    }

    impl Files {
        fn new(test: &str) -> Files {
            let dir = std::env::temp_dir().join(format!(
                "xwlbridge-test-xdisplay-{test}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir(&dir).unwrap();
            Files {
                lock: dir.join("lock"),
                socket: dir.join("socket"),
                dir,
            }
        }

        /// Why the display is in use, if it is.
        fn why(&self) -> Option<String> {
            let e = check(&self.lock, &self.socket, process_runs).err()?;
            assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
            Some(e.to_string())
        }

        /// The display is free once its listener is closed: at once, but for a
        /// process another test is starting, which holds a copy of every
        /// descriptor of ours from its fork to its exec.
        fn assert_becomes_free(&self) {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while let Some(why) = self.why() {
                assert!(std::time::Instant::now() < end, "still in use: {why}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_display_nobody_has_is_free() {
        assert_eq!(Files::new("free").why(), None);
    }

    #[test]
    fn a_lock_naming_a_running_process_holds_the_display() {
        let f = Files::new("lock");
        let mut server = Command::new("sleep").arg("60").spawn().unwrap();
        fs::write(&f.lock, format!("{:10}\n", server.id())).unwrap();
        let why = f.why();
        let pid = server.id();
        server.kill().unwrap();
        server.wait().unwrap();
        let why = why.expect("the display is the running process's");
        assert!(why.contains(&format!("process {pid} (")), "{why}");
        assert!(why.contains(f.lock.to_str().unwrap()), "{why}");
    }

    #[test]
    fn a_lock_a_crashed_server_left_holds_nothing() {
        let f = Files::new("stalelock");
        fs::write(&f.lock, "      4242\n").unwrap();
        // (what the pid is now is the test's to say: pids are reused)
        assert!(check(&f.lock, &f.socket, |_| false).is_ok());
        assert!(check(&f.lock, &f.socket, |pid| pid == 4242).is_err());
        // a file that names no process, and one with our own pid (an earlier
        // process's, before the container started again)
        for bogus in ["", "\n", "Xvnc\n", "         0\n", "        -1\n"] {
            fs::write(&f.lock, bogus).unwrap();
            assert_eq!(f.why(), None, "{bogus:?}");
        }
        fs::write(&f.lock, format!("{:10}\n", std::process::id())).unwrap();
        assert_eq!(f.why(), None);
    }

    #[test]
    fn a_lock_that_cant_be_read_holds_the_display() {
        let f = Files::new("symlock");
        std::os::unix::fs::symlink("elsewhere", &f.lock).unwrap();
        let why = f.why().expect("a symlink is no lock file we may trust");
        assert!(why.starts_with("can't read its lock file"), "{why}");
    }

    #[test]
    fn a_socket_file_that_answers_holds_the_display() {
        let f = Files::new("socket");
        let server = UnixListener::bind(&f.socket).unwrap();
        let why = f.why().expect("a server listens on it");
        assert!(why.contains("answers on the socket "), "{why}");
        // the file a killed server leaves
        drop(server);
        assert!(f.socket.exists());
        f.assert_becomes_free();
    }

    #[test]
    fn an_abstract_socket_that_answers_holds_the_display() {
        let f = Files::new("abstract");
        let addr = SocketAddr::from_abstract_name(f.socket.as_os_str().as_bytes()).unwrap();
        let server = UnixListener::bind_addr(&addr).unwrap();
        let why = f.why().expect("a server listens on it");
        assert!(why.contains("answers on the abstract socket "), "{why}");
        drop(server);
        f.assert_becomes_free();
    }

    /// A server that is stopped, or too busy to accept, has its display still,
    /// and must not keep us waiting.
    #[test]
    fn a_server_that_accepts_nobody_holds_the_display() {
        let f = Files::new("full");
        let server = UnixListener::bind(&f.socket).unwrap();
        // room for one waiting client (listen(2) again sets the new limit)
        assert_eq!(unsafe { libc::listen(server.as_raw_fd(), 0) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let (lock, socket) = (f.lock.clone(), f.socket.clone());
        std::thread::spawn(move || {
            for _ in 0..4 {
                let held = check(&lock, &socket, process_runs).is_err();
                let _ = tx.send(held);
            }
        });
        for i in 0..4 {
            let held = rx.recv_timeout(std::time::Duration::from_secs(10));
            assert_eq!(held, Ok(true), "look {i}");
        }
    }
}
