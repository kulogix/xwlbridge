//! The session's IBus daemon for X clients on the engine display
//! (`-showwindows`): an address file the bridge keeps, mirroring the live
//! session one.
//!
//! libibus names the address file after the display a program is on:
//! `<machine-id>-<host>-<display>`, with `WAYLAND_DISPLAY` used verbatim (an
//! absolute socket path too: the name then nests below the bus directory, as
//! libibus 1.5.34's `ibus_get_socket_path` gives it) and otherwise the X
//! display number. A
//! client on our display `:N` (the bridge removes `WAYLAND_DISPLAY` from its
//! children) therefore looks for `<machine-id>-unix-N`, which no ibus-daemon
//! writes. With `-showwindows` the bridge mirrors the session's file there, so
//! GTK, Qt and SDL clients reach the session's daemon, its engines (Anthy,
//! Pinyin, Hangul, m17n, typing-booster, the emoji picker), its compose file
//! and GNOME Shell's candidate popup, without any environment change. (The
//! XIM path, `ibus-x11` for Xt/Motif/Tk/Java apps, comes from the
//! Xwayland-session.d scripts in `sessiond.rs`.)
//!
//! The mirror names itself in its first line (`# xwlbridge <pid> <start>`,
//! which ibus's parsers skip like any `#` comment) so that another bridge, or
//! an ibus-daemon the user started on `:N`, is never overwritten or removed:
//! only an absent file, our own, a stale one of ours, or one naming a dead
//! `IBUS_DAEMON_PID` is written. The file is replaced with tmp + rename, and
//! a watcher follows the session file across an ibus-daemon restart (inotify,
//! or polling where inotify instances are used up). It is removed at exit, and
//! only while it is still ours.

use std::env;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::thread;
use std::time::Duration;

/// Our marker, the mirror's first line, kept for the signal handler.
static MARKER: AtomicPtr<libc::c_char> = AtomicPtr::new(ptr::null_mut());
/// The mirror file, likewise.
static PATH: AtomicPtr<libc::c_char> = AtomicPtr::new(ptr::null_mut());
/// Set when the process lets go of the mirror (the watcher must not write it
/// after `withdraw`).
static STOP: AtomicPtr<AtomicBool> = AtomicPtr::new(ptr::null_mut());

/// The address file of a display: what libibus calls
/// `$XDG_CONFIG_HOME/ibus/bus/<machine-id>-<host>-<display>`.
fn address_name(machine_id: &str, host: &str, display: &str) -> String {
    format!("{machine_id}-{host}-{display}")
}

/// The first line of `/etc/machine-id` (or dbus's copy), without its newline.
fn first_line(bytes: &[u8]) -> Option<String> {
    let line = bytes.split(|&b| b == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

fn machine_id() -> Option<String> {
    ["/etc/machine-id", "/var/lib/dbus/machine-id"]
        .iter()
        .find_map(|p| first_line(&fs::read(p).ok()?))
}

/// libibus's config directory: an absolute `XDG_CONFIG_HOME`, else
/// `$HOME/.config`.
fn config_home() -> Option<PathBuf> {
    config_home_for(
        env::var_os("XDG_CONFIG_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

fn config_home_for(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(x) = xdg
        && !x.is_empty()
        && Path::new(x).is_absolute()
    {
        return Some(PathBuf::from(x));
    }
    home.filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".config"))
}

/// The display number libibus uses from `$DISPLAY` (`:20` and `:20.0` -> 20).
#[cfg(test)]
fn display_number(display: &str) -> Option<String> {
    crate::childenv::parse_display(display).map(|n| n.to_string())
}

/// The session address file: `WAYLAND_DISPLAY` (a name such as wayland-0, or
/// an absolute socket path) is the display part of the file name in `bus`.
fn source_file(bus: &Path, machine_id: &str, wayland: &OsStr) -> PathBuf {
    // libibus uses WAYLAND_DISPLAY verbatim as the display part of the file
    // name, an absolute socket path included (g_build_filename then nests
    // it below the bus directory): never the socket itself
    let mut name = OsString::from(address_name(machine_id, "unix", ""));
    name.push(wayland);
    bus.join(name)
}

/// The file a client on our display `:N` looks for.
fn target_file(bus: &Path, machine_id: &str, display: u32) -> PathBuf {
    bus.join(address_name(machine_id, "unix", &display.to_string()))
}

fn marker_line(pid: i32, start: u64) -> String {
    format!("# xwlbridge {pid} {start}\n")
}

/// Our marker in a file, if its first line is one.
fn marker_of(text: &[u8]) -> Option<(i32, u64)> {
    let line = std::str::from_utf8(text.split(|&b| b == b'\n').next()?).ok()?;
    let rest = line.strip_prefix("# xwlbridge ")?;
    let mut words = rest.split_whitespace();
    let pid = words.next()?.parse().ok()?;
    let start = words.next()?.parse().ok()?;
    Some((pid, start))
}

/// `IBUS_DAEMON_PID` from an address file, skipping `#` comments.
fn daemon_pid(text: &[u8]) -> Option<i32> {
    text.split(|&b| b == b'\n')
        .filter(|l| !l.starts_with(b"#"))
        .find_map(|l| l.strip_prefix(b"IBUS_DAEMON_PID="))
        .and_then(|v| std::str::from_utf8(v).ok()?.trim().parse().ok())
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// A process's start time (clock ticks since boot, `/proc/PID/stat` field 22),
/// as `childenv` uses it: with the pid it names one process, not a reused pid.
fn start_time(pid: i32) -> Option<u64> {
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.iter().rposition(|&b| b == b')')? + 1..];
    let field = rest
        .split(|b| b.is_ascii_whitespace())
        .filter(|f| !f.is_empty())
        .nth(19)?;
    std::str::from_utf8(field).ok()?.parse().ok()
}

/// A mark of a bridge that is gone (its pid is dead, or now names another
/// process): the mirror may be replaced and is removed at start.
fn stale_marker(text: &[u8], alive: impl Fn(i32) -> bool) -> bool {
    let Some((pid, start)) = marker_of(text) else {
        return false;
    };
    match start_time(pid) {
        Some(now) => now != start,
        None => !alive(pid),
    }
}

/// Whether the mirror may be written over `existing`: it is absent, ours, a
/// stale one of ours, or names a dead ibus-daemon. A live foreign file (the
/// user's own ibus-daemon on `:N`, another bridge's) is never touched.
fn may_write(
    existing: Option<&[u8]>,
    pid: i32,
    start: u64,
    alive: impl Fn(i32) -> bool + Copy,
) -> bool {
    let Some(text) = existing else {
        return true;
    };
    if marker_of(text) == Some((pid, start)) {
        return true;
    }
    if stale_marker(text, alive) {
        return true;
    }
    daemon_pid(text).is_some_and(|p| !alive(p))
}

/// Our marker line, then the source file exactly as ibus wrote it.
fn content(marker: &str, source: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(marker.len() + source.len());
    out.extend_from_slice(marker.as_bytes());
    out.extend_from_slice(source);
    out
}

fn write_atomic(path: &Path, text: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.{}",
        path.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default(),
        process::id()
    ));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

/// One source file mirrored to one target.
struct Mirror {
    source: PathBuf,
    target: PathBuf,
    marker: Vec<u8>,
    pid: i32,
    start: u64,
}

impl Mirror {
    fn sync(&self) -> io::Result<bool> {
        let source = match fs::read(&self.source) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let existing = fs::read(&self.target).ok();
        if !may_write(existing.as_deref(), self.pid, self.start, alive) {
            return Ok(false);
        }
        write_atomic(
            &self.target,
            &content(&String::from_utf8_lossy(&self.marker), &source),
        )?;
        Ok(true)
    }
}

/// Removes a mirror left by a bridge that is gone, before we write ours.
fn remove_stale(path: &Path) {
    let Ok(text) = fs::read(path) else {
        return;
    };
    if stale_marker(&text, alive) {
        let _ = fs::remove_file(path);
    }
}

/// Starts mirroring the session's IBus address file for display `display`
/// (with `-showwindows`; `wayland` is the `WAYLAND_DISPLAY` the bridge saw at
/// start). Without one, or without an address file, nothing is written.
pub fn start(wayland: Option<&OsStr>, display: u32) {
    let Some(wayland) = wayland.filter(|w| !w.is_empty()) else {
        crate::vlog!("-showwindows: no WAYLAND_DISPLAY; X apps will not reach IBus");
        return;
    };
    let Some(id) = machine_id() else {
        crate::vlog!("-showwindows: no machine-id; X apps will not reach IBus");
        return;
    };
    let Some(config) = config_home() else {
        crate::vlog!("-showwindows: no config directory; X apps will not reach IBus");
        return;
    };
    let bus = config.join("ibus").join("bus");
    let source = source_file(&bus, &id, wayland);
    let target = target_file(&bus, &id, display);
    if source == target {
        crate::vlog!(
            "-showwindows: the IBus address file {} is already the engine display's",
            target.display()
        );
        return;
    }
    remove_stale(&target);

    let pid = process::id() as i32;
    let start = start_time(pid).unwrap_or(0);
    let marker = marker_line(pid, start);
    let mirror = Mirror {
        source: source.clone(),
        target: target.clone(),
        marker: marker.clone().into_bytes(),
        pid,
        start,
    };
    match mirror.sync() {
        Ok(true) => crate::vlog!(
            "-showwindows: IBus address file {} mirrored to {}",
            source.display(),
            target.display()
        ),
        Ok(false) => crate::vlog!(
            "-showwindows: IBus address file {} not mirrored to {}: {}",
            source.display(),
            target.display(),
            if source.exists() {
                "a live address file of the user's own is there"
            } else {
                "waiting for the source file"
            }
        ),
        Err(e) => crate::warning!(
            "-showwindows: can't mirror the IBus address file {} to {}: {e}",
            source.display(),
            target.display()
        ),
    }

    if let Ok(c) = CString::new(target.as_os_str().as_bytes()) {
        replace_global(&MARKER, CString::new(marker).ok().map(CString::into_raw));
        replace_global(&PATH, Some(c.into_raw()));
    }
    let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    STOP.store(std::ptr::from_ref(stop).cast_mut(), Ordering::Release);
    let source_name = source.file_name().map(|n| n.to_os_string());
    let dir = source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    if let (Some(dir), Some(name)) = (dir, source_name) {
        thread::Builder::new()
            .name("ibus-mirror".into())
            .spawn(move || watch(mirror, dir, name, stop))
            .map(|_| ())
            .unwrap_or_else(|e| {
                crate::warning!("-showwindows: can't watch IBus address file: {e}")
            });
    }
}

fn replace_global(slot: &AtomicPtr<libc::c_char>, value: Option<*mut libc::c_char>) {
    let old = slot.swap(value.unwrap_or(ptr::null_mut()), Ordering::AcqRel);
    if !old.is_null() {
        // SAFETY: from CString::into_raw in this function
        drop(unsafe { CString::from_raw(old) });
    }
}

/// Watches `dir` for a change of `name` (an ibus-daemon restart replaces the
/// file) and rewrites the mirror. If the directory is not there yet it is
/// retried for five minutes, then given up.
fn watch(mirror: Mirror, dir: PathBuf, name: OsString, stop: &'static AtomicBool) {
    watch_with(mirror, dir, name, stop, true);
}

/// `watch` with the inotify way controllable, so that the polling fallback can
/// be tested without using up inotify instances.
fn watch_with(
    mirror: Mirror,
    dir: PathBuf,
    name: OsString,
    stop: &'static AtomicBool,
    inotify: bool,
) {
    // The first copy never depends on inotify: write it before the watch is set
    // up (the source may only appear later; polling then writes it). The stat
    // is taken first so that a change racing the write is still followed.
    let initial = source_stat(&dir.join(&name));
    let _ = mirror.sync();
    if inotify {
        match watch_inotify(&mirror, &dir, &name, stop) {
            Ok(()) => return,
            Err(e) => crate::warning!(
                "-showwindows: following IBus restarts by polling: inotify unavailable ({e})"
            ),
        }
    }
    watch_poll(&mirror, &dir, &name, stop, initial);
}

/// Watches with inotify, as long as the kernel gives us an instance and a
/// watch. Returns the error that made us fall back to polling.
fn watch_inotify(
    mirror: &Mirror,
    dir: &Path,
    name: &OsStr,
    stop: &'static AtomicBool,
) -> io::Result<()> {
    const IN_CLOSE_WRITE: u32 = libc::IN_CLOSE_WRITE;
    const IN_MOVED_TO: u32 = libc::IN_MOVED_TO;
    const IN_DELETE: u32 = libc::IN_DELETE;
    const IN_CREATE: u32 = libc::IN_CREATE;
    let mask = IN_CLOSE_WRITE | IN_MOVED_TO | IN_DELETE | IN_CREATE;
    // SAFETY: flags only
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let c_dir = match CString::new(dir.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => {
            // SAFETY: ours
            unsafe { libc::close(fd) };
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the path has a NUL",
            ));
        }
    };
    let mut wd = -1;
    let mut tries = 0u32;
    let result = loop {
        if stop.load(Ordering::Acquire) {
            break Ok(());
        }
        if wd < 0 {
            // SAFETY: a C path and flags
            wd = unsafe { libc::inotify_add_watch(fd, c_dir.as_ptr(), mask) };
            if wd < 0 {
                let e = io::Error::last_os_error();
                // A directory that is not there yet is worth retrying; any
                // other failure (EMFILE, ENOSPC, ...) means polling.
                if !matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENOTDIR)) {
                    break Err(e);
                }
                tries += 1;
                if tries > 150 {
                    crate::vlog!(
                        "-showwindows: {} did not appear; the IBus mirror will not follow restarts",
                        dir.display()
                    );
                    break Ok(());
                }
                for _ in 0..20 {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
            tries = 0;
            let _ = mirror.sync();
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd
        let n = unsafe { libc::poll(&mut pfd, 1, 500) };
        if n <= 0 {
            continue;
        }
        let mut buf = [0u8; 4096];
        // SAFETY: a buffer we own
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            continue;
        }
        let n = n as usize;
        let mut off = 0;
        let mut matched = false;
        while off + 16 <= n {
            let event = &buf[off..];
            let mask = u32::from_ne_bytes(event[4..8].try_into().unwrap());
            let len = u32::from_ne_bytes(event[12..16].try_into().unwrap()) as usize;
            off += 16;
            if off + len > n {
                break;
            }
            let event_name = &buf[off..off + len];
            off += len;
            if mask & libc::IN_IGNORED != 0 {
                wd = -1;
            }
            let event_name = event_name.split(|&b| b == 0).next().unwrap_or_default();
            if event_name == name.as_bytes() {
                matched = true;
            }
        }
        if matched {
            let _ = mirror.sync();
        }
    };
    // SAFETY: ours
    unsafe { libc::close(fd) };
    result
}

/// What a source file's stat says about it: inode, size and modification time
/// with nanoseconds (a tmp + rename changes the inode, a rewrite the times).
type SourceStat = (u64, u64, i64, i64);

fn source_stat(path: &Path) -> Option<SourceStat> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path).ok()?;
    Some((m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
}

/// Sleeps up to `total`, waking at most every 100 ms to see `stop`.
fn sleep_until_stopped(stop: &AtomicBool, total: Duration) {
    let step = Duration::from_millis(100);
    let mut left = total;
    while !left.is_zero() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let now = left.min(step);
        thread::sleep(now);
        left -= now;
    }
}

/// Follows `name` without inotify: every second, stat the source and rewrite
/// the mirror when it appeared, disappeared or changed. If the directory is not
/// there yet it is retried for five minutes, then given up.
fn watch_poll(
    mirror: &Mirror,
    dir: &Path,
    name: &OsStr,
    stop: &'static AtomicBool,
    initial: Option<SourceStat>,
) {
    let path = dir.join(name);
    // The first copy was written before the watch started: follow changes from
    // the stat that was taken then. The inotify path answers a DELETE with the
    // same sync (which leaves the mirror in place when the source is gone).
    let mut last = initial;
    let mut tries = 0u32;
    while !stop.load(Ordering::Acquire) {
        let stat = source_stat(&path);
        if stat != last {
            let _ = mirror.sync();
            last = stat;
        }
        let wait = if dir.exists() {
            tries = 0;
            Duration::from_secs(1)
        } else {
            tries += 1;
            if tries > 150 {
                crate::vlog!(
                    "-showwindows: {} did not appear; the IBus mirror will not follow restarts",
                    dir.display()
                );
                break;
            }
            Duration::from_secs(2)
        };
        sleep_until_stopped(stop, wait);
    }
}

/// Whether the mirror target file (this display's IBus address file) exists:
/// the sessiond runner restarts `10-ibus-x11` only while it is still mirrored.
pub fn mirror_exists() -> bool {
    let p = PATH.load(Ordering::Acquire);
    if p.is_null() {
        return false;
    }
    // SAFETY: a leaked C string from start, never freed while set
    let path = unsafe { CStr::from_ptr(p) };
    Path::new(OsStr::from_bytes(path.to_bytes())).exists()
}

/// Removes the mirror at exit, only while its first line is still ours.
/// Async-signal-safe: no allocation, only open/read/close/unlink, as
/// `childenv::withdraw`.
pub fn withdraw() {
    let stop = STOP.load(Ordering::Acquire);
    if !stop.is_null() {
        // SAFETY: a leaked AtomicBool from start
        unsafe { &*stop }.store(true, Ordering::Release);
    }
    let p = PATH.load(Ordering::Acquire);
    let marker = MARKER.load(Ordering::Acquire);
    if p.is_null() || marker.is_null() {
        return;
    }
    let mut buf = [0u8; 128];
    // SAFETY: leaked C strings, local buffer
    unsafe {
        let fd = libc::open(p, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW);
        if fd < 0 {
            return;
        }
        let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
        libc::close(fd);
        if n <= 0 {
            return;
        }
        let n = n as usize;
        let len = libc::strlen(marker);
        if n < len || std::slice::from_raw_parts(marker.cast::<u8>(), len) != &buf[..len] {
            return;
        }
        libc::unlink(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::childenv::parse_display;

    fn temp(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("xwlbridge-ime-{name}-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dead_pid() -> i32 {
        let mut pid = 2_000_000;
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            pid += 1;
        }
        pid
    }

    fn source_text(address: &str) -> String {
        format!(
            "# ibus address\nIBUS_ADDRESS={address}\nIBUS_DAEMON_PID={}\n",
            process::id()
        )
    }

    #[test]
    fn paths_follow_libibus() {
        assert_eq!(
            first_line(b"0123abcd\n").as_deref(),
            Some("0123abcd"),
            "the machine id's trailing newline is not part of it"
        );
        assert_eq!(first_line(b""), None);
        assert_eq!(address_name("0123abcd", "unix", "20"), "0123abcd-unix-20");
        let bus = Path::new("/home/u/.config/ibus/bus");
        assert_eq!(
            source_file(bus, "0123abcd", OsStr::new("wayland-0")),
            bus.join("0123abcd-unix-wayland-0")
        );
        // an absolute WAYLAND_DISPLAY goes into the name verbatim, as libibus
        // 1.5.34 has it (never the socket itself)
        assert_eq!(
            source_file(bus, "0123abcd", OsStr::new("/run/user/1000/wayland-0")),
            PathBuf::from("/home/u/.config/ibus/bus/0123abcd-unix-/run/user/1000/wayland-0")
        );
        assert_eq!(
            target_file(bus, "0123abcd", 20),
            bus.join("0123abcd-unix-20")
        );
        assert_eq!(display_number(":20").as_deref(), Some("20"));
        assert_eq!(display_number(":20.0").as_deref(), Some("20"));
        assert_eq!(
            display_number(":20"),
            parse_display(":20").map(|n| n.to_string())
        );
    }

    #[test]
    fn config_home_is_absolute_xdg_or_home() {
        // the test process's own environment is not changed (tests share it)
        assert_eq!(
            config_home_for(Some(OsStr::new("/tmp/xdg")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/tmp/xdg"))
        );
        assert_eq!(
            config_home_for(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.config"))
        );
        assert_eq!(
            config_home_for(Some(OsStr::new("relative")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.config"))
        );
        assert_eq!(config_home_for(None, None), None);
    }

    #[test]
    fn ownership_rules() {
        let me = process::id() as i32;
        let start = start_time(me).unwrap();
        let ours = marker_line(me, start).into_bytes();
        let other = marker_line(me.wrapping_add(1).max(1), start + 1).into_bytes();
        let dead = dead_pid();
        let foreign_live = format!("IBUS_ADDRESS=unix:path=/x\nIBUS_DAEMON_PID={me}\n");
        let foreign_dead = format!("IBUS_ADDRESS=unix:path=/x\nIBUS_DAEMON_PID={dead}\n");

        assert!(may_write(None, me, start, alive), "absent");
        assert!(may_write(Some(&ours), me, start, alive), "ours");
        assert!(
            may_write(Some(&other), me, start, alive),
            "a stale mirror of another bridge"
        );
        assert!(
            !may_write(Some(foreign_live.as_bytes()), me, start, alive),
            "a live foreign file"
        );
        assert!(
            may_write(Some(foreign_dead.as_bytes()), me, start, alive),
            "a foreign file naming a dead daemon"
        );
        assert!(
            !may_write(Some(b"# no marker\n"), me, start, alive),
            "unknown"
        );
    }

    #[test]
    fn absent_ours_and_foreign_files() {
        let dir = temp("ownership");
        let source = dir.join("source");
        let target = dir.join("target");
        let me = process::id() as i32;
        let start = start_time(me).unwrap();
        let mirror = Mirror {
            source: source.clone(),
            target: target.clone(),
            marker: marker_line(me, start).into_bytes(),
            pid: me,
            start,
        };
        fs::write(&source, source_text("unix:path=/run/ibus/a")).unwrap();

        // absent -> written
        assert!(mirror.sync().unwrap());
        assert!(fs::read(&target).unwrap().starts_with(&mirror.marker));

        // ours -> rewritten with the new source
        fs::write(&source, source_text("unix:path=/run/ibus/b")).unwrap();
        assert!(mirror.sync().unwrap());
        assert!(
            String::from_utf8(fs::read(&target).unwrap())
                .unwrap()
                .contains("/run/ibus/b")
        );

        // live foreign -> byte-identical
        let live = format!("IBUS_ADDRESS=unix:path=/run/ibus/foreign\nIBUS_DAEMON_PID={me}\n");
        fs::write(&target, &live).unwrap();
        assert!(!mirror.sync().unwrap());
        assert_eq!(fs::read(&target).unwrap(), live.as_bytes());

        // a dead daemon's file -> replaced
        let dead = format!(
            "IBUS_ADDRESS=unix:path=/run/ibus/dead\nIBUS_DAEMON_PID={}\n",
            dead_pid()
        );
        fs::write(&target, &dead).unwrap();
        assert!(mirror.sync().unwrap());
        assert_ne!(fs::read(&target).unwrap(), dead.as_bytes());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn content_is_marker_then_source_keys() {
        let source = source_text("unix:path=/run/user/1000/bus");
        let marker = marker_line(42, 7);
        let text = content(&marker, source.as_bytes());
        assert_eq!(
            std::str::from_utf8(&text).unwrap(),
            format!("{marker}{source}")
        );
        // libibus's parse: skip '#', KEY=VALUE
        let mut address = None;
        let mut pid = None;
        for line in text.split(|&b| b == b'\n').filter(|l| !l.starts_with(b"#")) {
            if let Some(v) = line.strip_prefix(b"IBUS_ADDRESS=") {
                address = std::str::from_utf8(v).ok().map(str::to_string);
            }
            if let Some(v) = line.strip_prefix(b"IBUS_DAEMON_PID=") {
                pid = std::str::from_utf8(v).ok().and_then(|v| v.parse().ok());
            }
        }
        assert_eq!(address.as_deref(), Some("unix:path=/run/user/1000/bus"));
        assert_eq!(pid, Some(process::id() as i32));
        assert_eq!(marker_of(&text), Some((42, 7)));
    }

    #[test]
    fn watcher_follows_source_replacement() {
        let dir = temp("watch");
        let source = dir.join("abc-unix-wayland-0");
        let target = dir.join("abc-unix-20");
        let me = process::id() as i32;
        let start = start_time(me).unwrap();
        fs::write(&source, source_text("unix:path=/run/ibus/old")).unwrap();
        let mirror = Mirror {
            source: source.clone(),
            target: target.clone(),
            marker: marker_line(me, start).into_bytes(),
            pid: me,
            start,
        };
        let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let name = source.file_name().unwrap().to_os_string();
        let watch_dir = dir.clone();
        let t = thread::spawn(move || watch(mirror, watch_dir, name, stop));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok(t) = fs::read(&target)
                && String::from_utf8_lossy(&t).contains("/run/ibus/old")
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            fs::read_to_string(&target)
                .unwrap()
                .contains("/run/ibus/old")
        );

        // ibus-daemon replaces the file: tmp + rename
        let tmp = dir.join(".source.tmp");
        fs::write(&tmp, source_text("unix:path=/run/ibus/new")).unwrap();
        fs::rename(&tmp, &source).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut seen = false;
        while std::time::Instant::now() < deadline {
            if fs::read_to_string(&target).is_ok_and(|t| t.contains("/run/ibus/new")) {
                seen = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(seen, "the watcher did not follow the source within 2 s");
        stop.store(true, Ordering::Release);
        t.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_follows_source_replacement_without_inotify() {
        let dir = temp("watch-poll");
        let source = dir.join("abc-unix-wayland-0");
        let target = dir.join("abc-unix-20");
        let me = process::id() as i32;
        let start = start_time(me).unwrap();
        fs::write(&source, source_text("unix:path=/run/ibus/old")).unwrap();
        let mirror = Mirror {
            source: source.clone(),
            target: target.clone(),
            marker: marker_line(me, start).into_bytes(),
            pid: me,
            start,
        };
        let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let name = source.file_name().unwrap().to_os_string();
        let watch_dir = dir.clone();
        let t = thread::spawn(move || watch_with(mirror, watch_dir, name, stop, false));

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if fs::read_to_string(&target).is_ok_and(|t| t.contains("/run/ibus/old")) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            fs::read_to_string(&target)
                .unwrap()
                .contains("/run/ibus/old")
        );

        // ibus-daemon replaces the file: tmp + rename
        let tmp = dir.join(".source.tmp");
        fs::write(&tmp, source_text("unix:path=/run/ibus/new")).unwrap();
        fs::rename(&tmp, &source).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut seen = false;
        while std::time::Instant::now() < deadline {
            if fs::read_to_string(&target).is_ok_and(|t| t.contains("/run/ibus/new")) {
                seen = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(seen, "polling did not follow the source within 3 s");
        stop.store(true, Ordering::Release);
        t.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn polling_writes_the_first_copy() {
        let dir = temp("poll-first");
        let source = dir.join("abc-unix-wayland-0");
        let target = dir.join("abc-unix-20");
        let me = process::id() as i32;
        let start = start_time(me).unwrap();
        fs::write(&source, source_text("unix:path=/run/ibus/first")).unwrap();
        let mirror = Mirror {
            source: source.clone(),
            target: target.clone(),
            marker: marker_line(me, start).into_bytes(),
            pid: me,
            start,
        };
        let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let name = source.file_name().unwrap().to_os_string();
        let watch_dir = dir.clone();
        let t = thread::spawn(move || watch_with(mirror, watch_dir, name, stop, false));

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut seen = false;
        while std::time::Instant::now() < deadline {
            if fs::read_to_string(&target).is_ok_and(|t| t.contains("/run/ibus/first")) {
                seen = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            seen,
            "the polling path did not write the first copy within 3 s"
        );
        stop.store(true, Ordering::Release);
        t.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn polling_follows_replacement_and_rewrite_in_place() {
        let dir = temp("poll-rewrite");
        let source = dir.join("abc-unix-wayland-0");
        let target = dir.join("abc-unix-20");
        let me = process::id() as i32;
        let start = start_time(me).unwrap();
        fs::write(&source, source_text("unix:path=/run/ibus/one")).unwrap();
        let mirror = Mirror {
            source: source.clone(),
            target: target.clone(),
            marker: marker_line(me, start).into_bytes(),
            pid: me,
            start,
        };
        let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let name = source.file_name().unwrap().to_os_string();
        let watch_dir = dir.clone();
        let t = thread::spawn(move || watch_with(mirror, watch_dir, name, stop, false));

        let wait_for = |needle: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                if fs::read_to_string(&target).is_ok_and(|t| t.contains(needle)) {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            false
        };
        assert!(wait_for("/run/ibus/one"), "the first copy was not written");

        // replacement: tmp + rename
        let tmp = dir.join(".source.tmp");
        fs::write(&tmp, source_text("unix:path=/run/ibus/two")).unwrap();
        fs::rename(&tmp, &source).unwrap();
        assert!(
            wait_for("/run/ibus/two"),
            "polling did not follow a replacement within 3 s"
        );

        // rewrite in place
        fs::write(&source, source_text("unix:path=/run/ibus/three-in-place")).unwrap();
        assert!(
            wait_for("/run/ibus/three-in-place"),
            "polling did not follow a rewrite in place within 3 s"
        );

        stop.store(true, Ordering::Release);
        t.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn withdraw_removes_only_ours() {
        let dir = temp("withdraw");
        let path = dir.join("abc-unix-20");
        let me = process::id() as i32;
        let start = start_time(me).unwrap();
        let marker = marker_line(me, start);
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let c_marker = CString::new(marker.as_str()).unwrap();
        let old_path = PATH.swap(c_path.into_raw(), Ordering::AcqRel);
        let old_marker = MARKER.swap(c_marker.into_raw(), Ordering::AcqRel);

        // replaced by a foreign file: left alone
        fs::write(&path, "IBUS_DAEMON_PID=1\n").unwrap();
        withdraw();
        assert!(path.exists(), "a foreign file was removed");

        // ours: removed
        fs::write(&path, content(&marker, b"IBUS_ADDRESS=unix:path=/x\n")).unwrap();
        withdraw();
        assert!(!path.exists(), "our mirror was left behind");

        let old = PATH.swap(old_path, Ordering::AcqRel);
        if !old.is_null() {
            drop(unsafe { CString::from_raw(old) });
        }
        let old = MARKER.swap(old_marker, Ordering::AcqRel);
        if !old.is_null() {
            drop(unsafe { CString::from_raw(old) });
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
