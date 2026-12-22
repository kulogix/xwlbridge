//! Fake X11 server that implements enough for RealVNC's vncagent-x11 (and most
//! other VNC server implementations) to work on wayland with screen capture,
//! virtual input, and clipboard synchronization.

/// Logging verbosity: 0 = quiet (warnings only), 1 = normal, 2 = verbose. Set
/// once at startup from `-quiet`/`-verbose`.
pub(crate) static LOG_LEVEL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);

/// Emits one `xwlbridge:`-prefixed line to stderr if the current level is at least
/// `$min`. Same args as `format!`.
#[cfg(not(test))]
macro_rules! logat {
    ($min:expr, $($arg:tt)*) => {
        if $crate::LOG_LEVEL.load(::std::sync::atomic::Ordering::Relaxed) >= $min {
            eprintln!("xwlbridge: {}", format_args!($($arg)*));
        }
    };
}
/// Test builds: as above, and a test thread that asked for its lines
/// (`logcap::capture`) also gets each one with its `$min`, whatever the level.
#[cfg(test)]
macro_rules! logat {
    ($min:expr, $($arg:tt)*) => {{
        let min: u8 = $min;
        let shown = $crate::LOG_LEVEL.load(::std::sync::atomic::Ordering::Relaxed) >= min;
        if shown || $crate::logcap::capturing() {
            let line = format!($($arg)*);
            $crate::logcap::keep(min, &line);
            if shown {
                eprintln!("xwlbridge: {line}");
            }
        }
    }};
}
/// Informational log (shown unless `-quiet`).
macro_rules! log { ($($arg:tt)*) => { $crate::logat!(1, $($arg)*) }; }
/// Warning/error log (always shown).
macro_rules! warning {
    ($($arg:tt)*) => { eprintln!("xwlbridge: {}", format_args!($($arg)*)) };
}
/// Unimplemented (and not explicitly stubbed) request/feature, shown unless
/// `-quiet` like [`log!`]. Each call site logs a case once per client (or once),
/// so that a client cannot grow the log at its request rate.
macro_rules! fixme {
    ($($arg:tt)*) => { $crate::logat!(1, "fixme: {}", format_args!($($arg)*)) };
}
/// Verbose log (shown only with `-verbose`).
macro_rules! vlog { ($($arg:tt)*) => { $crate::logat!(2, $($arg)*) }; }

/// Whether `-cliptrace` was given. A global like [`LOG_LEVEL`] rather than a
/// config lookup because the clipboard bridge spans the X connection threads,
/// the event sink and the Wayland thread, and the latter two hold no config.
pub(crate) static CLIP_TRACE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// One step of the clipboard/selection state machine (shown only with
/// `-cliptrace`). Enough of these to follow a copy end to end: who took a
/// selection, what we asked its owner for, what came back, and what we told
/// the compositor and the other X clients.
macro_rules! cliplog {
    ($($arg:tt)*) => {
        if $crate::CLIP_TRACE.load(::std::sync::atomic::Ordering::Relaxed) {
            eprintln!("xwlbridge: clip: {}", format_args!($($arg)*));
        }
    };
}
pub(crate) use {cliplog, fixme, log, logat, vlog, warning};

#[macro_use]
mod util;
mod bridge;
mod childenv;
mod config;
#[cfg(test)]
mod logcap;
mod uidisplay;
mod xdisplay;
#[cfg(feature = "xvfb")]
mod xvfb;

use std::ffi::CString;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};
use std::{fs, io, process, ptr, thread};

use crate::bridge::Server;
use crate::bridge::input::Input;
use crate::bridge::x11::conn::Connection;
use crate::config::Config;

/// The wrapped child, for forwarding signals: 0 before it is spawned, `SPAWNING`
/// while the spawn is in progress, its pid after, `CLOSED` once it has been
/// reaped or will never be spawned (we are exiting). One word, so a signal
/// handler never sees a torn state (with the pid and a spawning flag as two
/// atomics, a handler that read pid 0 just before the spawn finished would
/// then read "not spawning" and exit under a live child).
static CHILD: AtomicI32 = AtomicI32::new(0);
const SPAWNING: i32 = -1;
const CLOSED: i32 = -2;
static PENDING_SIG: AtomicI32 = AtomicI32::new(0); // a signal that arrived while spawning, to forward
static SOCKET_PATH: AtomicPtr<libc::c_char> = AtomicPtr::new(ptr::null_mut()); // leaked C string, to unlink on termination, null until display is bound
/// A stock X server's private files for [`handle_term`] to remove if a stop
/// comes while we are still starting (the X server then dies with us, by its
/// parent-death signal, and can't): its authority file and RFB socket, and
/// the private directory holding them. Leaked C strings, null if none.
#[cfg_attr(not(feature = "xvfb"), allow(dead_code))]
static ENGINE_FILES: [AtomicPtr<libc::c_char>; 2] = [
    AtomicPtr::new(ptr::null_mut()),
    AtomicPtr::new(ptr::null_mut()),
];
#[cfg_attr(not(feature = "xvfb"), allow(dead_code))]
static ENGINE_DIR: AtomicPtr<libc::c_char> = AtomicPtr::new(ptr::null_mut());
/// Non-zero once [`shutdown`] runs: the status to exit with instead of the
/// wrapped command's (the first cause wins).
static SHUTDOWN: AtomicI32 = AtomicI32::new(0);
/// The first terminating signal we were sent (a stop someone asked for:
/// `systemctl stop`, Ctrl+C), 0 if none. A stop ends with status 0 (see
/// [`exit_status`]), however the parts we stop for it go down.
static STOP_SIG: AtomicI32 = AtomicI32::new(0);
/// With `-nowrap`: the write end of the pipe main waits on for a stop, -1
/// until main waits there.
static NOWRAP_PIPE: AtomicI32 = AtomicI32::new(-1);

/// Exit status when the stock X server engine is gone for good (it died, or
/// its agent keeps failing): EX_UNAVAILABLE, for a service manager to restart
/// us (and the wrapped command, which we stop first).
#[cfg(feature = "xvfb")]
pub(crate) const EXIT_ENGINE_LOST: i32 = 69;
/// Exit status when the desktop backend failed (its thread panicked):
/// EX_SOFTWARE, for a service manager to restart us.
#[cfg(feature = "gnome")]
pub(crate) const EXIT_BACKEND_FAILED: i32 = 70;
/// Exit status when the desktop is gone for good under us (GNOME: the session
/// bus closed our connection and nobody asked us to stop): EX_UNAVAILABLE, as
/// for a lost engine.
#[cfg(feature = "gnome")]
pub(crate) const EXIT_DESKTOP_LOST: i32 = 69;
/// How long the wrapped command gets to exit on [`shutdown`]'s SIGTERM.
#[cfg_attr(not(any(feature = "gnome", feature = "xvfb")), allow(dead_code))]
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Sends `sig` to the wrapped child, or parks it for main to send while the
/// child is being spawned (any thread can take a signal, so no mask closes
/// that window). Returns false if there is no child to send it to.
/// Async-signal-safe (does not allocate).
fn forward_to_child(sig: libc::c_int) -> bool {
    let child = CHILD.load(Ordering::SeqCst);
    if child > 0 {
        // SAFETY: does not allocate
        unsafe { libc::kill(child, sig) };
        return true;
    }
    if child == SPAWNING {
        PENDING_SIG.store(sig, Ordering::SeqCst);
        // The spawn may have finished between the load and the store, with
        // main having already swapped the (then empty) pending signal out; it
        // won't look again. So whoever swaps a non-zero signal out delivers
        // it, and exactly one of us does.
        let child = CHILD.load(Ordering::SeqCst);
        if child > 0 {
            let sig = PENDING_SIG.swap(0, Ordering::SeqCst);
            if sig != 0 {
                // SAFETY: does not allocate
                unsafe { libc::kill(child, sig) };
            }
        }
        return true;
    }
    false
}

/// Async-signal-safe (does not allocate) terminating-signal handler: a stop
/// was asked for. If the child exists, forward the signal to it and return:
/// the main thread is blocked in `child.wait()`, which then returns and runs
/// the normal cleanup (i.e. we wait for the child to exit before exiting
/// ourselves). While the child is being spawned the signal is parked for main
/// to forward once it has the pid. With `-nowrap`, main is woken to clean up
/// (stop the stock X server, remove the socket). If main has already reaped
/// the command (or [`shutdown`] is exiting), it is on its way out and will
/// exit as for a stop. Only while still starting up (nothing to wait for) do
/// we clean up and exit here directly.
extern "C" fn handle_term(sig: libc::c_int) {
    let _ = STOP_SIG.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    if forward_to_child(sig) {
        return;
    }
    let pipe = NOWRAP_PIPE.load(Ordering::SeqCst);
    if pipe >= 0 {
        let byte = sig as u8;
        // SAFETY: does not allocate; a full pipe already holds a wake-up
        unsafe { libc::write(pipe, (&byte as *const u8).cast(), 1) };
        return;
    }
    if CHILD.load(Ordering::SeqCst) == CLOSED {
        return;
    }
    let path = SOCKET_PATH.load(Ordering::Acquire);
    if !path.is_null() {
        // SAFETY: does not allocate, path is a leaked C string
        unsafe { libc::unlink(path) };
    }
    // a stop before anything ran (a stock X server we started dies with us:
    // its parent-death signal; its files are ours to remove)
    for file in &ENGINE_FILES {
        let path = file.load(Ordering::Acquire);
        if !path.is_null() {
            // SAFETY: as above
            unsafe { libc::unlink(path) };
        }
    }
    let path = ENGINE_DIR.load(Ordering::Acquire);
    if !path.is_null() {
        // SAFETY: as above
        unsafe { libc::rmdir(path) };
    }
    #[cfg(feature = "xvfb")]
    xvfb::ime::withdraw();
    #[cfg(feature = "xvfb")]
    xvfb::sessiond::withdraw();
    childenv::withdraw();
    // SAFETY: does not allocate
    unsafe { libc::_exit(0) };
}

/// Registers a stock X server's private files (its authority file and RFB
/// socket) and the private directory they are in for removal when a stop
/// cuts our startup short.
#[cfg(feature = "xvfb")]
pub(crate) fn engine_files(files: &[&std::path::Path], dir: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt;
    let leak = |p: &std::path::Path| {
        CString::new(p.as_os_str().as_bytes()).map_or(ptr::null_mut(), CString::into_raw)
    };
    for (slot, file) in ENGINE_FILES.iter().zip(files) {
        slot.store(leak(file), Ordering::Release);
    }
    ENGINE_DIR.store(leak(dir), Ordering::Release);
}

/// Whether a stop was asked for (we got SIGTERM, SIGINT or SIGHUP). Parts
/// going down meanwhile (a stock X server a service manager signalled along
/// with us, say) are then expected, not a failure.
pub(crate) fn stop_requested() -> bool {
    STOP_SIG.load(Ordering::SeqCst) != 0
}

/// The signals that ask us to stop (see [`install_cleanup`]).
fn is_stop_signal(sig: i32) -> bool {
    matches!(sig, libc::SIGINT | libc::SIGTERM | libc::SIGHUP)
}

/// The status to exit with, once the wrapped command has ended (`None`:
/// there was none, `-nowrap`). What a service manager acts on, so:
/// - a stop someone asked for exits 0 when the command ended because of it
///   (it exited 0, or died of / exited 128 + one of the stop signals); a
///   command that reports a failure of its own on the way still exits with it;
/// - otherwise, if a part we need died ([`shutdown`]), its status;
/// - otherwise the command's own status, 128 + n if it was killed by signal n.
fn exit_status(status: Option<&io::Result<std::process::ExitStatus>>) -> i32 {
    decide_exit(stop_requested(), SHUTDOWN.load(Ordering::SeqCst), status)
}

/// [`exit_status`] given whether a stop was asked for and [`shutdown`]'s
/// status (0: none).
fn decide_exit(
    stopped: bool,
    forced: i32,
    status: Option<&io::Result<std::process::ExitStatus>>,
) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    if !stopped && forced != 0 {
        return forced;
    }
    match status {
        None => 0,
        Some(Err(_)) => 1,
        Some(Ok(s)) => match (s.code(), s.signal()) {
            (Some(0), _) => 0,
            (Some(c), _) if stopped && is_stop_signal(c - 128) => 0,
            (Some(c), _) => c,
            (None, Some(sig)) if stopped && is_stop_signal(sig) => 0,
            (None, Some(sig)) => 128 + sig,
            (None, None) => 1,
        },
    }
}

/// Ends the process with status `code` because it can no longer do its job
/// (the stock X server is gone, the desktop backend failed), from any thread.
/// The wrapped command is stopped first, as a terminating signal would stop
/// it — a RealVNC server, for one, outlives its X server and would keep
/// restarting against a dead display, and a service manager would never see
/// a failure — and killed if it hasn't exited within [`SHUTDOWN_GRACE`]; main
/// then stops the stock X server and exits with `code`. Without a command
/// (`-nowrap`, or not started yet) we do that here at once. The first cause
/// wins; a stop that was asked for wins over all (see [`exit_status`]).
#[cfg_attr(not(any(feature = "gnome", feature = "xvfb")), allow(dead_code))]
pub(crate) fn shutdown(code: i32) -> ! {
    let _ = SHUTDOWN.compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst);
    loop {
        if forward_to_child(libc::SIGTERM) {
            break;
        }
        match CHILD.compare_exchange(0, CLOSED, Ordering::SeqCst, Ordering::SeqCst) {
            // there is no child, and now there never will be: we exit
            Ok(_) => {
                let path = SOCKET_PATH.load(Ordering::Acquire);
                if !path.is_null() {
                    unsafe { libc::unlink(path) };
                }
                #[cfg(feature = "xvfb")]
                xvfb::ime::withdraw();
                #[cfg(feature = "xvfb")]
                xvfb::sessiond::withdraw();
                childenv::withdraw();
                #[cfg(feature = "xvfb")]
                xvfb::stop();
                process::exit(exit_status(None));
            }
            // main has reaped it (or is exiting for a stop) and exits itself
            Err(CLOSED) => loop {
                thread::park();
            },
            // it was being spawned or has just been: forward to it
            Err(_) => {}
        }
    }
    thread::sleep(SHUTDOWN_GRACE);
    let child = CHILD.load(Ordering::SeqCst);
    if child > 0 {
        crate::warning!(
            "the command didn't exit within {}s; killing it",
            SHUTDOWN_GRACE.as_secs()
        );
        unsafe { libc::kill(child, libc::SIGKILL) };
    }
    loop {
        thread::park();
    }
}

/// With `-nowrap`: blocks until a stop is asked for (see [`handle_term`]).
fn wait_for_stop() {
    let mut fds = [0; 2];
    // SAFETY: fds has room for two
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        // can't happen in practice; a stop then exits from the handler
        crate::warning!("can't make a pipe: {}", io::Error::last_os_error());
        loop {
            thread::park();
        }
    }
    let (rd, wr) = (fds[0], fds[1]);
    // the read end blocks; the handler's write must never block
    unsafe { libc::fcntl(rd, libc::F_SETFL, 0) };
    NOWRAP_PIPE.store(wr, Ordering::SeqCst);
    // (a stop that came before the pipe was there: the handler saw no pipe;
    // it may then also exit at once, with the same status)
    while !stop_requested() {
        let mut byte = 0u8;
        // SAFETY: one byte into a local
        let n = unsafe { libc::read(rd, (&mut byte as *mut u8).cast(), 1) };
        if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            crate::warning!("waiting for a signal: {}", io::Error::last_os_error());
            loop {
                thread::park();
            }
        }
    }
}

/// Removes our X display's socket file, for an exit that skips main's cleanup
/// (a backend giving up before the wrapped command starts).
#[allow(dead_code)] // only the gnome backend exits that way
pub(crate) fn remove_display_socket() {
    let path = SOCKET_PATH.load(Ordering::Acquire);
    if !path.is_null() {
        // SAFETY: path is a leaked C string
        unsafe { libc::unlink(path) };
    }
}

/// Registers our X display's filesystem socket for removal on a terminating
/// signal (empty: none to remove).
fn install_cleanup(socket_path: &str) {
    if !socket_path.is_empty() {
        let leaked = CString::new(socket_path)
            .expect("socket path has no NUL")
            .into_raw();
        SOCKET_PATH.store(leaked, Ordering::Release);
    }
}

/// Installs the terminating-signal handler: first thing, so that a stop that
/// comes while we are still starting (resolving the X server program reads
/// it, which takes a moment) is a stop, exiting 0, not death by the signal.
fn install_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        // This only affects us since the child will reset signal dispositions
        // on exec.
        sa.sa_sigaction = handle_term as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaction(sig, &sa, ptr::null_mut());
        }
    }
}

fn main() {
    // `xwlbridge run [...] CMD`: a tool on a running bridge's display (a program
    // that is itself called "run" is wrapped with `xwlbridge -- run`)
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == "run") {
        childenv::run_main(args.collect());
    }
    // -showwindows mirrors the session's IBus address file to the engine
    // display's; remember the name before any child's environment is pinned.
    #[cfg(feature = "xvfb")]
    let wayland_display = std::env::var_os("WAYLAND_DISPLAY");
    let mut config = Config::parse();
    install_signal_handlers();
    LOG_LEVEL.store(
        if config.quiet {
            0
        } else if config.verbose {
            2
        } else {
            1
        },
        Ordering::Relaxed,
    );
    CLIP_TRACE.store(config.cliptrace, Ordering::Relaxed);
    // `xwlbridge-ctl doctor` asks the same selection code for its clipboard
    // line: print it and stop before anything starts. The query may start
    // GNOME's on-demand Xwayland, as a run does (the relay's reachability
    // probe).
    if config.clipboardpath {
        let path = clipboard_path_from_env(&config);
        let backend = bridge::backend::runtime_backend(&config);
        #[cfg(feature = "xvfb")]
        let reachable = xvfb::xrelay::reachable;
        #[cfg(not(feature = "xvfb"))]
        let reachable = |_: &uidisplay::UiDisplay| true;
        println!(
            "{}",
            clipboard_doctor_line(&config, &path, backend, reachable)
        );
        process::exit(0);
    }
    if config.showwindows {
        crate::log!(
            "-showwindows: HiDPI scaling is {} (S = the largest monitor scale, rounded up)",
            if config.hidpi() {
                "on"
            } else {
                "off (-nohidpi / hidpi=off)"
            }
        );
    }
    // Take the command out before `config` moves into the Server (which doesn't
    // need it). Without `-nowrap` a command is required.
    let command = std::mem::take(&mut config.command);
    if command.is_empty() && !config.nowrap {
        crate::warning!("no command given (use -nowrap to run without one); try -help");
        process::exit(2);
    }
    // -uidisplay (by default on for RealVNC in a desktop session): resolved
    // now, so a bad one stops us before anything starts
    let realvnc = command.first().is_some_and(|p| uidisplay::is_realvnc(p));
    let ui_choice = uidisplay::choose(config.uidisplay.as_deref(), realvnc).unwrap_or_else(|e| {
        crate::warning!("{e}");
        process::exit(2);
    });

    let xwayland_clip = xwayland_clipboard(&config);

    bridge::profile::start(config.profile);

    // With -engine xvfb/xvnc a stock X server is the X server (started once the
    // backend knows the screen size); otherwise we are.
    let xvfb_engine = config.engine != config::EngineType::Builtin;
    #[cfg(not(feature = "xvfb"))]
    if xvfb_engine {
        crate::warning!(
            "-engine xvfb/xvnc/xwayland needs xwlbridge built with the \"xvfb\" feature"
        );
        process::exit(2);
    }
    if config.xserver.is_some() && !xvfb_engine {
        crate::warning!("-xserver is for -engine xvfb, xvnc or xwayland");
        process::exit(2);
    }
    // the stock engines' display options do nothing on the built-in engine
    for (set, flag) in [
        (config.showwindows, "-showwindows"),
        (config.showscreen, "-showscreen"),
        (config.nodecorations, "-nodecorations"),
        (
            !config.desktopfiles && config.showwindows,
            "-nodesktopfiles",
        ),
        (config.a11ybus, "-a11ybus"),
        (config.reverseinput, "-reverseinput"),
    ] {
        if set && !xvfb_engine {
            crate::warning!(
                "{flag} is for -engine xvfb, xvnc or xwayland; ignored with the built-in engine"
            );
        }
    }
    if config.windowbuttons.is_some() && !xvfb_engine {
        crate::warning!(
            "-windowbuttons is for -showwindows with -engine xvfb, xvnc or xwayland; ignored with the built-in engine"
        );
    }
    // which X server program: resolved now, so a missing (or refused) one stops
    // us before anything starts
    #[cfg(feature = "xvfb")]
    let xserver = xvfb_engine.then(|| {
        let path = std::env::var_os("PATH");
        xvfb::resolve_server(
            config.engine,
            config.xserver.as_deref().map(std::ffi::OsStr::new),
            path.as_deref(),
        )
        .unwrap_or_else(|e| {
            crate::warning!("{e}");
            process::exit(1);
        })
    });
    #[cfg_attr(not(feature = "xvfb"), allow(unused_mut))]
    let (mut display, listeners) = if xvfb_engine {
        // a number asked for must be free: with -displayfd the X server takes
        // no notice of another one's lock (see xdisplay.rs). This refuses it
        // before anything starts; xvfb::start looks again, after the backend
        // has waited for the desktop
        if let Some(n) = config.display
            && let Err(e) = xdisplay::check_free(n)
        {
            crate::warning!("display :{n} is unavailable: {e}");
            process::exit(1);
        }
        (0, Vec::new())
    } else {
        match bind_display(config.display) {
            Ok(v) => v,
            Err(e) => {
                crate::warning!("failed to bind an X display: {e}");
                process::exit(1);
            }
        }
    };
    #[cfg_attr(not(feature = "xvfb"), allow(unused_mut))]
    let mut socket_path = format!("/tmp/.X11-unix/X{display}");
    // Clean up the filesystem socket on a terminating signal too, not just on the
    // normal child-exit path below.
    // (A stock engine owns its own socket; ours is a placeholder then, which
    // must never be unlinked — it could be a real X server's.)
    install_cleanup(if xvfb_engine { "" } else { &socket_path });

    let geom = config.geometry.unwrap_or_default();
    let displayfd = config.displayfd;
    let nowrap = config.nowrap;
    let dynres = config.dynres;
    if config.dynreskeep && !dynres {
        crate::warning!("-dynreskeep does nothing without -dynres");
    }
    let input = Arc::new(Input::new(geom.width, geom.height, config.input_policy()));
    if !xvfb_engine {
        // the stock engines' agent keeps their X server's lingering keys
        input.spawn_linger();
    }
    let server = Arc::new(Server::new(config, input, xwayland_clip));

    bridge::backend::spawn(server.clone());

    // what the wrapped command needs to reach a stock engine (nothing while
    // our own user's clients are let in by uid)
    #[cfg(feature = "xvfb")]
    let mut engine_xauthority = None;
    #[cfg(feature = "xvfb")]
    let mut engine_a11y_bus = None;
    #[cfg(feature = "xvfb")]
    if let Some(program) = &xserver {
        match xvfb::start(&server, program) {
            Ok(engine) => {
                display = engine.display;
                // Xvfb owns (and cleans up) its socket; ours is not in use
                socket_path = String::new();
                engine_xauthority = engine.xauthority;
                engine_a11y_bus = engine.a11y_bus;
                if server.config.showwindows {
                    xvfb::ime::start(wayland_display.as_deref(), display);
                    xvfb::sessiond::start(
                        server.config.sessionscripts(),
                        display,
                        engine_xauthority.as_deref(),
                        server.config.a11ybus,
                        server.config.verbose,
                    );
                }
                xvfb::spawn_agent(server.clone(), display, engine.auth);
            }
            Err(e) => {
                crate::warning!("{e}");
                process::exit(1);
            }
        }
    }

    for listener in listeners {
        let server = server.clone();
        thread::spawn(move || accept_loop(listener, server));
    }

    if let Some(fd) = displayfd {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let mut f = unsafe { fs::File::from_raw_fd(fd as i32) };
        if writeln!(f, "{display}").is_err() {
            crate::warning!("failed to write display number to fd {fd}");
        }
    }

    // for `xwlbridge run` (with the cookie, when the engine couldn't let our
    // own user in by uid)
    #[cfg(feature = "xvfb")]
    childenv::announce(display, engine_xauthority.as_deref());
    #[cfg(not(feature = "xvfb"))]
    childenv::announce(display, None);

    if nowrap {
        crate::log!("running without a command (-nowrap); waiting for a signal");
        wait_for_stop();
        // ours to finish, unless a part died meanwhile and shutdown() is
        // already exiting (as for a stop: see exit_status)
        if CHILD
            .compare_exchange(0, CLOSED, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            loop {
                thread::park();
            }
        }
        if !socket_path.is_empty() {
            let _ = fs::remove_file(&socket_path);
        }
        // undo what the backend changed on the compositor (-dynres, -pwrmgr)
        server.dynres.finish(std::time::Duration::from_secs(3));
        #[cfg(feature = "xvfb")]
        xvfb::ime::withdraw();
        #[cfg(feature = "xvfb")]
        xvfb::sessiond::withdraw();
        childenv::withdraw();
        #[cfg(feature = "xvfb")]
        xvfb::stop();
        process::exit(exit_status(None));
    }

    // Audio needs no special handling: vncserver-x11-core locates the
    // PulseAudio/PipeWire server itself via the runtime path (/run/user/$UID/pulse
    // etc.) and reads the cookie from disk, so we don't advertise the X11
    // PULSE_SERVER/PULSE_COOKIE root-window properties (module-x11-publish style).
    //
    // Point the child at our X display, and keep it and what it starts off the
    // compositor: unsetting WAYLAND_DISPLAY isn't enough (libwayland then
    // connects to wayland-0, and GTK does), so every toolkit is pinned to X11
    // as well (see childenv.rs).
    let (program, program_args) = command.split_first().expect("checked non-empty above");
    let mut program = program.clone();
    // RealVNC's UI on the desktop's display, and never crashing on the
    // built-in engine's (see uidisplay.rs): its setuid launcher would drop the
    // preload hook, so start the core it launches directly
    let ui_setup = setup_ui(
        ui_choice,
        realvnc,
        display,
        &mut program,
        program_args,
        &server,
    );
    let mut cmd = Command::new(&program);
    cmd.args(program_args);
    childenv::on_display(&mut cmd, display);
    // a stock engine lets our own user in without a cookie; only if it
    // couldn't does the command need the authority file
    #[cfg(feature = "xvfb")]
    if let Some(file) = &engine_xauthority {
        cmd.env("XAUTHORITY", file);
    }
    // -a11ybus: the display's own accessibility bus (GTK 4 finds it only here)
    #[cfg(feature = "xvfb")]
    if let Some(addr) = &engine_a11y_bus {
        cmd.env("AT_SPI_BUS_ADDRESS", addr);
    }
    if let Some(ui) = &ui_setup {
        let placed = ui
            .placed
            .as_ref()
            .map(|(d, gate)| (d, gate.as_ref().map(|g| g.path())));
        uidisplay::apply(&mut cmd, &ui.hook, placed);
    }
    if dynres {
        // what the dynres hook (see dynres/) looks for before it patches out
        // RealVNC's "-virtual" check and lets the feature turn on
        cmd.env("FORCE_DYNRES", "1");
    }
    if CHILD
        .compare_exchange(0, SPAWNING, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        // shutdown() got there first: it exits, and the command never starts
        loop {
            thread::park();
        }
    }
    let spawned = cmd.spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            CHILD.store(CLOSED, Ordering::SeqCst);
            crate::warning!("failed to spawn {program:?}: {e}");
            let _ = fs::remove_file(&socket_path);
            #[cfg(feature = "xvfb")]
            xvfb::stop();
            #[cfg(feature = "xvfb")]
            xvfb::ime::withdraw();
            #[cfg(feature = "xvfb")]
            xvfb::sessiond::withdraw();
            childenv::withdraw();
            process::exit(1);
        }
    };
    CHILD.store(child.id() as i32, Ordering::SeqCst);
    // RealVNC's UI: move it when its display answers (or back if it stops),
    // and restart it if its tray icon helper dies (see uidisplay.rs)
    let gate_path = ui_setup
        .as_ref()
        .and_then(|ui| ui.placed.as_ref()?.1.as_ref().map(|g| g.path().to_owned()));
    if let Some(UiSetup {
        placed: Some((ui, gate)),
        ..
    }) = ui_setup
    {
        let server = server.clone();
        uidisplay::watch(child.id(), ui, gate, move || server.damage.active());
    }
    // a terminating signal that landed during the spawn goes to the child now,
    // as it would have a moment later (see handle_term for why the swap)
    let sig = PENDING_SIG.swap(0, Ordering::SeqCst);
    if sig != 0 {
        unsafe { libc::kill(child.id() as i32, sig) };
    }

    let status = child.wait();
    // the pid is reaped and could be reused; a signal from here on is only
    // noted (a stop, for the exit status): we are on our way out
    CHILD.store(CLOSED, Ordering::SeqCst);
    if let Err(e) = &status {
        crate::warning!("failed to wait for child: {e}");
    }
    let _ = fs::remove_file(&socket_path);
    // the command may have ended because the stock X server went away by
    // itself (an X client exits when its display goes) before the agent's
    // supervisor, waiting out its settle time, called that a loss: it still
    // is one, and a service manager must hear so
    #[cfg(feature = "xvfb")]
    if xvfb::lost_by_itself() {
        crate::warning!("xvfb: the X server is gone; exiting");
        let _ = SHUTDOWN.compare_exchange(0, EXIT_ENGINE_LOST, Ordering::SeqCst, Ordering::SeqCst);
    }
    // a resolution change (-dynres) or a woken screen (-pwrmgr) the backend
    // would put back once nobody watches: nobody will now
    server.dynres.finish(std::time::Duration::from_secs(3));
    if let Some(gate) = gate_path {
        let _ = fs::remove_file(gate);
    }
    #[cfg(feature = "xvfb")]
    xvfb::ime::withdraw();
    #[cfg(feature = "xvfb")]
    xvfb::sessiond::withdraw();
    childenv::withdraw();
    // process::exit skips destructors: stop the stock X server explicitly
    // (its parent-death signal alone is not reliable everywhere, e.g. SELinux)
    #[cfg(feature = "xvfb")]
    xvfb::stop();
    process::exit(exit_status(Some(&status)));
}

/// How long `-uidisplay` waits for its display to answer before starting
/// RealVNC with its UI on the engine display (a session's Xwayland starts on
/// demand, and the unit may start early; the UI moves once it answers).
const UI_DISPLAY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How RealVNC is run: with the hook (`hook`), and RealVNC's UI on the
/// desktop's display (`placed`: the display and the gate that says whether to
/// use it, see uidisplay.rs).
struct UiSetup {
    hook: std::path::PathBuf,
    placed: Option<(uidisplay::UiDisplay, Option<uidisplay::Gate>)>,
}

/// Sets up `-uidisplay`, and the hook RealVNC needs on the built-in engine:
/// checks the UI display, writes the hook and the gate, swaps RealVNC's setuid
/// launcher for its core. `None`: the command runs as it is (with a warning
/// where that is a problem). `display` is the engine's display number.
fn setup_ui(
    choice: uidisplay::Choice,
    realvnc: bool,
    display: u32,
    program: &mut std::ffi::OsString,
    args: &[std::ffi::OsString],
    server: &Server,
) -> Option<UiSetup> {
    let builtin = server.config.engine == config::EngineType::Builtin;
    let wrapped = uidisplay::wrapped_launcher(program, args);
    let mut ui = match choice {
        uidisplay::Choice::Display(ui) => Some(ui),
        uidisplay::Choice::Off(why) => {
            if let Some(why) = why {
                crate::log!(
                    "RealVNC's UI stays on the engine display, out of sight ({why}); -uidisplay names a display"
                );
            }
            None
        }
    };
    if let Some(u) = &ui
        && uidisplay::same_display(u, display)
    {
        crate::warning!(
            "-uidisplay: {} is xwlbridge's own display; RealVNC's UI stays on it, out of sight",
            u.display.to_string_lossy()
        );
        ui = None;
    }
    if builtin && wrapped {
        crate::warning!(
            "{program:?} runs vncserver-x11 itself, whose setuid launcher drops the hook RealVNC's UI needs: on the \
             built-in engine's display (no XKB) the UI then crashes, and RealVNC restarts it every 2 s, and it can't \
             go on the desktop; give vncserver-x11 as the command"
        );
    } else if wrapped && ui.is_some() {
        crate::warning!(
            "-uidisplay: {program:?} runs vncserver-x11 itself, whose setuid launcher drops the UI hook, so RealVNC's \
             UI would stay hidden on our display; give vncserver-x11 as the command"
        );
    }
    // the hook moves the UI (if there is a display for it) and, on the
    // built-in engine, keeps it alive where it stays on the engine display
    if ui.is_none() && !(builtin && realvnc) {
        return None;
    }
    let usable = ui.as_ref().map(|u| {
        let name = u.display.to_string_lossy();
        uidisplay::wait_usable(u, UI_DISPLAY_WAIT)
            .inspect_err(|e| {
                crate::warning!(
                    "-uidisplay: can't use X display {name} for RealVNC's UI yet ({e}); it starts on the engine display \
                     (out of sight) and moves to {name} once that answers. Check DISPLAY/XAUTHORITY, or start xwlbridge \
                     in the desktop session"
                )
            })
            .ok()
    });
    let hook = match uidisplay::install_hook() {
        Ok(hook) => hook,
        Err(e) if builtin => {
            crate::warning!(
                "can't write RealVNC's UI hook ({e}); running {program:?} without it: RealVNC's UI can't go on the \
                 desktop, and on the built-in engine's display (no XKB) it crashes, and RealVNC restarts it every 2 s"
            );
            return None;
        }
        Err(e) => {
            crate::warning!(
                "-uidisplay: can't write the UI hook ({e}); running {program:?} without -uidisplay"
            );
            return None;
        }
    };
    let path = std::env::var_os("PATH");
    let core = if let Some(core) = uidisplay::core_for(program, path.as_deref()) {
        crate::log!(
            "running {} directly (the setuid launcher would drop the UI hook), without RealVNC's root helper: remote \
             printing then needs the lpadmin group, and system authentication works for this user's own account only",
            core.display()
        );
        *program = core.into_os_string();
        true
    } else {
        if uidisplay::is_setid(program, path.as_deref()) {
            crate::warning!(
                "{program:?} is set-user/group-ID, which keeps the UI hook from what it starts"
            );
        }
        std::path::Path::new(program)
            .file_name()
            .is_some_and(|n| n == "vncserver-x11-core")
    };
    let Some(ui) = ui else {
        crate::log!(
            "RealVNC's UI stays on the built-in engine's display, out of sight (the hook keeps it from crashing there)"
        );
        return Some(UiSetup { hook, placed: None });
    };
    let name = ui.display.to_string_lossy().into_owned();
    if core {
        let params = uidisplay::command_line_params(args);
        if !params.is_empty() {
            crate::warning!(
                "-uidisplay: RealVNC forgets parameters given on its command line ({}) as soon as its Options dialog \
                 applies a change; keep them in ~/.vnc/config.d/vncserver-x11 (what the dialog edits) instead",
                params.join(", ")
            );
        }
    }
    if server.config.noprimary {
        crate::warning!(
            "-uidisplay: -noprimary covers the bridge's own clipboard only; RealVNC's UI on {name} reads and sets the \
             desktop's PRIMARY selection itself (RealVNC's SendPrimary=0 does not stop it; SendCutText=0 turns off all \
             clipboard to viewers)"
        );
    }
    let usable = usable.flatten();
    let dir = hook.parent().unwrap_or(std::path::Path::new("."));
    let gate = match uidisplay::Gate::create(dir, usable.is_some()) {
        Ok(gate) => Some(gate),
        Err(e) => {
            crate::warning!(
                "-uidisplay: can't write the UI gate in {} ({e}); RealVNC's UI goes to {name} whether it answers or not",
                dir.display()
            );
            None
        }
    };
    match usable {
        Some(uidisplay::Probe { tray: Some(owner) }) => crate::log!(
            "-uidisplay: RealVNC's UI goes on X display {name}; its status icon goes in the system tray there \
             (window {owner:#x})"
        ),
        Some(uidisplay::Probe { tray: None }) => {
            crate::log!("-uidisplay: RealVNC's UI goes on X display {name}");
            // the desktop's tray (GNOME: an extension) may come up after us
            let ui = ui.clone();
            thread::spawn(move || {
                thread::sleep(std::time::Duration::from_secs(20));
                if let Ok(uidisplay::Probe { tray: None }) =
                    uidisplay::probe(&ui, std::time::Duration::from_secs(5))
                {
                    crate::log!(
                        "-uidisplay: no system tray on X display {name}, so RealVNC's status icon can't show (on GNOME, \
                         enable the AppIndicator extension, e.g. ubuntu-appindicators@ubuntu.com or \
                         appindicatorsupport@rgcjonas.gmail.com, with its legacy tray on); `vncserver-x11 -showstatus` \
                         opens RealVNC's status window"
                    );
                }
            });
        }
        None => {}
    }
    Some(UiSetup {
        hook,
        placed: Some((ui, gate)),
    })
}

/// Where the stock engines' clipboard goes: relayed with the desktop's
/// Xwayland (`-clipboard xwayland`, and `auto` on GNOME when the desktop's X
/// display answers), or the backend's own clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClipboardPath {
    Relay(uidisplay::UiDisplay),
    Session(SessionFallback),
    /// `-clipboard xwayland` named, but no display could be resolved: the run stops.
    Unavailable(String),
}

/// Why a run falls back to the backend's own clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionFallback {
    /// The settings do not ask for the relay (`none`/`wlr`/`ext`/`session`, or
    /// `auto` on a backend that is not GNOME).
    NotWanted,
    /// `-clipboard xwayland` needs a stock engine.
    BuiltinEngine,
    /// `-xwayland` resolves to the bridge's own display.
    OwnDisplay(uidisplay::UiDisplay),
    /// There is no DISPLAY to resolve (`auto` with no `DISPLAY`).
    NoDisplay,
    /// The desktop's display does not answer (`auto`).
    Unreachable(uidisplay::UiDisplay),
}

/// The one pure decision behind [`xwayland_clipboard`] and the doctor line.
/// `resolve` and `reachable` are injected so every case can be tested without
/// an X server.
fn clipboard_path(
    config: &Config,
    current_desktop: Option<&str>,
    resolve: impl FnOnce(&str) -> Result<uidisplay::UiDisplay, String>,
    reachable: impl FnOnce(&uidisplay::UiDisplay) -> bool,
) -> ClipboardPath {
    use config::{BackendType, ClipboardType, EngineType};
    let wanted = match config.clipboard {
        ClipboardType::Xwayland => true,
        ClipboardType::Auto => {
            let gnome = match config.backend {
                BackendType::Gnome => true,
                BackendType::Wlr => false,
                BackendType::Auto => current_desktop
                    .unwrap_or_default()
                    .split(':')
                    .any(|d| d.eq_ignore_ascii_case("GNOME")),
            };
            gnome && config.engine != EngineType::Builtin
        }
        _ => false,
    };
    if !wanted {
        return ClipboardPath::Session(SessionFallback::NotWanted);
    }
    if config.engine == EngineType::Builtin {
        return ClipboardPath::Session(SessionFallback::BuiltinEngine);
    }
    let arg = config.xwayland.as_deref().unwrap_or("auto");
    match resolve(arg) {
        // our own display, or a stale DISPLAY pointing at one of ours, would relay with itself
        Ok(d)
            if config.display.is_some_and(|n| {
                let s = d.display.to_string_lossy();
                s.trim_start_matches("unix")
                    .trim_start_matches(':')
                    .split('.')
                    .next()
                    == Some(&n.to_string())
            }) =>
        {
            ClipboardPath::Session(SessionFallback::OwnDisplay(d))
        }
        Ok(d) if config.clipboard == ClipboardType::Auto && !reachable(&d) => {
            ClipboardPath::Session(SessionFallback::Unreachable(d))
        }
        Ok(d) => ClipboardPath::Relay(d),
        Err(_) if config.clipboard == ClipboardType::Auto => {
            ClipboardPath::Session(SessionFallback::NoDisplay)
        }
        Err(e) => ClipboardPath::Unavailable(e),
    }
}

/// [`clipboard_path`] for this process's environment and build.
fn clipboard_path_from_env(config: &Config) -> ClipboardPath {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    #[cfg(feature = "xvfb")]
    let reachable = xvfb::xrelay::reachable;
    #[cfg(not(feature = "xvfb"))]
    let reachable = |_: &uidisplay::UiDisplay| true;
    clipboard_path(config, desktop.as_deref(), uidisplay::resolve, reachable)
}

/// The doctor's one line: which clipboard path a run with this configuration
/// and environment uses, what it carries, and how to get the relay. `backend`
/// is the one a run would choose now ([`bridge::backend::runtime_backend`]),
/// not just the XDG name [`clipboard_path`] tests for `auto`; `reachable` is
/// only probed for an explicit `-clipboard xwayland` (a run retries forever
/// there, so the line says the clipboard is idle until it answers).
fn clipboard_doctor_line(
    config: &Config,
    path: &ClipboardPath,
    backend: bridge::backend::RuntimeBackend,
    reachable: impl FnOnce(&uidisplay::UiDisplay) -> bool,
) -> String {
    use bridge::backend::RuntimeBackend;
    use config::{ClipboardType, EngineType};
    let builtin = config.engine == EngineType::Builtin;
    let size_limit = if builtin {
        "Wayland values up to 64 MiB are carried (larger ones are refused)"
    } else {
        "a Wayland value larger than one X request is refused instead of sent with INCR"
    };
    match path {
        ClipboardPath::Relay(d) => {
            let carries = if config.noprimary {
                "CLIPBOARD only (-noprimary), every type for it both ways (INCR, aliases; \
                 MULTIPLE refused as mutter does)"
            } else {
                "every selection type both ways (CLIPBOARD and PRIMARY, INCR, aliases; \
                 MULTIPLE refused as mutter does)"
            };
            let mut line = format!(
                "clipboard: relay with the desktop's Xwayland ({}): {carries}, no \
                 remote-desktop session needed.",
                d.display.to_string_lossy()
            );
            if config.clipboard == ClipboardType::Xwayland && !reachable(d) {
                line.push_str(
                    " It does not answer now: the relay retries, and X apps have no clipboard \
                     until it answers.",
                );
            }
            line
        }
        ClipboardPath::Session(why) => {
            let reason = match why {
                SessionFallback::NotWanted => match config.clipboard {
                    ClipboardType::None => "clipboard=none".to_string(),
                    ClipboardType::Wlr => "clipboard=wlr".to_string(),
                    ClipboardType::Ext => "clipboard=ext".to_string(),
                    ClipboardType::Session => "clipboard=session".to_string(),
                    ClipboardType::Auto if builtin => {
                        "clipboard=auto with the built-in engine".to_string()
                    }
                    ClipboardType::Auto if backend == RuntimeBackend::Gnome => {
                        "clipboard=auto; XDG_CURRENT_DESKTOP does not name GNOME".to_string()
                    }
                    ClipboardType::Auto => "clipboard=auto".to_string(),
                    ClipboardType::Xwayland => "clipboard=xwayland".to_string(),
                },
                SessionFallback::BuiltinEngine => "the built-in engine".to_string(),
                SessionFallback::OwnDisplay(d) => format!(
                    "-xwayland {} is the bridge's own display",
                    d.display.to_string_lossy()
                ),
                SessionFallback::NoDisplay => "no DISPLAY".to_string(),
                SessionFallback::Unreachable(d) => {
                    format!("DISPLAY {} does not answer", d.display.to_string_lossy())
                }
            };
            if config.clipboard == ClipboardType::None {
                return "clipboard: off (-clipboard none): X apps have no clipboard exchange \
                        with the desktop. Use -clipboard auto to share text."
                    .to_string();
            }
            let data_control = backend == RuntimeBackend::Wlr
                && (config.clipboard.wants_wlr() || config.clipboard.wants_ext());
            let hint = if backend == RuntimeBackend::Wlr && !data_control {
                "Use -clipboard auto to share text with the desktop.".to_string()
            } else if builtin {
                if backend == RuntimeBackend::Wlr && data_control {
                    "-clipboard xwayland with a stock engine (engine=xvnc with TigerVNC, or \
                     xvfb) relays every type with the X display DISPLAY or -xwayland names."
                        .to_string()
                } else if backend == RuntimeBackend::Gnome
                    && why == &SessionFallback::NotWanted
                    && matches!(
                        config.clipboard,
                        ClipboardType::Session | ClipboardType::Wlr | ClipboardType::Ext
                    )
                {
                    "-clipboard auto (or xwayland) with a stock engine (engine=xvnc with \
                     TigerVNC, or xvfb) relays every type."
                        .to_string()
                } else {
                    "The relay needs a stock engine (engine=xvnc with TigerVNC, or xvfb)."
                        .to_string()
                }
            } else {
                match why {
                    SessionFallback::BuiltinEngine => {
                        "The relay needs a stock engine (engine=xvnc with TigerVNC, or xvfb)."
                            .to_string()
                    }
                    SessionFallback::OwnDisplay(_) => {
                        "Point -xwayland at the desktop's Xwayland display.".to_string()
                    }
                    SessionFallback::NoDisplay | SessionFallback::Unreachable(_) => {
                        "Run in the GNOME session with DISPLAY set to the desktop's Xwayland \
                         (running or startable on demand)."
                            .to_string()
                    }
                    SessionFallback::NotWanted
                        if config.clipboard == ClipboardType::Auto
                            && backend == RuntimeBackend::Gnome =>
                    {
                        "Set XDG_CURRENT_DESKTOP, use -backend gnome, or use -clipboard \
                         xwayland to get the relay."
                            .to_string()
                    }
                    SessionFallback::NotWanted if backend == RuntimeBackend::Gnome => {
                        "-clipboard auto (or xwayland) on the GNOME backend with a stock engine \
                         relays every type."
                            .to_string()
                    }
                    SessionFallback::NotWanted => {
                        "-clipboard xwayland relays with whatever DISPLAY or -xwayland names."
                            .to_string()
                    }
                }
            };
            let mut line = if data_control {
                let selection = if config.noprimary {
                    "CLIPBOARD only (-noprimary)"
                } else {
                    "CLIPBOARD and PRIMARY"
                };
                format!(
                    "clipboard: wlr data-control fallback ({reason}): text only, {selection}, \
                     at any time, without a session; {size_limit}."
                )
            } else if backend == RuntimeBackend::Wlr {
                format!(
                    "clipboard: no clipboard ({reason}): the wlr backend bridges through \
                     data-control only with -clipboard auto, wlr or ext; X apps have no \
                     clipboard exchange with the desktop."
                )
            } else {
                let when = if config.showwindows {
                    "at any time while the desktop is unlocked, through a remote-desktop \
                     session the bridge creates and never starts (no sharing indicator)"
                } else {
                    "only while a remote-desktop session runs"
                };
                format!(
                    "clipboard: GNOME fallback through a remote-desktop session ({reason}): \
                     text only, CLIPBOARD only, {when}; {size_limit}."
                )
            };
            if !hint.is_empty() {
                line.push(' ');
                line.push_str(&hint);
            }
            line
        }
        ClipboardPath::Unavailable(_) => {
            "clipboard: -clipboard xwayland and no DISPLAY to relay with: the run stops \
             (exit 2)."
                .to_string()
        }
    }
}

/// Where the stock engines' clipboard goes, or `None` for the backend's own.
fn xwayland_clipboard(config: &Config) -> Option<uidisplay::UiDisplay> {
    match clipboard_path_from_env(config) {
        ClipboardPath::Relay(d) => Some(d),
        ClipboardPath::Session(why) => {
            match why {
                SessionFallback::NotWanted => {}
                SessionFallback::BuiltinEngine => {
                    crate::warning!(
                        "-clipboard xwayland needs -engine xvfb or xvnc; using the session clipboard"
                    );
                }
                SessionFallback::OwnDisplay(d) => {
                    crate::warning!(
                        "-xwayland {}: that is the bridge's own display; using the session clipboard",
                        d.display.to_string_lossy()
                    );
                }
                SessionFallback::NoDisplay => {
                    crate::log!(
                        "no desktop X display to relay the clipboard with (no DISPLAY); using the session clipboard"
                    );
                }
                SessionFallback::Unreachable(d) => {
                    crate::log!(
                        "the desktop's X display {} doesn't answer; using the session clipboard",
                        d.display.to_string_lossy()
                    );
                }
            }
            None
        }
        ClipboardPath::Unavailable(e) => {
            crate::warning!("-clipboard xwayland: {e}");
            process::exit(2);
        }
    }
}

fn accept_loop(listener: UnixListener, server: Arc<Server>) {
    // SAFETY: getuid cannot fail
    let uid = unsafe { libc::getuid() };
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                // There is no X authentication, and the abstract socket has no
                // filesystem permissions either, so the peer's uid is all that
                // keeps other local users off the display (and its screen,
                // input and clipboard). Only our own user, and root, get in.
                match peer_uid(&stream) {
                    Ok(peer) if peer == uid || peer == 0 => {}
                    Ok(peer) => {
                        crate::warning!("rejecting X connection from uid {peer}");
                        continue;
                    }
                    Err(e) => {
                        crate::warning!("rejecting X connection: cannot get peer credentials: {e}");
                        continue;
                    }
                }
                let server = server.clone();
                thread::spawn(move || {
                    if let Err(e) = Connection::new(stream, server).and_then(Connection::run) {
                        crate::vlog!("connection closed: {e}");
                    }
                });
            }
            Err(e) => crate::warning!("accept failed: {e}"),
        }
    }
}

/// The uid of the process at the other end of a unix socket.
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED fills in a ucred, and we pass its size
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

fn bind_display(forced: Option<u32>) -> io::Result<(u32, Vec<UnixListener>)> {
    let _ = fs::create_dir_all("/tmp/.X11-unix");
    let _turn = xdisplay::turn();
    let candidates: Vec<u32> = match forced {
        Some(n) => vec![n],
        None => (20..100).collect(),
    };
    for n in candidates {
        let path = format!("/tmp/.X11-unix/X{n}");
        match xdisplay::check_free(n).and_then(|()| bind_sockets(&path)) {
            Ok(listeners) => {
                crate::log!("serving X display :{n}");
                return Ok((n, listeners));
            }
            Err(e) if forced.is_some() => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("display :{n} is unavailable: {e}"),
                ));
            }
            Err(_) => continue,
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "no free X display",
    ))
}

/// Binds one display's filesystem socket and its abstract twin. A socket file
/// nothing answers on (left by a killed server) is reclaimed; anything else in
/// the way, or another server holding the abstract name, means the display is
/// in use.
fn bind_sockets(path: &str) -> io::Result<Vec<UnixListener>> {
    match fs::symlink_metadata(path) {
        Err(_) => {}
        Ok(m) if !m.file_type().is_socket() => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{path} exists and is not a socket"),
            ));
        }
        Ok(_) => match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another server is listening",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                crate::log!("removing stale socket {path}");
                fs::remove_file(path)?;
            }
            // permission denied and the like: someone else's socket
            Err(e) => return Err(e),
        },
    }
    let mut listeners = vec![UnixListener::bind(path)?];
    // libxcb tries the abstract name first, so another server holding it owns
    // the display whatever the filesystem says (abstract names die with their
    // process, so this one is never stale)
    match SocketAddr::from_abstract_name(path.as_bytes())
        .and_then(|addr| UnixListener::bind_addr(&addr))
    {
        Ok(l) => listeners.push(l),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            let _ = fs::remove_file(path);
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another server holds the abstract socket",
            ));
        }
        Err(_) => {} // no abstract namespace; the filesystem socket suffices
    }
    Ok(listeners)
}

#[cfg(test)]
mod tests {
    use super::{
        ClipboardPath, SessionFallback, clipboard_doctor_line, clipboard_path, decide_exit,
    };
    use crate::bridge::backend::RuntimeBackend;
    use crate::config::Config;
    use std::ffi::OsString;
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn exited(code: i32) -> Option<io::Result<ExitStatus>> {
        Some(Ok(ExitStatus::from_raw(code << 8)))
    }
    fn killed(sig: i32) -> Option<io::Result<ExitStatus>> {
        Some(Ok(ExitStatus::from_raw(sig)))
    }

    fn clipboard_config(args: &[&str]) -> Config {
        let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        Config::parse_args("xwlbridge", &argv).unwrap().0
    }

    fn clipboard_display(name: &str) -> crate::uidisplay::UiDisplay {
        crate::uidisplay::UiDisplay {
            display: OsString::from(name),
            xauthority: None,
        }
    }

    fn select_path(
        config: &Config,
        desktop: Option<&str>,
        resolved: Result<&str, &str>,
        reachable: bool,
    ) -> ClipboardPath {
        let resolved = resolved.map(str::to_string).map_err(str::to_string);
        clipboard_path(
            config,
            desktop,
            move |_| match resolved {
                Ok(d) => Ok(clipboard_display(&d)),
                Err(e) => Err(e),
            },
            |_| reachable,
        )
    }

    /// Every row of the selection table; breaking a decision branch breaks its row.
    #[test]
    fn clipboard_path_selects_relay_or_session_fallback() {
        let relay = clipboard_display(":0");
        // auto: the GNOME backend with a stock engine relays through DISPLAY
        assert_eq!(
            select_path(
                &clipboard_config(&["-backend", "gnome", "-engine", "xvfb"]),
                Some("GNOME"),
                Ok(":0"),
                true,
            ),
            ClipboardPath::Relay(relay.clone())
        );
        // auto: a desktop named GNOME makes backend=auto GNOME
        assert_eq!(
            select_path(
                &clipboard_config(&["-engine", "xvnc"]),
                Some("ubuntu:GNOME"),
                Ok(":0"),
                true,
            ),
            ClipboardPath::Relay(relay.clone())
        );
        // explicit xwayland relays even when auto would not have checked reachability
        assert_eq!(
            select_path(
                &clipboard_config(&["-clipboard", "xwayland", "-engine", "xvfb"]),
                None,
                Ok(":0"),
                false,
            ),
            ClipboardPath::Relay(relay.clone())
        );
        // auto on a non-GNOME backend does not relay
        assert_eq!(
            select_path(
                &clipboard_config(&["-backend", "wlr", "-engine", "xvfb"]),
                Some("GNOME"),
                Ok(":0"),
                true,
            ),
            ClipboardPath::Session(SessionFallback::NotWanted)
        );
        // -clipboard session does not relay
        assert_eq!(
            select_path(
                &clipboard_config(&[
                    "-clipboard",
                    "session",
                    "-backend",
                    "gnome",
                    "-engine",
                    "xvfb"
                ]),
                Some("GNOME"),
                Ok(":0"),
                true,
            ),
            ClipboardPath::Session(SessionFallback::NotWanted)
        );
        // auto with the built-in engine does not relay
        assert_eq!(
            select_path(
                &clipboard_config(&["-backend", "gnome", "-engine", "builtin"]),
                Some("GNOME"),
                Ok(":0"),
                true,
            ),
            ClipboardPath::Session(SessionFallback::NotWanted)
        );
        // explicit xwayland still refuses the built-in engine
        assert_eq!(
            select_path(
                &clipboard_config(&["-clipboard", "xwayland", "-engine", "builtin"]),
                None,
                Ok(":0"),
                true,
            ),
            ClipboardPath::Session(SessionFallback::BuiltinEngine)
        );
        // auto with no DISPLAY falls back
        assert_eq!(
            select_path(
                &clipboard_config(&["-backend", "gnome", "-engine", "xvfb"]),
                Some("GNOME"),
                Err("no DISPLAY"),
                true,
            ),
            ClipboardPath::Session(SessionFallback::NoDisplay)
        );
        // auto with a DISPLAY that does not answer falls back
        assert_eq!(
            select_path(
                &clipboard_config(&["-backend", "gnome", "-engine", "xvfb"]),
                Some("GNOME"),
                Ok(":0"),
                false,
            ),
            ClipboardPath::Session(SessionFallback::Unreachable(relay.clone()))
        );
        // our own display would relay with itself, so it falls back
        assert_eq!(
            select_path(
                &clipboard_config(&["-backend", "gnome", "-engine", "xvfb", "-display", "20"]),
                Some("GNOME"),
                Ok(":20.0"),
                true,
            ),
            ClipboardPath::Session(SessionFallback::OwnDisplay(clipboard_display(":20.0")))
        );
        // explicit xwayland without a display is fatal, not a fallback
        assert_eq!(
            select_path(
                &clipboard_config(&["-clipboard", "xwayland", "-engine", "xvfb"]),
                None,
                Err("boom"),
                true,
            ),
            ClipboardPath::Unavailable("boom".to_string())
        );
        // backend=auto with no GNOME name is not GNOME (kills Auto => true)
        assert_eq!(
            select_path(
                &clipboard_config(&["-engine", "xvfb"]),
                None,
                Ok(":0"),
                true,
            ),
            ClipboardPath::Session(SessionFallback::NotWanted)
        );
        // ... and neither is a desktop named KDE
        assert_eq!(
            select_path(
                &clipboard_config(&["-engine", "xvfb"]),
                Some("KDE"),
                Ok(":0"),
                true,
            ),
            ClipboardPath::Session(SessionFallback::NotWanted)
        );
        // one component of a colon list, case-insensitively
        assert_eq!(
            select_path(
                &clipboard_config(&["-engine", "xvfb"]),
                Some("ubuntu:gnome"),
                Ok(":0"),
                true,
            ),
            ClipboardPath::Relay(relay.clone())
        );
        // a different display number is not our own (kills display.is_some() and a prefix match)
        assert_eq!(
            select_path(
                &clipboard_config(&["-backend", "gnome", "-engine", "xvfb", "-display", "20"]),
                Some("GNOME"),
                Ok(":2"),
                true,
            ),
            ClipboardPath::Relay(clipboard_display(":2"))
        );
        assert_eq!(
            select_path(
                &clipboard_config(&["-backend", "gnome", "-engine", "xvfb", "-display", "20"]),
                Some("GNOME"),
                Ok(":0"),
                true,
            ),
            ClipboardPath::Relay(clipboard_display(":0"))
        );
        // ... but "unix:20" is
        assert_eq!(
            select_path(
                &clipboard_config(&["-backend", "gnome", "-engine", "xvfb", "-display", "20"]),
                Some("GNOME"),
                Ok("unix:20"),
                true,
            ),
            ClipboardPath::Session(SessionFallback::OwnDisplay(clipboard_display("unix:20")))
        );
    }

    /// The resolver receives the `-xwayland` value (or "auto"), not a constant.
    #[test]
    fn clipboard_path_passes_the_xwayland_argument() {
        let seen = |args: &[&str]| {
            let config = clipboard_config(args);
            let mut arg = String::new();
            let path = clipboard_path(
                &config,
                None,
                |a: &str| {
                    arg.push_str(a);
                    Ok(clipboard_display(":0"))
                },
                |_| true,
            );
            assert!(matches!(path, ClipboardPath::Relay(_)));
            arg
        };
        assert_eq!(seen(&["-backend", "gnome", "-engine", "xvfb"]), "auto");
        assert_eq!(
            seen(&["-backend", "gnome", "-engine", "xvfb", "-xwayland", ":5"]),
            ":5"
        );
    }

    fn doctor_line(
        config: &Config,
        path: ClipboardPath,
        backend: RuntimeBackend,
        reachable: bool,
    ) -> String {
        clipboard_doctor_line(config, &path, backend, |_| reachable)
    }

    fn line_has(line: &str, present: &[&str], absent: &[&str]) {
        for p in present {
            assert!(line.contains(p), "missing {p:?} in {line:?}");
        }
        for a in absent {
            assert!(!line.contains(a), "unexpected {a:?} in {line:?}");
        }
    }

    /// One row per case the doctor line must distinguish.
    #[test]
    fn clipboard_doctor_line_reports_each_case() {
        use RuntimeBackend::{Gnome, Wlr};

        // relay, every type
        let relay = doctor_line(
            &clipboard_config(&["-backend", "gnome", "-engine", "xvfb"]),
            ClipboardPath::Relay(clipboard_display(":0")),
            Gnome,
            true,
        );
        line_has(
            &relay,
            &[
                "relay with the desktop's Xwayland (:0)",
                "every selection type both ways",
                "CLIPBOARD and PRIMARY",
                "no remote-desktop session needed",
            ],
            &["one X request", "fallback", "retries"],
        );

        // relay under -noprimary: CLIPBOARD only
        let noprimary = doctor_line(
            &clipboard_config(&["-backend", "gnome", "-engine", "xvfb", "-noprimary"]),
            ClipboardPath::Relay(clipboard_display(":0")),
            Gnome,
            true,
        );
        line_has(
            &noprimary,
            &["CLIPBOARD only (-noprimary)"],
            &["CLIPBOARD and PRIMARY"],
        );

        // explicit relay whose display does not answer: retries, clipboard idle
        let retrying = doctor_line(
            &clipboard_config(&["-clipboard", "xwayland", "-engine", "xvfb"]),
            ClipboardPath::Relay(clipboard_display(":0")),
            Gnome,
            false,
        );
        line_has(
            &retrying,
            &[
                "does not answer now",
                "the relay retries",
                "no clipboard until it answers",
            ],
            &["fallback"],
        );

        // -clipboard none: off
        let none = doctor_line(
            &clipboard_config(&["-clipboard", "none", "-backend", "gnome"]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Gnome,
            true,
        );
        line_has(
            &none,
            &[
                "off (-clipboard none)",
                "no clipboard exchange with the desktop",
                "Use -clipboard auto",
            ],
            &["fallback", "remote-desktop session"],
        );

        // GNOME fallback without -showwindows: only while a session runs
        let session = doctor_line(
            &clipboard_config(&[
                "-clipboard",
                "session",
                "-backend",
                "gnome",
                "-engine",
                "xvfb",
            ]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Gnome,
            true,
        );
        line_has(
            &session,
            &[
                "GNOME fallback through a remote-desktop session",
                "text only, CLIPBOARD only",
                "only while a remote-desktop session runs",
                "a Wayland value larger than one X request",
            ],
            &[
                "at any time while the desktop is unlocked",
                "wlr data-control",
                "nothing normally keeps",
            ],
        );

        // ... with -showwindows: through the unstarted session, while unlocked
        let shown = doctor_line(
            &clipboard_config(&[
                "-clipboard",
                "session",
                "-backend",
                "gnome",
                "-engine",
                "xvfb",
                "-showwindows",
            ]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Gnome,
            true,
        );
        line_has(
            &shown,
            &[
                "at any time while the desktop is unlocked",
                "creates and never starts",
                "no sharing indicator",
            ],
            &["nothing normally keeps", "no clipboard exchange"],
        );

        // built-in engine: its 64 MiB store, not the stock one-request limit,
        // and the stock-engine hint
        let builtin = doctor_line(
            &clipboard_config(&[
                "-clipboard",
                "session",
                "-backend",
                "gnome",
                "-engine",
                "builtin",
            ]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Gnome,
            true,
        );
        line_has(
            &builtin,
            &[
                "64 MiB",
                "-clipboard auto (or xwayland)",
                "with a stock engine",
                "engine=xvnc with TigerVNC, or xvfb",
            ],
            &["one X request"],
        );

        // built-in engine on the wlr data-control path: only the X display
        // relay (with a stock engine) carries every type
        let builtin_wlr = doctor_line(
            &clipboard_config(&["-backend", "wlr", "-engine", "builtin"]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Wlr,
            true,
        );
        line_has(
            &builtin_wlr,
            &[
                "wlr data-control fallback",
                "-clipboard xwayland with a stock engine",
                "DISPLAY or -xwayland names",
            ],
            &["one X request"],
        );

        // auto with the built-in engine: the reason is the engine, not the
        // desktop name, and the hint is the plain stock-engine one
        let builtin_auto = doctor_line(
            &clipboard_config(&["-engine", "builtin"]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Gnome,
            true,
        );
        line_has(
            &builtin_auto,
            &["with the built-in engine", "stock engine"],
            &["XDG_CURRENT_DESKTOP", "(("],
        );
        let builtin_auto_gnome = doctor_line(
            &clipboard_config(&["-backend", "gnome", "-engine", "builtin"]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Gnome,
            true,
        );
        line_has(
            &builtin_auto_gnome,
            &["with the built-in engine", "stock engine"],
            &["XDG_CURRENT_DESKTOP", "(("],
        );

        // wlr backend: data-control, at any time, no session
        let wlr = doctor_line(
            &clipboard_config(&["-backend", "wlr", "-engine", "xvfb"]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Wlr,
            true,
        );
        line_has(
            &wlr,
            &[
                "wlr data-control fallback",
                "CLIPBOARD and PRIMARY",
                "at any time",
                "text only",
            ],
            &["remote-desktop session", "GNOME fallback"],
        );

        // -clipboard session on wlr bridges nothing
        let wlr_session = doctor_line(
            &clipboard_config(&[
                "-clipboard",
                "session",
                "-backend",
                "wlr",
                "-engine",
                "xvfb",
            ]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Wlr,
            true,
        );
        line_has(
            &wlr_session,
            &["no clipboard", "-clipboard auto"],
            &["remote-desktop session", "wlr data-control fallback"],
        );

        // auto that failed only the XDG name test, with mutter on the bus, is
        // still the GNOME RD clipboard (not wlr data-control)
        let auto_gnome = doctor_line(
            &clipboard_config(&["-engine", "xvfb"]),
            ClipboardPath::Session(SessionFallback::NotWanted),
            Gnome,
            true,
        );
        line_has(
            &auto_gnome,
            &[
                "GNOME fallback through a remote-desktop session",
                "Set XDG_CURRENT_DESKTOP",
                "use -backend gnome",
            ],
            &["wlr data-control", "not GNOME"],
        );

        // no DISPLAY
        let nodisplay = doctor_line(
            &clipboard_config(&["-backend", "gnome", "-engine", "xvfb"]),
            ClipboardPath::Session(SessionFallback::NoDisplay),
            Gnome,
            true,
        );
        line_has(
            &nodisplay,
            &[
                "no DISPLAY",
                "DISPLAY set to the desktop's Xwayland",
                "startable on demand",
            ],
            &["wlr data-control"],
        );

        // DISPLAY that does not answer
        let unreachable = doctor_line(
            &clipboard_config(&["-backend", "gnome", "-engine", "xvfb"]),
            ClipboardPath::Session(SessionFallback::Unreachable(clipboard_display(":0"))),
            Gnome,
            true,
        );
        line_has(
            &unreachable,
            &[
                "DISPLAY :0 does not answer",
                "DISPLAY set to the desktop's Xwayland",
            ],
            &["wlr data-control"],
        );

        // our own display
        let own = doctor_line(
            &clipboard_config(&["-backend", "gnome", "-engine", "xvfb", "-display", "20"]),
            ClipboardPath::Session(SessionFallback::OwnDisplay(clipboard_display(":20.0"))),
            Gnome,
            true,
        );
        line_has(
            &own,
            &[
                ":20.0 is the bridge's own display",
                "Point -xwayland at the desktop's",
            ],
            &["wlr data-control"],
        );

        // unavailable: stops, and no resolve()/RealVNC text
        let unavailable = doctor_line(
            &clipboard_config(&["-clipboard", "xwayland", "-engine", "xvfb"]),
            ClipboardPath::Unavailable("-uidisplay auto: RealVNC's UI needs a DISPLAY".to_string()),
            Gnome,
            true,
        );
        line_has(
            &unavailable,
            &["no DISPLAY to relay with", "stops (exit 2)"],
            &["RealVNC", "uidisplay", "fallback"],
        );
    }

    #[test]
    fn a_stop_that_was_asked_for_exits_0() {
        // the command ended because of the stop: whichever way it says so
        for st in [
            exited(0),
            killed(libc::SIGTERM),
            killed(libc::SIGINT),
            killed(libc::SIGHUP),
            exited(143),
            exited(130),
            exited(129),
        ] {
            assert_eq!(decide_exit(true, 0, st.as_ref()), 0, "{st:?}");
        }
        // -nowrap
        assert_eq!(decide_exit(true, 0, None), 0);
        // a part that went down during the stop (a stock X server signalled
        // along with us) is no failure
        assert_eq!(decide_exit(true, 69, exited(0).as_ref()), 0);
        assert_eq!(decide_exit(true, 69, None), 0);
        assert_eq!(decide_exit(true, 70, killed(libc::SIGTERM).as_ref()), 0);
    }

    #[test]
    fn a_failure_during_a_stop_is_still_reported() {
        assert_eq!(decide_exit(true, 0, exited(3).as_ref()), 3);
        assert_eq!(
            decide_exit(true, 0, killed(libc::SIGSEGV).as_ref()),
            128 + libc::SIGSEGV
        );
        assert_eq!(
            decide_exit(true, 0, killed(libc::SIGKILL).as_ref()),
            128 + libc::SIGKILL
        );
        assert_eq!(
            decide_exit(true, 0, Some(Err(io::Error::other("x"))).as_ref()),
            1
        );
    }

    #[test]
    fn without_a_stop_the_command_or_the_lost_part_decides() {
        assert_eq!(decide_exit(false, 0, exited(0).as_ref()), 0);
        assert_eq!(decide_exit(false, 0, exited(3).as_ref()), 3);
        // killed by someone else: a failure, with the signal in it
        assert_eq!(decide_exit(false, 0, killed(libc::SIGTERM).as_ref()), 143);
        assert_eq!(decide_exit(false, 0, killed(libc::SIGSEGV).as_ref()), 139);
        // a part we need died: its status, whatever the command did when we
        // stopped it
        assert_eq!(decide_exit(false, 69, exited(0).as_ref()), 69);
        assert_eq!(decide_exit(false, 69, killed(libc::SIGTERM).as_ref()), 69);
        assert_eq!(decide_exit(false, 70, exited(3).as_ref()), 70);
        assert_eq!(decide_exit(false, 69, None), 69);
    }

    /// Comments, docs and scripts point at files a reader of this repository has. The author's working notes
    /// (a `research` tree next to the repository) and home directory are not part of it.
    #[test]
    fn the_repository_names_no_paths_outside_it() {
        use std::path::{Path, PathBuf};
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                // build output, git's own files and Python's caches are not the repository's text
                if name.starts_with("target") || name == ".git" || name == "__pycache__" {
                    continue;
                }
                match e.file_type() {
                    Ok(t) if t.is_dir() => walk(&e.path(), out),
                    Ok(t) if t.is_file() => out.push(e.path()),
                    _ => {}
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        walk(root, &mut files);
        assert!(
            files.iter().any(|f| f.ends_with("src/main.rs")),
            "the walk found the sources"
        );
        // (spelt in two parts, so that this file does not name them itself)
        let private = [concat!("research", "/"), concat!("/home", "/user")];
        let mut found = Vec::new();
        for f in &files {
            let Ok(text) = std::fs::read_to_string(f) else {
                continue; // not text
            };
            for (n, line) in text.lines().enumerate() {
                if private.iter().any(|p| line.contains(p)) {
                    let at = f.strip_prefix(root).unwrap_or(f).display();
                    found.push(format!("{at}:{}: {line}", n + 1));
                }
            }
        }
        assert!(found.is_empty(), "{}", found.join("\n"));
    }
}
