//! The distribution's `Xwayland-session.d` scripts for the engine display
//! (`-showwindows`): GNOME runs them for its own Xwayland, and the bridge runs
//! them on the engine display so XIM clients (xterm, Tk, Motif, Java AWT/Swing,
//! Wine, Emacs-X, GTK 2) reach the session's IBus through `ibus-x11`, and
//! `00-xrdb` merges the distribution's and the user's `~/.Xresources`.
//!
//! Discovery follows gnome-settings-daemon's `launch_xwayland_services`: the
//! directories of `$XDG_CONFIG_DIRS` (default `/etc/xdg`) in order, each
//! `<dir>/Xwayland-session.d`'s regular executable files (symlinks to one
//! count), sorted by full path within a directory. User config directories are
//! not used. `00-pulseaudio-x11` is skipped by default (it is skipped with
//! `-sessionscripts all` not being chosen) and `00-at-spi` under `-a11ybus`
//! (the bridge sets `AT_SPI_BUS` itself).
//!
//! The scripts run on their own thread, after the first XSETTINGS/
//! RESOURCE_MANAGER publish, one at a time, in the environment of the bridge's
//! children (`DISPLAY=:N`, no `WAYLAND_DISPLAY`, the engine's `XAUTHORITY`
//! when one is needed). Each is given its own process group (so what it
//! backgrounds, `ibus-x11`, can be supervised and stopped) and a 15 s limit.
//! After each the settings manager writes its X resources again ([`take_ended`]).
//! At exit every recorded group gets SIGTERM. If `10-ibus-x11` ran and its
//! group later has no live member while the session's IBus address file is
//! still mirrored for this display, it is run again, with backoff.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::SessionScripts;

/// gnome-settings-daemon waits for each script; the bridge gives it this long.
const SCRIPT_LIMIT: Duration = Duration::from_secs(15);
/// How often the supervisor looks at ibus-x11's process group.
const SUPERVISE_INTERVAL: Duration = Duration::from_secs(5);

const IBUS_SCRIPT: &str = "10-ibus-x11";
const XRDB_SCRIPT: &str = "00-xrdb";
const PULSE_SCRIPT: &str = "00-pulseaudio-x11";
const AT_SPI_SCRIPT: &str = "00-at-spi";

/// The process groups to stop at exit. An array of atomics so the signal
/// handler can SIGTERM them without allocating or taking a lock.
const MAX_GROUPS: usize = 64;
static GROUPS: [AtomicI32; MAX_GROUPS] = [const { AtomicI32::new(0) }; MAX_GROUPS];
static STOP: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
/// Whether `00-xrdb` was started: it then supplies the distribution's own
/// `*customization` resource, so `settings.rs` must not add the hardcoded one
/// (after the first publish, which had it).
static XRDB_RAN: AtomicBool = AtomicBool::new(false);
/// Held by the tests that set [`XRDB_RAN`] or need it to stay as it is.
#[cfg(test)]
pub static XRDB_TEST: Mutex<()> = Mutex::new(());
/// A script has ended since [`take_ended`].
static ENDED: AtomicBool = AtomicBool::new(false);
/// The first XSETTINGS/RESOURCE_MANAGER publish on the engine display.
static PUBLISHED: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// One executable from an `Xwayland-session.d` directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Script {
    pub path: PathBuf,
    pub name: OsString,
}

/// The system config directories: `$XDG_CONFIG_DIRS`, else `/etc/xdg`.
fn system_config_dirs(xdg: Option<&OsStr>) -> Vec<PathBuf> {
    match xdg.filter(|v| !v.is_empty()) {
        Some(v) => env::split_paths(v)
            .filter(|p| !p.as_os_str().is_empty())
            .collect(),
        None => vec![PathBuf::from("/etc/xdg")],
    }
}

/// Whether a script is on the skip list (by file name).
fn skipped(name: &OsStr, mode: SessionScripts, a11ybus: bool) -> bool {
    match mode {
        SessionScripts::Off => true,
        SessionScripts::Default => name == PULSE_SCRIPT || (a11ybus && name == AT_SPI_SCRIPT),
        SessionScripts::All => a11ybus && name == AT_SPI_SCRIPT,
    }
}

/// The scripts to run, in gnome-settings-daemon's order.
fn discover(mode: SessionScripts, a11ybus: bool) -> Vec<Script> {
    if mode == SessionScripts::Off {
        return Vec::new();
    }
    discover_in(
        &system_config_dirs(env::var_os("XDG_CONFIG_DIRS").as_deref()),
        mode,
        a11ybus,
    )
}

/// [`discover`] over `dirs` (the testable part).
fn discover_in(dirs: &[PathBuf], mode: SessionScripts, a11ybus: bool) -> Vec<Script> {
    let mut out = Vec::new();
    if mode == SessionScripts::Off {
        return out;
    }
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir.join("Xwayland-session.d")) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort_by(|a, b| a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes()));
        for path in paths {
            // fs::metadata follows a symlink; a dangling one is skipped
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
            let Some(name) = path.file_name().map(OsStr::to_os_string) else {
                continue;
            };
            if skipped(&name, mode, a11ybus) {
                crate::vlog!(
                    "-showwindows: skipping Xwayland-session.d script {}",
                    name.to_string_lossy()
                );
                continue;
            }
            out.push(Script { path, name });
        }
    }
    out
}

fn record_group(pgid: i32) {
    for slot in &GROUPS {
        if slot
            .compare_exchange(0, pgid, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return;
        }
    }
}

fn forget_group(pgid: i32) {
    for slot in &GROUPS {
        let _ = slot.compare_exchange(pgid, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

fn group_alive(pgid: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks
    let r = unsafe { libc::kill(-pgid, 0) };
    r == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn kill_group(pgid: i32, signal: libc::c_int) {
    if pgid > 0 {
        // SAFETY: a negative pid sends to the process group
        unsafe { libc::kill(-pgid, signal) };
    }
}

/// The delay before a restart after `attempt` consecutive failed supervision
/// runs: 5 s, 10 s, 30 s, then every 60 s.
fn restart_delay(attempt: u32) -> Duration {
    Duration::from_secs(match attempt {
        0 => 5,
        1 => 10,
        2 => 30,
        _ => 60,
    })
}

/// Whether ibus-x11 should be started again: it ran, its group has no live
/// member, and the session's address file is still mirrored for this display.
fn should_restart(included: bool, alive: bool, mirror_exists: bool) -> bool {
    included && !alive && mirror_exists
}

/// One run's scripts, on the sessiond thread.
struct Runner {
    display: u32,
    xauthority: Option<PathBuf>,
    verbose: bool,
    limit: Duration,
    groups: Vec<i32>,
}

impl Runner {
    fn new(display: u32, xauthority: Option<PathBuf>, verbose: bool, limit: Duration) -> Runner {
        Runner {
            display,
            xauthority,
            verbose,
            limit,
            groups: Vec::new(),
        }
    }

    /// Starts one script and waits for it, killing it at the limit. `Some` is
    /// the script's process group; `None` means it could not be started.
    fn run_one(&mut self, script: &Script) -> Option<i32> {
        if STOP.load(Ordering::Acquire) {
            return None;
        }
        let mut cmd = Command::new(&script.path);
        crate::childenv::on_display(&mut cmd, self.display);
        if let Some(auth) = &self.xauthority {
            cmd.env("XAUTHORITY", auth);
        }
        cmd.stdin(Stdio::null()).process_group(0);
        if self.verbose {
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        } else {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
        // ETXTBSY: a script still open for writing in a process that is
        // between fork and exec (a script just written, while another thread
        // spawns): it clears at once, so try again a few times
        let mut spawned = cmd.spawn();
        for _ in 0..10 {
            match &spawned {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    spawned = cmd.spawn();
                }
                _ => break,
            }
        }
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                crate::warning!(
                    "-showwindows: can't run Xwayland-session.d script {}: {e}",
                    script.path.display()
                );
                return None;
            }
        };
        let pgid = child.id() as i32;
        self.groups.push(pgid);
        record_group(pgid);
        crate::vlog!(
            "-showwindows: running Xwayland-session.d script {}",
            script.path.display()
        );

        let stop = Arc::new(AtomicBool::new(false));
        let readers = if self.verbose {
            let name = script.name.to_string_lossy().into_owned();
            [
                child
                    .stdout
                    .take()
                    .and_then(|s| spawn_reader(s, name.clone(), stop.clone())),
                child
                    .stderr
                    .take()
                    .and_then(|s| spawn_reader(s, name, stop.clone())),
            ]
        } else {
            [None, None]
        };

        let deadline = Instant::now() + self.limit;
        let mut timed_out = false;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(e) => {
                    crate::warning!(
                        "-showwindows: can't wait for Xwayland-session.d script {}: {e}",
                        script.path.display()
                    );
                    break;
                }
            }
            if Instant::now() >= deadline {
                timed_out = true;
                kill_group(pgid, libc::SIGKILL);
                let _ = child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !timed_out {
            let _ = child.wait();
        }
        stop.store(true, Ordering::Release);
        for reader in readers.into_iter().flatten() {
            let _ = reader.join();
        }
        if timed_out {
            crate::warning!(
                "-showwindows: Xwayland-session.d script {} did not finish in {:?}; killed it",
                script.path.display(),
                self.limit
            );
        }
        if !group_alive(pgid) {
            // nothing it started is left; do not SIGTERM a later process that
            // happens to take this group id
            forget_group(pgid);
        }
        Some(pgid)
    }

    #[cfg(test)]
    fn terminate(&self) {
        for &pgid in &self.groups {
            if group_alive(pgid) {
                kill_group(pgid, libc::SIGTERM);
            }
        }
    }
}

/// Copies a script's output to the bridge log with its name prefixed, until
/// `stop` or end of file. Non-blocking so the runner never waits on a daemon
/// that inherited the pipe.
fn spawn_reader(
    mut stream: impl Read + std::os::fd::AsRawFd + Send + 'static,
    name: String,
    stop: Arc<AtomicBool>,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("sessiond-log".into())
        .spawn(move || {
            let fd = stream.as_raw_fd();
            // SAFETY: flags of a pipe we own
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
            let mut line = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one pollfd we own
                let n = unsafe { libc::poll(&mut pfd, 1, 100) };
                if n <= 0 {
                    continue;
                }
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => {
                            flush_line(&name, &mut line);
                            return;
                        }
                        Ok(n) => {
                            line.extend_from_slice(&buf[..n]);
                            while let Some(pos) = line.iter().position(|&b| b == b'\n') {
                                let bytes: Vec<u8> = line.drain(..=pos).collect();
                                let text = String::from_utf8_lossy(&bytes[..bytes.len() - 1]);
                                crate::log!("Xwayland-session.d {name}: {text}");
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => return,
                    }
                }
            }
            flush_line(&name, &mut line);
        })
        .ok()
}

fn flush_line(name: &str, line: &mut Vec<u8>) {
    if !line.is_empty() {
        let text = String::from_utf8_lossy(line);
        crate::log!("Xwayland-session.d {name}: {text}");
        line.clear();
    }
}

fn wait_for_publish() {
    let (lock, cv) = &PUBLISHED;
    let mut published = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*published && !STOP.load(Ordering::Acquire) {
        let (next, _) = cv
            .wait_timeout(published, Duration::from_millis(200))
            .unwrap_or_else(|e| e.into_inner());
        published = next;
    }
}

/// Called by `settings.rs` after the first XSETTINGS/RESOURCE_MANAGER publish.
pub fn published() {
    let (lock, cv) = &PUBLISHED;
    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !*done {
        *done = true;
        cv.notify_all();
    }
}

/// Whether a script has ended since the last call. What it asked of the X
/// server is done by then (`xrdb` closes its display before it exits).
pub fn take_ended() -> bool {
    ENDED.swap(false, Ordering::AcqRel)
}

/// Whether `00-xrdb` was started (it supplies `*customization` itself).
pub fn xrdb_ran() -> bool {
    XRDB_RAN.load(Ordering::Acquire)
}

/// Runs the distribution's scripts for a fresh engine display, on a thread of
/// its own, once the settings manager has published. `mode` is
/// `-sessionscripts`; `a11ybus` is `-a11ybus`; `xauthority` is what the
/// bridge's children get when the engine needs one.
pub fn start(
    mode: SessionScripts,
    display: u32,
    xauthority: Option<&Path>,
    a11ybus: bool,
    verbose: bool,
) {
    if mode == SessionScripts::Off {
        return;
    }
    let scripts = discover(mode, a11ybus);
    if scripts.is_empty() {
        crate::vlog!("-showwindows: no Xwayland-session.d scripts to run");
        return;
    }
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let xauthority = xauthority.map(Path::to_path_buf);
    let spawned = thread::Builder::new()
        .name("xwayland-sessiond".into())
        .spawn(move || {
            wait_for_publish();
            if STOP.load(Ordering::Acquire) {
                return;
            }
            let mut runner = Runner::new(display, xauthority, verbose, SCRIPT_LIMIT);
            let ibus = run_all(&mut runner, &scripts, || {
                ENDED.store(true, Ordering::Release);
                crate::xvfb::wmfacts::signal();
            });
            if let Some((script, group)) = ibus {
                supervise(&mut runner, &script, group);
            } else {
                while !STOP.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_secs(1));
                }
            }
        });
    if let Err(e) = spawned {
        crate::warning!("-showwindows: can't start the Xwayland-session.d thread: {e}");
    }
}

/// Runs `scripts` one at a time and calls `ended` after each, before the next
/// one starts. Returns `10-ibus-x11`, if it is one of them, and its group.
fn run_all(
    runner: &mut Runner,
    scripts: &[Script],
    ended: impl Fn(),
) -> Option<(Script, Option<i32>)> {
    let mut ibus = None;
    for script in scripts {
        if STOP.load(Ordering::Acquire) {
            break;
        }
        if script.name == XRDB_SCRIPT {
            XRDB_RAN.store(true, Ordering::Release);
        }
        let group = runner.run_one(script);
        ended();
        if script.name == IBUS_SCRIPT {
            ibus = Some((script.clone(), group));
        }
    }
    ibus
}

/// Restarts `10-ibus-x11` when its daemon (and so its process group) goes while
/// the session's IBus address file is still mirrored for this display.
fn supervise(runner: &mut Runner, script: &Script, mut group: Option<i32>) {
    let mut attempt = 0u32;
    let mut next: Option<Instant> = None;
    while !STOP.load(Ordering::Acquire) {
        for _ in 0..(SUPERVISE_INTERVAL.as_millis() / 100) {
            if STOP.load(Ordering::Acquire) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let alive = group.is_some_and(group_alive);
        let mirror = crate::xvfb::ime::mirror_exists();
        if !should_restart(true, alive, mirror) {
            if alive {
                attempt = 0;
            }
            next = None;
            continue;
        }
        let due = *next.get_or_insert_with(|| Instant::now() + restart_delay(attempt));
        if Instant::now() < due {
            continue;
        }
        crate::vlog!(
            "-showwindows: {} is gone while the IBus address file is mirrored; running it again",
            script.name.to_string_lossy()
        );
        group = runner.run_one(script);
        attempt = attempt.saturating_add(1);
        next = None;
    }
}

/// SIGTERMs every recorded script process group (async-signal-safe: only the
/// atomics and `kill`). Called at bridge exit.
pub fn withdraw() {
    STOP.store(true, Ordering::Release);
    for slot in &GROUPS {
        let pgid = slot.swap(0, Ordering::AcqRel);
        if pgid > 0 && group_alive(pgid) {
            kill_group(pgid, libc::SIGTERM);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;

    fn temp(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("xwlbridge-sessiond-{name}-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn script(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    /// A process is gone once it is no longer there, or is left a zombie (in
    /// this sandbox PID 1 does not reap an orphan promptly).
    fn process_gone(pid: i32) -> bool {
        let Ok(stat) = fs::read(format!("/proc/{pid}/stat")) else {
            return true;
        };
        let state = stat
            .iter()
            .rposition(|&b| b == b')')
            .and_then(|i| stat.get(i + 2))
            .copied();
        state == Some(b'Z')
    }

    fn names(dirs: &[PathBuf], mode: SessionScripts, a11ybus: bool) -> Vec<String> {
        discover_in(dirs, mode, a11ybus)
            .into_iter()
            .map(|s| s.name.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn discovery_is_sorted_per_directory_and_skips_non_scripts() {
        use std::os::unix::fs::symlink;
        let a = temp("discover-a");
        let b = temp("discover-b");
        let da = a.join("Xwayland-session.d");
        let db = b.join("Xwayland-session.d");
        fs::create_dir_all(&da).unwrap();
        fs::create_dir_all(&db).unwrap();
        script(&da.join("b"), "true");
        script(&da.join("a"), "true");
        script(&da.join("z"), "true");
        fs::set_permissions(da.join("z"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::create_dir_all(da.join("directory")).unwrap();
        symlink(da.join("missing"), da.join("dangling")).unwrap();
        symlink("a", da.join("link")).unwrap();
        script(&db.join("0"), "true");

        assert_eq!(
            names(&[a.clone(), b.clone()], SessionScripts::All, false),
            ["a", "b", "link", "0"]
        );
        fs::remove_dir_all(&a).unwrap();
        fs::remove_dir_all(&b).unwrap();
    }

    #[test]
    fn skip_list_follows_the_setting_and_a11ybus() {
        let root = temp("skip");
        let dir = root.join("Xwayland-session.d");
        fs::create_dir_all(&dir).unwrap();
        for name in [PULSE_SCRIPT, AT_SPI_SCRIPT, XRDB_SCRIPT, IBUS_SCRIPT] {
            script(&dir.join(name), "true");
        }
        let dirs = [root.clone()];
        assert_eq!(
            names(&dirs, SessionScripts::Default, false),
            [AT_SPI_SCRIPT, XRDB_SCRIPT, IBUS_SCRIPT]
        );
        assert_eq!(
            names(&dirs, SessionScripts::Default, true),
            [XRDB_SCRIPT, IBUS_SCRIPT]
        );
        assert_eq!(
            names(&dirs, SessionScripts::All, false),
            [AT_SPI_SCRIPT, PULSE_SCRIPT, XRDB_SCRIPT, IBUS_SCRIPT]
        );
        assert_eq!(
            names(&dirs, SessionScripts::All, true),
            [PULSE_SCRIPT, XRDB_SCRIPT, IBUS_SCRIPT]
        );
        assert!(names(&dirs, SessionScripts::Off, false).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn runner_uses_the_engine_environment_and_keeps_order() {
        let root = temp("runner-env");
        let first = root.join("first");
        let second = root.join("second");
        let out = root.join("out");
        script(
            &first,
            &format!(
                "sleep 0.2\nprintf '%s\\n' \"$DISPLAY\" > '{}'\n\
                 if [ \"${{WAYLAND_DISPLAY+x}}\" = x ]; then printf 'set\\n'; \
                 else printf 'unset\\n'; fi >> '{}'\nprintf 'one\\n' >> '{}.order'",
                out.display(),
                out.display(),
                out.display()
            ),
        );
        script(
            &second,
            &format!("printf 'two\\n' >> '{}.order'", out.display()),
        );
        let mut runner = Runner::new(42, None, false, Duration::from_secs(5));
        assert!(
            runner
                .run_one(&Script {
                    path: first.clone(),
                    name: OsString::from("first"),
                })
                .is_some()
        );
        assert!(
            runner
                .run_one(&Script {
                    path: second.clone(),
                    name: OsString::from("second"),
                })
                .is_some()
        );
        assert_eq!(
            fs::read_to_string(&out).unwrap(),
            ":42\nunset\n",
            "DISPLAY and no WAYLAND_DISPLAY"
        );
        assert_eq!(
            fs::read_to_string(root.join("out.order")).unwrap(),
            "one\ntwo\n",
            "one at a time, in order"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn each_end_is_told_after_the_script_and_before_the_next_starts() {
        let _one = XRDB_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let root = temp("run-all");
        let out = root.join("out");
        let scripts = [XRDB_SCRIPT, IBUS_SCRIPT].map(|name| {
            let path = root.join(name);
            // (it has begun; it ends once it is let go)
            script(
                &path,
                &format!(
                    "echo begins >> '{0}'\nwhile [ ! -e '{0}.go' ]; do sleep 0.02; done\n\
                     sleep 0.1\necho ends >> '{0}'",
                    out.display()
                ),
            );
            Script {
                path,
                name: name.into(),
            }
        });
        let text = || fs::read_to_string(&out).unwrap_or_default();
        let told = Mutex::new(Vec::new());
        let ibus = thread::scope(|s| {
            s.spawn(|| {
                while text().is_empty() {
                    thread::sleep(Duration::from_millis(5));
                }
                // a publish while 00-xrdb runs must not put the hardcoded
                // *customization over the user's
                let ran = xrdb_ran();
                fs::write(root.join("out.go"), "").unwrap();
                assert!(ran, "00-xrdb runs");
            });
            let mut runner = Runner::new(42, None, false, Duration::from_secs(20));
            run_all(&mut runner, &scripts, || told.lock().unwrap().push(text()))
        });
        assert_eq!(
            *told.lock().unwrap(),
            ["begins\nends\n", "begins\nends\nbegins\nends\n"]
        );
        assert_eq!(ibus.unwrap().0.name, IBUS_SCRIPT);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn runner_kills_a_script_at_the_limit_and_runs_the_next() {
        let root = temp("runner-limit");
        let slow = root.join("slow");
        let next = root.join("next");
        let out = root.join("out");
        script(
            &slow,
            &format!("sleep 30\nprintf 'slow\\n' > '{}'", out.display()),
        );
        script(&next, &format!("printf 'next\\n' > '{}'", out.display()));
        let mut runner = Runner::new(42, None, false, Duration::from_millis(300));
        let start = Instant::now();
        assert!(
            runner
                .run_one(&Script {
                    path: slow,
                    name: OsString::from("slow"),
                })
                .is_some()
        );
        assert!(
            runner
                .run_one(&Script {
                    path: next,
                    name: OsString::from("next"),
                })
                .is_some()
        );
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(fs::read_to_string(&out).unwrap(), "next\n");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn exit_cleanup_terminates_a_backgrounded_group() {
        let root = temp("runner-group");
        let dir = root.join("Xwayland-session.d");
        fs::create_dir_all(&dir).unwrap();
        let pidfile = root.join("sleep.pid");
        let s = dir.join("background");
        script(
            &s,
            &format!("sleep 300 &\necho $! > '{}'\n", pidfile.display()),
        );
        let mut runner = Runner::new(42, None, false, Duration::from_secs(5));
        assert!(
            runner
                .run_one(&Script {
                    path: s,
                    name: OsString::from("background"),
                })
                .is_some()
        );
        let pid: i32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let group = *runner.groups.last().unwrap();
        assert!(
            group_alive(group),
            "the backgrounded sleep keeps the script's process group alive"
        );
        runner.terminate();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !process_gone(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            process_gone(pid),
            "the exit cleanup left the backgrounded sleep running"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn supervision_backoff_and_mirror_condition() {
        assert_eq!(restart_delay(0), Duration::from_secs(5));
        assert_eq!(restart_delay(1), Duration::from_secs(10));
        assert_eq!(restart_delay(2), Duration::from_secs(30));
        assert_eq!(restart_delay(3), Duration::from_secs(60));
        assert_eq!(restart_delay(4), Duration::from_secs(60));
        assert!(
            should_restart(true, false, true),
            "dead group, mirror present"
        );
        assert!(!should_restart(true, true, true), "group still alive");
        assert!(!should_restart(true, false, false), "no mirror file");
        assert!(!should_restart(false, false, true), "ibus-x11 not run");
    }
}
