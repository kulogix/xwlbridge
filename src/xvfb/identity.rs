//! Which installed application an X window's `WM_CLASS` names, as GNOME
//! Shell's window tracker decides it (`shell-window-tracker.c`,
//! `get_app_from_window_wmclass`, and `shell-app-system.c`, GNOME Shell
//! 50.1): the app id a shown toplevel sends makes the shell attribute the
//! window to the same `.desktop` entry as on GNOME's own Xwayland.
//!
//! The lookup order is GNOME's, the first hit wins:
//! 1. the `WM_CLASS` instance against the installed apps' `StartupWMClass`;
//! 2. the `WM_CLASS` class against `StartupWMClass`;
//! 3. the instance against a desktop id (as is, then canonicalised, with the
//!    vendor prefixes);
//! 4. the class against a desktop id, the same way.
//!
//! On a Wayland window mutter copies the `xdg_toplevel` app id to both halves
//! of `WM_CLASS`, so the shell runs the same four steps on one string: the
//! bridge sends the `WM_CLASS` half that matched (the audit's decision D3),
//! not the desktop id, and the shell lands on the same entry.
//!
//! This module is pure; the reverse thread builds the index from its
//! environment (`from_env`) and [`DesktopIndex::is_stale`] says when a rebuild
//! is due.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::pngout;

/// A file larger than this is not a desktop entry the bridge reads (GLib
/// itself has no such limit; a real `.desktop` is a few KiB).
const MAX_FILE: u64 = 256 * 1024;

/// The vendor prefixes `lookup_heuristic_basename` tries, in GNOME Shell's
/// order.
const VENDOR_PREFIXES: [&str; 4] = ["gnome-", "fedora-", "mozilla-", "debian-"];

/// An installed application, as far as the shell's lookups need it.
#[derive(Clone, Copy, Debug)]
struct App {
    /// `should_show`: `NoDisplay` is not true, and the `OnlyShowIn` /
    /// `NotShowIn` test passes for the current desktops.
    should_show: bool,
}

/// The installed applications and GNOME Shell's `StartupWMClass` table,
/// built from the applications directories in GLib's precedence order.
#[derive(Clone, Debug, Default)]
pub struct DesktopIndex {
    /// The valid desktop ids, with what `should_show` decided.
    apps: HashMap<String, App>,
    /// `StartupWMClass` -> desktop id, with the shell's tie rules.
    startup: HashMap<String, String>,
    /// The current desktops (`XDG_CURRENT_DESKTOP`, ':'-separated).
    desktops: Vec<String>,
    /// The executable search path (`PATH`), for `TryExec`.
    path: Vec<PathBuf>,
    /// Each applications directory and whether it existed at the build.
    roots: Vec<(PathBuf, bool)>,
    /// Every directory scanned (the roots and the subdirectories walked),
    /// with its modification time at the build; `None` when it was missing.
    watched: Vec<(PathBuf, Option<SystemTime>)>,
}

impl DesktopIndex {
    /// Builds the index from `applications` directories in precedence order,
    /// the current desktops and the executable search path.
    pub fn new(applications: Vec<PathBuf>, desktops: Vec<String>, path: Vec<PathBuf>) -> Self {
        let mut index = DesktopIndex {
            desktops,
            path,
            ..DesktopIndex::default()
        };
        let mut seen = HashSet::new();
        for root in applications {
            let exists = root.is_dir();
            index.roots.push((root.clone(), exists));
            if !exists {
                index.watched.push((root, None));
                continue;
            }
            let mut files = Vec::new();
            index.walk(&root, "", &mut files);
            // GLib's own order inside a directory is a hash order; sorted by
            // desktop id is this module's deterministic stand-in (the order
            // matters only for the StartupWMClass tie rules).
            files.sort_by(|a, b| a.0.cmp(&b.0));
            for (id, file) in files {
                // The first directory that has an id provides it, even when
                // its file is not a valid app (then the id is absent).
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Some(entry) = index.read_entry(&file) else {
                    continue;
                };
                let should_show = index.should_show(&entry);
                index.apps.insert(id.clone(), App { should_show });
                if let Some(wm_class) = entry.startup_wm_class {
                    index.record_startup(&wm_class, &id);
                }
            }
        }
        index
    }

    /// The index for the real environment: the session's data directories,
    /// `XDG_CURRENT_DESKTOP` and `PATH`, with GLib's defaults.
    pub fn from_env() -> Self {
        let mut applications = Vec::new();
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|s| !s.is_empty())
                    .map(|h| PathBuf::from(h).join(".local/share"))
            });
        if let Some(home) = data_home {
            applications.push(home.join("applications"));
        }
        let data_dirs = std::env::var("XDG_DATA_DIRS")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
        for dir in data_dirs.split(':').filter(|d| !d.is_empty()) {
            applications.push(PathBuf::from(dir).join("applications"));
        }
        let desktops = std::env::var("XDG_CURRENT_DESKTOP")
            .ok()
            .map(|s| split_list(&s))
            .unwrap_or_default();
        let path = std::env::var("PATH")
            .ok()
            .map(|s| {
                s.split(':')
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        DesktopIndex::new(applications, desktops, path)
    }

    /// Whether a rebuild may be needed: an applications directory appeared or
    /// went away, or a scanned directory's modification time changed.
    pub fn is_stale(&self) -> bool {
        if self
            .roots
            .iter()
            .any(|(dir, existed)| dir.is_dir() != *existed)
        {
            return true;
        }
        self.watched.iter().any(|(dir, at)| {
            let now = fs::metadata(dir).ok().and_then(|m| m.modified().ok());
            now != *at
        })
    }

    /// Whether GNOME Shell has had the time to read the applications directories
    /// since they last changed: it waits 5 s after a change, then reads them
    /// (`src/shell-app-cache.c`, see `reverse::early`).
    #[cfg_attr(not(feature = "gnome"), allow(dead_code))] // (the tray's notifications)
    pub fn is_settled(&self) -> bool {
        const READ: Duration = Duration::from_secs(10);
        let read = |at: &SystemTime| at.elapsed().is_ok_and(|since| since >= READ);
        self.watched
            .iter()
            .all(|(_, at)| at.as_ref().is_none_or(read))
    }

    /// Whether the entry GNOME takes a window of `app_id` for is the one the
    /// bridge generated for it (an installed app's comes first).
    pub fn generated_for(&self, app_id: &str) -> bool {
        let id = self.startup.get(app_id);
        id.is_some() && id == generated_desktop_id(app_id).as_ref()
    }

    /// GNOME Shell's four steps: the `WM_CLASS` half that matched, if any.
    pub fn resolve(&self, instance: &str, class: &str) -> Option<String> {
        if self.startup.contains_key(instance) {
            return Some(instance.to_owned());
        }
        if self.startup.contains_key(class) {
            return Some(class.to_owned());
        }
        if self.find_desktop(instance).is_some() {
            return Some(instance.to_owned());
        }
        if self.find_desktop(class).is_some() {
            return Some(class.to_owned());
        }
        None
    }

    /// The desktop id, without `.desktop`, of the app [`DesktopIndex::resolve`]
    /// finds: a notification's `desktop-entry`.
    #[cfg_attr(not(feature = "gnome"), allow(dead_code))] // (the tray's notifications)
    pub fn desktop_id(&self, instance: &str, class: &str) -> Option<String> {
        let half = self.resolve(instance, class)?;
        let id = self.startup.get(&half).cloned();
        let id = id.or_else(|| self.find_desktop(&half))?;
        Some(id.strip_suffix(".desktop").unwrap_or(&id).to_owned())
    }

    /// Records `wm_class` for `id`, applying GNOME Shell's tie rules: a later
    /// app replaces the table's entry when its id is the `StartupWMClass`
    /// exactly (a `.desktop` suffix ignored), or when the current app should
    /// not be shown and the later one should. Otherwise the first stays.
    fn record_startup(&mut self, wm_class: &str, id: &str) {
        let Some(current) = self.startup.get(wm_class) else {
            self.startup.insert(wm_class.to_owned(), id.to_owned());
            return;
        };
        let exact = id == wm_class || id.strip_suffix(".desktop") == Some(wm_class);
        let current_shown = self.apps.get(current).is_some_and(|a| a.should_show);
        let new_shown = self.apps.get(id).is_some_and(|a| a.should_show);
        if exact || (!current_shown && new_shown) {
            self.startup.insert(wm_class.to_owned(), id.to_owned());
        }
    }

    /// `lookup_desktop_wmclass`: the desktop id as given, else the
    /// canonicalised one (ASCII lowercase, spaces as '-'), each with the
    /// vendor prefixes.
    fn find_desktop(&self, s: &str) -> Option<String> {
        self.find_heuristic(&format!("{s}.desktop"))
            .or_else(|| self.find_heuristic(&format!("{}.desktop", canonicalise(s))))
    }

    /// `lookup_heuristic_basename`: the id, else the id with each vendor
    /// prefix prepended.
    fn find_heuristic(&self, id: &str) -> Option<String> {
        std::iter::once("")
            .chain(VENDOR_PREFIXES)
            .map(|p| format!("{p}{id}"))
            .find(|id| self.apps.contains_key(id))
    }

    /// Whether the entry should be shown in GNOME's dash (`should_show`).
    fn should_show(&self, entry: &DesktopEntry) -> bool {
        if entry.no_display {
            return false;
        }
        for desktop in &self.desktops {
            if entry.only_show_in.iter().any(|d| d == desktop) {
                return true;
            }
            if entry.not_show_in.iter().any(|d| d == desktop) {
                return false;
            }
        }
        entry.only_show_in.is_empty()
    }

    /// Reads a `.desktop` file into a valid application entry, if it is one.
    fn read_entry(&self, file: &Path) -> Option<DesktopEntry> {
        let metadata = fs::metadata(file).ok()?;
        if metadata.len() > MAX_FILE {
            return None;
        }
        let bytes = fs::read(file).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        let entry = DesktopEntry::parse(&text);
        if !entry.is_application() || !self.try_exec_exists(entry.try_exec.as_deref()) {
            return None;
        }
        Some(entry)
    }

    /// `TryExec` names an executable that exists (an absolute path, or one in
    /// the search path).
    fn try_exec_exists(&self, try_exec: Option<&str>) -> bool {
        let Some(program) = try_exec else {
            return true;
        };
        let program = Path::new(program);
        if program.is_absolute() {
            return program.is_file();
        }
        self.path.iter().any(|dir| dir.join(program).is_file())
    }

    /// Walks `dir`, recording its modification time and collecting its
    /// `.desktop` files with their desktop ids (`prefix` is the path below the
    /// applications directory, components joined by '-').
    fn walk(&mut self, dir: &Path, prefix: &str, files: &mut Vec<(String, PathBuf)>) {
        self.watched.push((
            dir.to_owned(),
            fs::metadata(dir).ok().and_then(|m| m.modified().ok()),
        ));
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if file_type.is_dir() {
                self.walk(&path, &format!("{prefix}{name}-"), files);
            } else if is_desktop_file(&path, name, file_type.is_file()) {
                files.push((format!("{prefix}{name}"), path));
            }
        }
    }
}

/// The file name a generated entry for `app_id` gets, before the
/// `xwlbridge-` prefix and `.desktop`: its bytes, with everything outside
/// `[A-Za-z0-9._-]` replaced by `_`, no leading dot and at most
/// [`MAX_GENERATED_NAME`] bytes.
pub fn generated_file_name(app_id: &str) -> Option<String> {
    let mut name: String = app_id
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => char::from(b),
            _ => '_',
        })
        .collect();
    name = name.trim_start_matches('.').to_owned();
    name.truncate(MAX_GENERATED_NAME);
    (!name.is_empty()).then_some(name)
}

/// The desktop id of a generated entry for `app_id`:
/// `xwlbridge-<name>.desktop`. It is the same at the top level of the
/// applications directory and in the old `xwlbridge` subdirectory (GLib
/// prefixes subdirectory ids), so moving an entry keeps its id.
pub fn generated_desktop_id(app_id: &str) -> Option<String> {
    generated_file_name(app_id).map(|name| format!("xwlbridge-{name}.desktop"))
}

/// Where a generated entry for `app_id` lives in `applications`: at the top
/// level, as `xwlbridge-<name>.desktop`, where GNOME's app monitor sees a file
/// added after the shell started (it watches only the top level of each
/// applications directory).
pub fn generated_path(applications: &Path, app_id: &str) -> Option<PathBuf> {
    generated_desktop_id(app_id).map(|id| applications.join(id))
}

/// The longest generated file name (before `.desktop`): a desktop id stays
/// well inside GLib's limits.
const MAX_GENERATED_NAME: usize = 200;

/// The largest side of a `_NET_WM_ICON` image the bridge accepts (a larger
/// one is refused rather than written out).
const MAX_ICON_SIDE: u32 = 1024;

/// How many words of `_NET_WM_ICON` the bridge reads at most (a 1024 by 1024
/// image's two header words plus its pixels).
pub const ICON_PROPERTY_WORDS: usize = 1024 * 1024 + 2;

/// One image from a window's `_NET_WM_ICON`: its size and its pixels in the
/// property's ARGB32 order (straight, not premultiplied; rows top to bottom).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetWmIcon {
    pub width: u32,
    pub height: u32,
    pub argb: Vec<u32>,
}

impl NetWmIcon {
    /// The side the icon's directory names: the larger of width and height.
    pub fn side(&self) -> u32 {
        self.width.max(self.height)
    }

    /// The pixels as RGBA8 rows, the PNG writer's input.
    pub fn rgba(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.argb.len() * 4);
        for &p in &self.argb {
            out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8]);
        }
        out
    }

    /// A stable hash of the RGBA bytes (FNV-1a 64): the PNG's name changes
    /// with every pixel, so GNOME's icon cache cannot show a stale picture.
    pub fn hash(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for b in self.rgba() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    /// The first eight hex digits of [`NetWmIcon::hash`].
    pub fn hash8(&self) -> String {
        format!("{:016x}", self.hash())[..8].to_owned()
    }
}

/// Parses a `_NET_WM_ICON` property (`CARDINAL[]`: width, height, then
/// width*height ARGB32 pixels, repeated) defensively: it stops at truncated
/// data, skips zero-sized images and refuses one over [`MAX_ICON_SIDE`].
pub fn parse_net_wm_icon(words: &[u32]) -> Vec<NetWmIcon> {
    let mut icons = Vec::new();
    let mut at = 0usize;
    while at + 2 <= words.len() {
        let (width, height) = (words[at], words[at + 1]);
        if width == 0 || height == 0 {
            at += 2;
            continue;
        }
        if width > MAX_ICON_SIDE || height > MAX_ICON_SIDE {
            break;
        }
        let Some(count) = (width as usize).checked_mul(height as usize) else {
            break;
        };
        let Some(next) = at.checked_add(2).and_then(|n| n.checked_add(count)) else {
            break;
        };
        if next > words.len() {
            break;
        }
        icons.push(NetWmIcon {
            width,
            height,
            argb: words[at + 2..next].to_vec(),
        });
        at = next;
    }
    icons
}

/// The image closest to 256 px by its larger side (ties: the larger), so a
/// 256 px icon wins over a 16, 48 or 512 px one. With no image, none.
pub fn pick_net_wm_icon(icons: &[NetWmIcon]) -> Option<&NetWmIcon> {
    icons.iter().min_by_key(|icon| {
        (
            icon.side().abs_diff(256),
            std::cmp::Reverse(icon.side()),
            std::cmp::Reverse(icon.width as u64 * icon.height as u64),
        )
    })
}

/// Writes `icon` as a PNG below `data_home/icons/hicolor/<side>x<side>/apps/`
/// and returns its absolute path. The name carries the hash of the pixels, so
/// a new picture is a new file; an existing file with the same name is the
/// same picture and is kept.
pub fn write_icon(data_home: &Path, id: &str, icon: &NetWmIcon) -> io::Result<PathBuf> {
    let side = icon.side();
    let dir = data_home
        .join("icons")
        .join("hicolor")
        .join(format!("{side}x{side}"))
        .join("apps");
    let path = dir.join(format!("xwlbridge-{id}-{}.png", icon.hash8()));
    if path.is_file() {
        return Ok(path);
    }
    let png = pngout::encode_rgba(icon.width, icon.height, &icon.rgba());
    write_atomic(&path, &png)?;
    Ok(path)
}

/// Removes a PNG [`write_icon`] wrote, and nothing else: only an absolute
/// `xwlbridge-*.png` directly below a `hicolor/<size>x<size>/apps` directory.
pub fn remove_icon(path: &Path) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some(apps) = path.parent() else { return };
    let Some(size) = apps.parent() else { return };
    let Some(hicolor) = size.parent() else { return };
    let Some(icons) = hicolor.parent() else {
        return;
    };
    if !path.is_absolute()
        || !name.starts_with("xwlbridge-")
        || !name.ends_with(".png")
        || apps.file_name().is_none_or(|d| d != "apps")
        || hicolor.file_name().is_none_or(|d| d != "hicolor")
        || icons.file_name().is_none_or(|d| d != "icons")
    {
        return;
    }
    let _ = fs::remove_file(path);
}

/// A generated entry's `Icon=` value, when it names a file.
fn generated_icon(contents: &str) -> Option<PathBuf> {
    let mut in_desktop_entry = false;
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if in_desktop_entry && let Some(value) = line.strip_prefix("Icon=") {
            let path = PathBuf::from(unescape_key_value(value));
            return path.is_absolute().then_some(path);
        }
    }
    None
}

/// A hidden entry for an X app that no installed `.desktop` entry matches, so
/// GNOME Shell gives it its own dash icon and Alt+Tab group: `StartupWMClass`
/// is the app id the bridge sends, and `Exec` runs the bridge's `run` command
/// with the app's argv[0]. `icon` is the absolute PNG path from
/// [`write_icon`], or none for the generic icon.
pub fn generated_entry(
    app_id: &str,
    name: &str,
    exec_bin: &str,
    argv0: Option<&str>,
    icon: Option<&Path>,
) -> String {
    let name = key_value(&clean(name));
    let app_id = key_value(&clean(app_id));
    let icon = icon
        .map(|p| format!("Icon={}\n", key_value(&p.to_string_lossy())))
        .unwrap_or_default();
    let mut entry = format!(
        "[Desktop Entry]\nType=Application\nName={name}\nNoDisplay=true\nStartupWMClass={app_id}\nStartupNotify=true\n{icon}X-Xwlbridge-Generated=true\n"
    );
    match argv0 {
        Some(argv0) => {
            let exec = format!(
                "{} run {}",
                exec_quote(&clean(exec_bin)),
                exec_quote(&clean(argv0))
            );
            entry.push_str(&format!("Exec={}\n", key_value(&exec)));
        }
        None => entry.push_str("Exec=true\nX-Xwlbridge-NoExec=true\n"),
    }
    entry
}

/// Whether a file is one the bridge wrote: the marker line is in its
/// `[Desktop Entry]` group.
pub fn is_generated(contents: &str) -> bool {
    let mut in_desktop_entry = false;
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if in_desktop_entry && line == "X-Xwlbridge-Generated=true" {
            return true;
        }
    }
    false
}

/// What [`write_generated`] did to the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Created,
    Rewritten,
    Unchanged,
    NotOurs,
}

/// Writes `contents` to `path` only when it is absent, or a generated file with
/// other contents. A file without [`is_generated`]'s marker is never touched.
/// The new file is a temporary one renamed into place, mode 0644; its
/// directory is made with mode 0755 when needed.
pub fn write_generated(path: &Path, contents: &str) -> io::Result<WriteOutcome> {
    match fs::read(path) {
        Ok(existing) => {
            let existing = String::from_utf8_lossy(&existing);
            if !is_generated(&existing) {
                return Ok(WriteOutcome::NotOurs);
            }
            if existing == contents {
                return Ok(WriteOutcome::Unchanged);
            }
            write_atomic(path, contents.as_bytes())?;
            Ok(WriteOutcome::Rewritten)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            write_atomic(path, contents.as_bytes())?;
            Ok(WriteOutcome::Created)
        }
        Err(e) => Err(e),
    }
}

/// A generated entry whose app showed no window for this long ([`last_use`])
/// is stale, whichever program it names (the app may have been removed, or
/// renamed to a path that now exists again).
const GENERATED_STALE_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Where, below [`EARLY_LIST_DIR`], the uses of the generated entries are
/// recorded: one empty file per entry, named like it, whose modification time
/// is the last recorded use. The entry's own time is not moved: every change in
/// an applications directory, of a file's times too, reaches GNOME's app
/// monitor and queues a reload of the shell's app cache.
const USED_DIR: &str = "used";

/// A use is recorded once the last one known is this old: one small write a
/// day at most for an entry, however many windows its app shows.
pub const RECORD_USE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether `at` is less than [`RECORD_USE_AFTER`] ago (a time in the future,
/// of a clock set back since, is).
pub fn used_lately(at: SystemTime, now: SystemTime) -> bool {
    now.duration_since(at).unwrap_or_default() < RECORD_USE_AFTER
}

/// Where the uses of the generated entries of `applications` are recorded.
fn uses_dir(applications: &Path) -> Option<PathBuf> {
    Some(applications.parent()?.join(EARLY_LIST_DIR).join(USED_DIR))
}

/// When the generated entry at `path` was last known to be in use: when it was
/// written, or its last recorded use.
fn last_use(applications: &Path, path: &Path) -> Option<SystemTime> {
    let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    let record = uses_dir(applications).zip(path.file_name());
    modified(path).max(record.and_then(|(dir, name)| modified(&dir.join(name))))
}

/// Records that the generated entry at `path` in `applications` is in use at
/// `now` (a window of its app is shown), unless that is known for the day
/// already. A file that is not a generated entry is no entry of ours to keep.
/// Whether anything was written.
pub fn record_use(applications: &Path, path: &Path, now: SystemTime) -> io::Result<bool> {
    if !fs::read(path).is_ok_and(|c| is_generated(&String::from_utf8_lossy(&c)))
        || last_use(applications, path).is_some_and(|at| used_lately(at, now))
    {
        return Ok(false);
    }
    let Some((dir, name)) = uses_dir(applications).zip(path.file_name()) else {
        return Ok(false);
    };
    fs::create_dir_all(&dir)?;
    let mut create = fs::OpenOptions::new();
    let record = create.create(true).truncate(true).write(true);
    record.open(dir.join(name))?.set_modified(now)?;
    Ok(true)
}

/// Removes the recorded uses of entries that are gone.
fn forget_uses(applications: &Path) {
    let Some(records) = uses_dir(applications).and_then(|dir| fs::read_dir(dir).ok()) else {
        return;
    };
    for record in records.flatten() {
        if record.file_type().is_ok_and(|t| t.is_file())
            && !applications.join(record.file_name()).exists()
        {
            let _ = fs::remove_file(record.path());
        }
    }
}

/// What a generated entry's `Exec` runs: the app's argv[0], no program
/// (`Exec=true` with `X-Xwlbridge-NoExec=true`), or something not written by
/// [`generated_entry`] (kept).
enum GeneratedExec {
    Program(String),
    NoExec,
    Unknown,
}

/// The subdirectory earlier versions wrote generated entries into; GLib gives
/// its files the `xwlbridge-` desktop-id prefix.
const LEGACY_GENERATED_DIR: &str = "xwlbridge";

/// Moves generated entries from the old `applications/xwlbridge/`
/// subdirectory to the top level of `applications`, where GNOME's app monitor
/// sees a file added after the shell started. Only regular `*.desktop` files
/// carrying [`is_generated`]'s marker are moved, to the name their old desktop
/// id already had (`xwlbridge-<file name>`). A foreign top-level file is never
/// overwritten; an old entry whose top-level target is already generated is
/// dropped as the duplicate it is. The subdirectory is removed only when it is
/// empty. Returns how many old files were moved or dropped.
pub fn migrate_generated(applications: &Path) -> io::Result<usize> {
    let legacy = applications.join(LEGACY_GENERATED_DIR);
    let entries = match fs::read_dir(&legacy) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let _ = fs::remove_dir(&legacy);
            return Ok(0);
        }
        Err(e) => return Err(e),
    };
    let mut moved = 0;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.ends_with(".desktop") {
            continue;
        }
        let path = entry.path();
        let Ok(contents) = fs::read(&path) else {
            continue;
        };
        if !is_generated(&String::from_utf8_lossy(&contents)) {
            continue;
        }
        let target = applications.join(format!("xwlbridge-{name}"));
        match fs::read(&target) {
            Ok(existing) => {
                // Never remove or replace a file that is not ours. A top-level
                // entry that is ours is the current one; the old copy is a
                // duplicate of the same desktop id.
                if is_generated(&String::from_utf8_lossy(&existing))
                    && fs::remove_file(&path).is_ok()
                {
                    moved += 1;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if fs::rename(&path, &target).is_ok() {
                    moved += 1;
                }
            }
            Err(_) => {}
        }
    }
    let _ = fs::remove_dir(&legacy);
    Ok(moved)
}

/// Removes the generated entries in `dir` that no longer serve: regular
/// `*.desktop` files carrying [`is_generated`]'s marker whose `Exec` program is
/// gone, or whose app showed no window for 30 days ([`last_use`]). A file
/// without the marker is never touched, and symlinks are neither followed nor
/// removed.
fn clean_generated_in(
    applications: &Path,
    dir: &Path,
    remove_when_empty: bool,
) -> io::Result<usize> {
    let now = SystemTime::now();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.ends_with(".desktop") {
            continue;
        }
        let path = entry.path();
        let Ok(contents) = fs::read(&path) else {
            continue;
        };
        let contents = String::from_utf8_lossy(&contents);
        if !is_generated(&contents) {
            continue;
        }
        let stale = last_use(applications, &path)
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age > GENERATED_STALE_AFTER);
        let remove = stale
            || match generated_exec(&contents) {
                GeneratedExec::Program(program) => !program_exists(&program),
                GeneratedExec::NoExec | GeneratedExec::Unknown => false,
            };
        if remove && fs::remove_file(&path).is_ok() {
            removed += 1;
            if let Some(icon) = generated_icon(&contents) {
                remove_icon(&icon);
            }
        }
    }
    if remove_when_empty {
        let _ = fs::remove_dir(dir);
    }
    Ok(removed)
}

/// Removes the generated entries in both places that no longer serve: the top
/// level of `applications` (where new entries go) and the old
/// `applications/xwlbridge/` subdirectory. Only files carrying
/// [`is_generated`]'s marker are touched; the applications directory itself is
/// never removed, and the old subdirectory goes when it is left empty.
/// Returns how many files were removed.
pub fn clean_generated(applications: &Path) -> io::Result<usize> {
    let mut removed = clean_generated_in(applications, applications, false)?;
    let legacy = applications.join(LEGACY_GENERATED_DIR);
    removed += clean_generated_in(applications, &legacy, true)?;
    forget_uses(applications);
    Ok(removed)
}

/// Where, below the data home, each bridge lists the generated entries it
/// wrote before a window of their app was shown (V36's early, provisional
/// entries). It is outside `applications/` on purpose: a change in an
/// applications directory reaches GNOME's app monitor and queues a reload of
/// the shell's app cache.
pub const EARLY_LIST_DIR: &str = "xwlbridge";

/// An early-entry list's file name is this and its owner's pid: one list per
/// bridge, so two bridges on one desktop never rewrite each other's.
const EARLY_LIST_PREFIX: &str = "early-entries.";

/// The bridge process that owns an early-entry list: its pid and its start
/// time (`/proc/<pid>/stat` field 22), so a reused pid is not taken for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EarlyOwner {
    pub pid: u32,
    pub start: u64,
}

impl EarlyOwner {
    /// This process.
    pub fn current() -> Option<EarlyOwner> {
        let pid = std::process::id();
        Some(EarlyOwner {
            pid,
            start: process_start(pid)?,
        })
    }

    /// Whether the owner still runs (the same pid with the same start time).
    pub fn running(&self) -> bool {
        process_start(self.pid) == Some(self.start)
    }
}

/// A process's start time in clock ticks after boot (`/proc/<pid>/stat`
/// field 22; the command name, field 2, may hold spaces and parentheses, so
/// the fields are counted after its last `)`).
pub fn process_start(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The early-entry list of `owner` in `dir` (`<data home>/xwlbridge`).
pub fn early_list_path(dir: &Path, owner: EarlyOwner) -> PathBuf {
    dir.join(format!("{EARLY_LIST_PREFIX}{}", owner.pid))
}

/// A 64-bit FNV-1a hash of an entry's contents. The list records it, so an
/// entry is removed only while it is still exactly what this bridge wrote.
pub fn entry_hash(contents: &str) -> u64 {
    contents.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Writes `owner`'s list: an `owner PID START` line, then one `HASH PATH`
/// line per entry (the hash in hex), replaced atomically. With no entries the
/// list is removed.
pub fn write_early_list(
    path: &Path,
    owner: EarlyOwner,
    entries: &[(u64, &Path)],
) -> io::Result<()> {
    if entries.is_empty() {
        return match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let mut text = format!("owner {} {}\n", owner.pid, owner.start);
    for (hash, entry) in entries {
        let entry = entry.to_string_lossy();
        if entry.contains('\n') {
            continue;
        }
        text.push_str(&format!("{hash:016x} {entry}\n"));
    }
    write_atomic(path, text.as_bytes())
}

/// A list's owner and entries (lines that do not parse are passed over).
fn read_early_list(path: &Path) -> Option<(EarlyOwner, Vec<(u64, PathBuf)>)> {
    let text = fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let mut head = lines.next()?.split(' ');
    if head.next()? != "owner" {
        return None;
    }
    let owner = EarlyOwner {
        pid: head.next()?.parse().ok()?,
        start: head.next()?.parse().ok()?,
    };
    let entries = lines
        .filter_map(|line| {
            let (hash, entry) = line.split_once(' ')?;
            Some((u64::from_str_radix(hash, 16).ok()?, PathBuf::from(entry)))
        })
        .collect();
    Some((owner, entries))
}

/// Removes the generated entry at `path`, and its icon PNG, when it is an
/// `xwlbridge-*.desktop` file that still carries the generated marker and
/// whose contents still hash to `hash` (an entry rewritten since, by this
/// bridge or another one, is in use and stays). Whether it was removed.
pub fn remove_early_entry(path: &Path, hash: u64) -> bool {
    let named = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("xwlbridge-") && n.ends_with(".desktop"));
    if !named || !path.is_absolute() {
        return false;
    }
    let Ok(contents) = fs::read(path) else {
        return false;
    };
    let contents = String::from_utf8_lossy(&contents);
    if !is_generated(&contents) || entry_hash(&contents) != hash {
        return false;
    }
    if fs::remove_file(path).is_err() {
        return false;
    }
    if let Some(icon) = generated_icon(&contents) {
        remove_icon(&icon);
    }
    true
}

/// At a bridge's start, before it handles any window: removes the early-entry
/// lists in `dir` whose owner no longer runs (killed, or crashed), and the
/// entries they name ([`remove_early_entry`]). A running bridge's list is
/// left alone. Returns how many entries were removed.
pub fn sweep_early_lists(dir: &Path) -> usize {
    let Ok(lists) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for list in lists.flatten() {
        let named = list
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(EARLY_LIST_PREFIX));
        if !named || !list.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let path = list.path();
        match read_early_list(&path) {
            Some((owner, _)) if owner.running() => continue,
            Some((_, entries)) => {
                for (hash, entry) in entries {
                    if remove_early_entry(&entry, hash) {
                        removed += 1;
                    }
                }
            }
            None => {}
        }
        let _ = fs::remove_file(&path);
    }
    removed
}

/// The program [`generated_entry`] wrote into the entry's `Exec`, if it is one
/// of its forms.
fn generated_exec(contents: &str) -> GeneratedExec {
    let mut in_desktop_entry = false;
    let mut exec = None;
    let mut no_exec = false;
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        if let Some(value) = line.strip_prefix("Exec=") {
            exec = Some(value);
        } else if line == "X-Xwlbridge-NoExec=true" {
            no_exec = true;
        }
    }
    let Some(exec) = exec else {
        return GeneratedExec::Unknown;
    };
    if no_exec && exec == "true" {
        return GeneratedExec::NoExec;
    }
    match exec_argv(exec).as_deref() {
        Some([_, run, argv0, ..]) if run == "run" => GeneratedExec::Program(argv0.clone()),
        _ => GeneratedExec::Unknown,
    }
}

/// The words of a desktop entry's `Exec` value (the key-value escapes, then
/// the spec's quoting), as [`generated_entry`] writes them.
fn exec_argv(value: &str) -> Option<Vec<String>> {
    let value = unescape_key_value(value);
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut have_word = false;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let escaped = chars.next()?;
                word.push(escaped);
                have_word = true;
            }
            '"' => {
                quoted = !quoted;
                have_word = true;
            }
            '%' => {
                if chars.next()? != '%' {
                    return None;
                }
                word.push('%');
                have_word = true;
            }
            c if c.is_whitespace() && !quoted => {
                if have_word {
                    words.push(std::mem::take(&mut word));
                    have_word = false;
                }
            }
            c => {
                word.push(c);
                have_word = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if have_word {
        words.push(word);
    }
    Some(words)
}

/// The key-value level's escapes from the Desktop Entry Specification.
fn unescape_key_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(c) => {
                out.push('\\');
                out.push(c);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Whether the program a generated entry names still exists: an absolute or
/// relative path, or a bare name found in `$PATH`.
fn program_exists(program: &str) -> bool {
    if program.is_empty() {
        return false;
    }
    let path = Path::new(program);
    if path.is_absolute() || program.contains('/') {
        return fs::metadata(path).is_ok();
    }
    let Some(search) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&search).any(|dir| {
        let candidate = if dir.as_os_str().is_empty() {
            PathBuf::from(program)
        } else {
            dir.join(program)
        };
        fs::metadata(candidate).is_ok()
    })
}

fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(parent)?;
    let name = path
        .file_name()
        .map_or_else(|| "entry.desktop".into(), |n| n.to_string_lossy());
    let tmp = loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{name}.tmp.{}.{n}", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)
        {
            Ok(mut file) => {
                let result = file.write_all(contents).and_then(|()| file.sync_all());
                drop(file);
                if let Err(e) = result {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
                break tmp;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Control characters and newlines would break a key's line: make them spaces.
fn clean(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The key-value level's only escape: a backslash is written `\`.
fn key_value(value: &str) -> String {
    value.replace('\\', "\\\\")
}

/// One `Exec` argument, quoted as the Desktop Entry Specification says: the
/// characters its quoting reserves are backslash-escaped, and `%` (the field
/// code marker) is written `%%`.
fn exec_quote(arg: &str) -> String {
    let mut quoted = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// The shown toplevel's `xdg_toplevel` app id: [`DesktopIndex::resolve`]'s
/// matching `WM_CLASS` half, else the class (or the instance when the class is
/// empty), as the bridge sent it before.
pub fn app_id(index: &DesktopIndex, instance: &str, class: &str) -> String {
    index.resolve(instance, class).unwrap_or_else(|| {
        if class.is_empty() {
            instance.to_owned()
        } else {
            class.to_owned()
        }
    })
}

/// Whether an entry is a regular `.desktop` file (a symlink to one counts).
fn is_desktop_file(path: &Path, name: &str, regular: bool) -> bool {
    if !name.ends_with(".desktop") {
        return false;
    }
    regular
        || (fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
            && fs::metadata(path).is_ok_and(|m| m.is_file()))
}

/// `lookup_desktop_wmclass`'s canonicalisation: ASCII lowercase, spaces as
/// '-'.
fn canonicalise(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            ' ' => '-',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

/// A `;`-separated desktop entry list, its empty entries dropped.
fn split_list(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// GLib's boolean reading (the keys the shell keeps are `true`/`false`).
fn boolean(value: &str) -> bool {
    value.eq_ignore_ascii_case("true") || value == "1"
}

/// The unlocalised keys of a `[Desktop Entry]` group that matter to the shell.
#[derive(Clone, Debug, Default)]
struct DesktopEntry {
    application: bool,
    hidden: bool,
    no_display: bool,
    only_show_in: Vec<String>,
    not_show_in: Vec<String>,
    try_exec: Option<String>,
    startup_wm_class: Option<String>,
}

impl DesktopEntry {
    fn parse(text: &str) -> Self {
        let mut entry = DesktopEntry::default();
        let mut in_desktop_entry = false;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                in_desktop_entry = line == "[Desktop Entry]";
                continue;
            }
            if !in_desktop_entry {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if key.contains('[') {
                // a localised key (Name[de]): not one the shell's lookups use
                continue;
            }
            let value = value.trim();
            match key {
                "Type" => entry.application = value == "Application",
                "Hidden" => entry.hidden = boolean(value),
                "NoDisplay" => entry.no_display = boolean(value),
                "OnlyShowIn" => entry.only_show_in = split_list(value),
                "NotShowIn" => entry.not_show_in = split_list(value),
                "TryExec" if !value.is_empty() => entry.try_exec = Some(value.to_owned()),
                "StartupWMClass" if !value.is_empty() => {
                    entry.startup_wm_class = Some(value.to_owned())
                }
                _ => {}
            }
        }
        entry
    }

    /// A valid application: `Type=Application` in a `[Desktop Entry]` group,
    /// and `Hidden` not true.
    fn is_application(&self) -> bool {
        self.application && !self.hidden
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> TempDir {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "xwlbridge-identity-{}-{n}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }

        fn applications(&self, name: &str) -> PathBuf {
            let dir = self.path.join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn write(&self, applications: &str, relative: &str, body: &str) {
            let path = self.path.join(applications).join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, format!("[Desktop Entry]\nType=Application\n{body}")).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn build(dirs: Vec<PathBuf>) -> DesktopIndex {
        DesktopIndex::new(dirs, vec!["GNOME".to_owned()], Vec::new())
    }

    #[test]
    fn chromium_web_apps_match_the_instance() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write(
            "apps",
            "org.chromium.Chromium.desktop",
            "StartupWMClass=chromium-browser\n",
        );
        temp.write(
            "apps",
            "org.chromium.Chromium.flextop.chrome-abc-Default.desktop",
            "StartupWMClass=crx_abc\n",
        );
        let index = build(vec![apps]);
        assert_eq!(
            index.resolve("crx_abc", "Chromium-browser"),
            Some("crx_abc".to_owned())
        );
        assert_eq!(
            index.resolve("chromium-browser", "Chromium-browser"),
            Some("chromium-browser".to_owned())
        );
    }

    #[test]
    fn google_chrome_matches_startup_wmclass_then_the_desktop_id() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write(
            "apps",
            "google-chrome.desktop",
            "StartupWMClass=google-chrome\n",
        );
        let index = build(vec![apps.clone()]);
        assert_eq!(
            index.resolve("google-chrome", "Google-chrome"),
            Some("google-chrome".to_owned())
        );

        temp.write("apps", "google-chrome.desktop", "Name=Google Chrome\n");
        let index = build(vec![apps]);
        assert_eq!(
            index.resolve("google-chrome", "Google-chrome"),
            Some("google-chrome".to_owned())
        );
    }

    #[test]
    fn xterm_matches_the_debian_vendor_prefix() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write("apps", "debian-xterm.desktop", "Name=XTerm\n");
        let index = build(vec![apps]);
        assert_eq!(index.resolve("xterm", "XTerm"), Some("xterm".to_owned()));
    }

    #[test]
    fn gimp_matches_its_startup_wmclass() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write("apps", "gimp.desktop", "StartupWMClass=gimp-2.10\n");
        let index = build(vec![apps]);
        assert_eq!(
            index.resolve("gimp-2.10", "Gimp-2.10"),
            Some("gimp-2.10".to_owned())
        );
    }

    #[test]
    fn libreoffice_writer_matches_its_startup_wmclass_as_the_class() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write(
            "apps",
            "libreoffice-writer.desktop",
            "StartupWMClass=libreoffice-writer\n",
        );
        let index = build(vec![apps]);
        assert_eq!(
            index.resolve("libreoffice", "libreoffice-writer"),
            Some("libreoffice-writer".to_owned())
        );
    }

    #[test]
    fn desktop_ids_are_canonicalised_and_get_the_vendor_prefix() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write("apps", "my-app.desktop", "Name=My App\n");
        temp.write("apps", "fedora-eclipse.desktop", "Name=Eclipse\n");
        let index = build(vec![apps]);
        assert_eq!(index.resolve("x", "My App"), Some("My App".to_owned()));
        assert_eq!(index.resolve("x", "Eclipse"), Some("Eclipse".to_owned()));
    }

    #[test]
    fn hidden_and_broken_entries_are_absent() {
        let temp = TempDir::new();
        let user = temp.applications("user");
        let system = temp.applications("system");
        temp.write("user", "hidden.desktop", "Hidden=true\nName=Hidden\n");
        temp.write("system", "hidden.desktop", "Name=Hidden\n");
        temp.write(
            "system",
            "broken.desktop",
            "TryExec=/definitely/not/here/xwlbridge-test\n",
        );
        let index = build(vec![user, system]);
        assert!(!index.apps.contains_key("hidden.desktop"));
        assert!(!index.apps.contains_key("broken.desktop"));
        assert_eq!(index.resolve("hidden", "Hidden"), None);
        assert_eq!(index.resolve("broken", "Broken"), None);
    }

    #[test]
    fn startup_wmclass_ties_use_the_exact_id_then_visibility() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write("apps", "bar.desktop", "StartupWMClass=foo\n");
        temp.write("apps", "foo.desktop", "StartupWMClass=foo\n");
        let index = build(vec![apps.clone()]);
        assert_eq!(index.startup.get("foo"), Some(&"foo.desktop".to_owned()));

        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write(
            "apps",
            "aaa.desktop",
            "StartupWMClass=foo\nNoDisplay=true\n",
        );
        temp.write("apps", "bbb.desktop", "StartupWMClass=foo\n");
        let index = build(vec![apps]);
        assert_eq!(index.startup.get("foo"), Some(&"bbb.desktop".to_owned()));
    }

    #[test]
    fn only_show_in_kde_is_not_shown_on_gnome() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write(
            "apps",
            "aaa.desktop",
            "StartupWMClass=foo\nOnlyShowIn=KDE;\n",
        );
        temp.write("apps", "bbb.desktop", "StartupWMClass=foo\n");
        let index = build(vec![apps]);
        assert!(!index.apps["aaa.desktop"].should_show);
        assert_eq!(index.startup.get("foo"), Some(&"bbb.desktop".to_owned()));
    }

    #[test]
    fn subdirectory_ids_join_with_a_dash() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write("apps", "kde4/foo.desktop", "Name=Foo\n");
        let index = build(vec![apps]);
        assert!(index.apps.contains_key("kde4-foo.desktop"));
        assert_eq!(
            index.resolve("kde4-foo", "Kde4-foo"),
            Some("kde4-foo".to_owned())
        );
    }

    #[test]
    fn no_match_falls_back_to_the_class_then_the_instance() {
        let index = DesktopIndex::default();
        assert_eq!(super::app_id(&index, "inst", "Cls"), "Cls");
        assert_eq!(super::app_id(&index, "inst", ""), "inst");
    }

    #[test]
    fn the_desktop_id_is_that_of_the_entry_the_class_finds() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        temp.write("apps", "org.example.Mail.desktop", "StartupWMClass=mail\n");
        temp.write("apps", "debian-xterm.desktop", "");
        temp.write("apps", "my-tool.desktop", "");
        let index = DesktopIndex::new(vec![apps], vec![], vec![]);
        let id = |instance, class| index.desktop_id(instance, class);
        assert_eq!(id("mail", "Mail").as_deref(), Some("org.example.Mail"));
        assert_eq!(id("x", "XTerm").as_deref(), Some("debian-xterm"));
        assert_eq!(id("My Tool", "").as_deref(), Some("my-tool"));
        assert_eq!(id("other", "Other"), None);
    }

    #[test]
    fn generated_file_names_are_safe() {
        assert_eq!(generated_file_name("xclock").as_deref(), Some("xclock"));
        let name = generated_file_name("My App/../x").unwrap();
        assert!(!name.contains('/'), "{name}");
        assert!(!name.starts_with('.'), "{name}");
        assert!(!name.split('/').any(|part| part == ".."), "{name}");
        let name = generated_file_name("a\n\té").unwrap();
        assert_eq!(name, "a____");
        let long = generated_file_name(&"x".repeat(300)).unwrap();
        assert_eq!(long.len(), 200);
        assert_eq!(generated_file_name(""), None);
        assert_eq!(generated_file_name("..."), None);
        assert_eq!(generated_file_name("..foo").as_deref(), Some("foo"));
    }

    #[test]
    fn a_generated_entry_lives_at_the_top_level_with_the_same_desktop_id() {
        let temp = TempDir::new();
        let apps = temp.applications("applications");
        assert_eq!(
            generated_desktop_id("xclock").as_deref(),
            Some("xwlbridge-xclock.desktop")
        );
        assert_eq!(
            generated_path(&apps, "My App").unwrap(),
            apps.join("xwlbridge-My_App.desktop")
        );
        assert_eq!(
            generated_path(&apps, "..foo").unwrap(),
            apps.join("xwlbridge-foo.desktop")
        );
        assert_eq!(generated_path(&apps, ""), None);
    }

    #[test]
    fn generated_entries_parse_and_quote_like_desktop_files() {
        let entry = generated_entry("foo", "Foo", "/usr/bin/xwlbridge", None, None);
        let parsed = DesktopEntry::parse(&entry);
        assert!(parsed.is_application());
        assert!(parsed.no_display);
        assert_eq!(parsed.startup_wm_class.as_deref(), Some("foo"));
        assert!(is_generated(&entry));
        assert!(entry.contains("\nExec=true\nX-Xwlbridge-NoExec=true\n"));

        let entry = generated_entry(
            "app.id",
            "My App\\Name",
            "/opt/x wlbridge",
            Some("a b\"$%\\c"),
            None,
        );
        let parsed = DesktopEntry::parse(&entry);
        assert!(parsed.is_application());
        assert_eq!(parsed.startup_wm_class.as_deref(), Some("app.id"));
        assert!(entry.contains(r#"Name=My App\\Name"#), "{entry}");
        assert!(
            entry.contains(r#"Exec="/opt/x wlbridge" run "a b\\"\\$%%\\\\c""#),
            "{entry}"
        );
        assert!(is_generated(&entry));

        let entry = generated_entry("foo", "Foo\nName", "/bin/xwlbridge", Some("/bin/foo"), None);
        assert!(entry.contains("Name=Foo Name\n"), "{entry}");
    }

    #[test]
    fn a_generated_entry_resolves_as_a_startup_wmclass_app() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        let path = generated_path(&apps, "foo").unwrap();
        let entry = generated_entry(
            "foo",
            "Foo",
            "/usr/bin/xwlbridge",
            Some("/usr/bin/foo"),
            None,
        );
        assert_eq!(
            write_generated(&path, &entry).unwrap(),
            WriteOutcome::Created
        );
        let index = build(vec![apps]);
        assert_eq!(index.resolve("foo", "Foo"), Some("foo".to_owned()));
        assert!(index.apps.contains_key("xwlbridge-foo.desktop"));
    }

    #[test]
    fn generated_files_are_written_only_when_ours_and_different() {
        let temp = TempDir::new();
        let dir = temp.path.join("applications");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("xwlbridge-foo.desktop");
        let foreign = "[Desktop Entry]\nType=Application\nName=Not ours\n";
        fs::write(&path, foreign).unwrap();
        let entry = generated_entry(
            "foo",
            "Foo",
            "/usr/bin/xwlbridge",
            Some("/usr/bin/foo"),
            None,
        );
        assert_eq!(
            write_generated(&path, &entry).unwrap(),
            WriteOutcome::NotOurs
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), foreign);

        let ours = generated_entry("foo", "Foo", "/usr/bin/xwlbridge", None, None);
        assert_eq!(
            write_generated(&path, &ours).unwrap(),
            WriteOutcome::NotOurs
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(
            write_generated(&path, &ours).unwrap(),
            WriteOutcome::Created
        );
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            write_generated(&path, &ours).unwrap(),
            WriteOutcome::Unchanged
        );
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);

        let changed = generated_entry(
            "foo",
            "Foo",
            "/usr/bin/xwlbridge",
            Some("/usr/bin/foo"),
            None,
        );
        assert_eq!(
            write_generated(&path, &changed).unwrap(),
            WriteOutcome::Rewritten
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), changed);
    }

    fn generated_at(temp: &TempDir, name: &str, argv0: Option<&str>) -> (PathBuf, PathBuf) {
        let dir = temp.path.join("applications");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let entry = generated_entry("foo", "Foo", "/usr/bin/xwlbridge", argv0, None);
        fs::write(&path, entry).unwrap();
        (dir, path)
    }

    #[test]
    fn migration_moves_generated_entries_to_the_top_level_and_removes_the_empty_subdirectory() {
        let temp = TempDir::new();
        let apps = temp.applications("applications");
        let legacy = apps.join("xwlbridge");
        fs::create_dir_all(&legacy).unwrap();
        let entry = generated_entry(
            "foo",
            "Foo",
            "/usr/bin/xwlbridge",
            Some("/usr/bin/foo"),
            None,
        );
        fs::write(legacy.join("foo.desktop"), &entry).unwrap();

        assert_eq!(migrate_generated(&apps).unwrap(), 1);
        let top = apps.join("xwlbridge-foo.desktop");
        assert_eq!(fs::read_to_string(&top).unwrap(), entry);
        assert!(!legacy.exists(), "the emptied old subdirectory goes too");

        // The desktop id is the one the old subdirectory file had.
        let index = build(vec![apps]);
        assert!(index.apps.contains_key("xwlbridge-foo.desktop"));
        assert_eq!(index.resolve("foo", "Foo"), Some("foo".to_owned()));
    }

    #[test]
    fn migration_leaves_foreign_files_and_their_subdirectory_alone() {
        let temp = TempDir::new();
        let apps = temp.applications("applications");
        let legacy = apps.join("xwlbridge");
        fs::create_dir_all(&legacy).unwrap();
        let ours = generated_entry(
            "foo",
            "Foo",
            "/usr/bin/xwlbridge",
            Some("/usr/bin/foo"),
            None,
        );
        fs::write(legacy.join("foo.desktop"), &ours).unwrap();
        let foreign = "[Desktop Entry]\nType=Application\nName=Not ours\n";
        fs::write(legacy.join("other.desktop"), foreign).unwrap();

        assert_eq!(migrate_generated(&apps).unwrap(), 1);
        assert!(apps.join("xwlbridge-foo.desktop").exists());
        assert!(!legacy.join("foo.desktop").exists());
        assert!(legacy.join("other.desktop").exists());
        assert_eq!(
            fs::read_to_string(legacy.join("other.desktop")).unwrap(),
            foreign
        );
        assert!(legacy.exists(), "a foreign file keeps the old directory");
    }

    #[test]
    fn migration_never_overwrites_a_foreign_top_level_file() {
        let temp = TempDir::new();
        let apps = temp.applications("applications");
        let legacy = apps.join("xwlbridge");
        fs::create_dir_all(&legacy).unwrap();
        let ours = generated_entry(
            "foo",
            "Foo",
            "/usr/bin/xwlbridge",
            Some("/usr/bin/foo"),
            None,
        );
        fs::write(legacy.join("foo.desktop"), &ours).unwrap();
        let foreign = "[Desktop Entry]\nType=Application\nName=Not ours\n";
        fs::write(apps.join("xwlbridge-foo.desktop"), foreign).unwrap();

        assert_eq!(migrate_generated(&apps).unwrap(), 0);
        assert_eq!(
            fs::read_to_string(apps.join("xwlbridge-foo.desktop")).unwrap(),
            foreign
        );
        assert_eq!(
            fs::read_to_string(legacy.join("foo.desktop")).unwrap(),
            ours
        );
        assert!(legacy.exists());
    }

    fn make_stale(path: &Path) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60))
            .unwrap();
    }

    #[test]
    fn generated_entries_whose_program_is_gone_are_removed() {
        let temp = TempDir::new();
        let (dir, path) = generated_at(
            &temp,
            "xwlbridge-gone.desktop",
            Some("/nonexistent/xwlbridge-app"),
        );
        assert_eq!(clean_generated(&dir).unwrap(), 1);
        assert!(!path.exists());
        assert!(dir.exists(), "the applications directory itself stays");
    }

    #[test]
    fn generated_entries_whose_program_exists_are_kept() {
        let temp = TempDir::new();
        let (dir, path) = generated_at(&temp, "sh.desktop", Some("/bin/sh"));
        assert_eq!(clean_generated(&dir).unwrap(), 0);
        assert!(path.exists());
        let (_, bare) = generated_at(&temp, "bare.desktop", Some("sh"));
        assert_eq!(clean_generated(&dir).unwrap(), 0);
        assert!(bare.exists());
    }

    #[test]
    fn stale_generated_entries_are_removed() {
        let temp = TempDir::new();
        let (dir, path) = generated_at(&temp, "sh.desktop", Some("/bin/sh"));
        make_stale(&path);
        assert_eq!(clean_generated(&dir).unwrap(), 1);
        assert!(!path.exists());
    }

    #[test]
    fn an_entry_in_use_outlives_the_thirty_days_and_an_unused_one_does_not() {
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let temp = TempDir::new();
        let (dir, used) = generated_at(&temp, "xwlbridge-used.desktop", Some("/bin/sh"));
        let (_, unused) = generated_at(&temp, "xwlbridge-unused.desktop", Some("/bin/sh"));
        let uses = temp.path.join("xwlbridge/used");
        let now = SystemTime::now();
        let set = |path: &Path, at| {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(at).unwrap();
        };
        let time = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
        // both were written 31 days ago; one app shows windows today: one
        // write, and none for its other windows of the day
        for path in [&used, &unused] {
            set(path, now - 31 * DAY);
        }
        assert!(record_use(&dir, &used, now).unwrap());
        let record = uses.join("xwlbridge-used.desktop");
        let recorded = time(&record);
        assert!(!record_use(&dir, &used, now + DAY / 2).unwrap());
        assert_eq!(time(&record), recorded);
        // (the entry itself is not touched: GNOME would load every app again)
        assert_eq!(time(&used), now - 31 * DAY);
        assert_eq!(clean_generated(&dir).unwrap(), 1);
        assert!(used.exists() && !unused.exists());
        // the next day's first window is a write again
        assert!(record_use(&dir, &used, now + DAY).unwrap());
        assert!(time(&record) > recorded);
        // not used any more: gone 30 days after the last use, its record too
        set(&record, now - 29 * DAY);
        assert_eq!(clean_generated(&dir).unwrap(), 0);
        assert!(used.exists());
        set(&record, now - 31 * DAY);
        assert_eq!(clean_generated(&dir).unwrap(), 1);
        assert!(!used.exists() && !record.exists());
    }

    #[test]
    fn only_a_generated_entrys_use_is_recorded() {
        let temp = TempDir::new();
        let dir = temp.applications("applications");
        let foreign = dir.join("xwlbridge-foreign.desktop");
        fs::write(
            &foreign,
            "[Desktop Entry]\nType=Application\nName=Not ours\n",
        )
        .unwrap();
        make_stale(&foreign);
        let now = SystemTime::now();
        assert!(!record_use(&dir, &foreign, now).unwrap());
        assert!(!record_use(&dir, &dir.join("xwlbridge-none.desktop"), now).unwrap());
        assert!(!temp.path.join("xwlbridge").exists());
        // a new entry was written today: that is its use
        let (_, new) = generated_at(&temp, "xwlbridge-new.desktop", Some("/bin/sh"));
        assert!(!record_use(&dir, &new, now).unwrap());
    }

    #[test]
    fn a_file_without_the_marker_is_kept_byte_identical() {
        let temp = TempDir::new();
        let dir = temp.path.join("applications");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("foreign.desktop");
        let foreign = "[Desktop Entry]\nType=Application\nName=Not ours\nExec=\"/nonexistent/app\" run \"x\"\n";
        fs::write(&path, foreign).unwrap();
        make_stale(&path);
        assert_eq!(clean_generated(&dir).unwrap(), 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), foreign);
    }

    #[test]
    fn a_symlink_is_neither_followed_nor_removed() {
        let temp = TempDir::new();
        let dir = temp.path.join("applications");
        fs::create_dir_all(&dir).unwrap();
        let target = temp.path.join("outside.desktop");
        fs::write(
            &target,
            generated_entry(
                "foo",
                "Foo",
                "/usr/bin/xwlbridge",
                Some("/nonexistent/app"),
                None,
            ),
        )
        .unwrap();
        let link = dir.join("link.desktop");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(clean_generated(&dir).unwrap(), 0);
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(target.exists());
        assert!(dir.exists());
    }

    #[test]
    fn no_exec_entries_are_kept_until_stale() {
        let temp = TempDir::new();
        let (dir, path) = generated_at(&temp, "noexec.desktop", None);
        assert_eq!(clean_generated(&dir).unwrap(), 0);
        assert!(path.exists());
        make_stale(&path);
        assert_eq!(clean_generated(&dir).unwrap(), 1);
        assert!(!path.exists());
    }

    #[test]
    fn generated_exec_argv_reads_back_all_of_generated_entry() {
        let entry = generated_entry(
            "app.id",
            "My App",
            "/opt/x wlbridge",
            Some("a b\"$%\\c"),
            None,
        );
        assert!(matches!(
            generated_exec(&entry),
            GeneratedExec::Program(ref p) if p == "a b\"$%\\c"
        ));
        let noexec = generated_entry("foo", "Foo", "/usr/bin/xwlbridge", None, None);
        assert!(matches!(generated_exec(&noexec), GeneratedExec::NoExec));
    }
    fn icon_words(sizes: &[(u32, u32, u32)]) -> Vec<u32> {
        let mut words = Vec::new();
        for &(w, h, argb) in sizes {
            words.push(w);
            words.push(h);
            words.extend(std::iter::repeat_n(argb, (w * h) as usize));
        }
        words
    }

    fn a_red_icon(side: u32) -> NetWmIcon {
        NetWmIcon {
            width: side,
            height: side,
            argb: vec![0xffff_0000; (side * side) as usize],
        }
    }

    #[test]
    fn one_net_wm_icon_image_is_parsed() {
        let icons = parse_net_wm_icon(&icon_words(&[(2, 1, 0x8012_3456)]));
        assert_eq!(icons.len(), 1);
        assert_eq!((icons[0].width, icons[0].height), (2, 1));
        assert_eq!(icons[0].argb, [0x8012_3456, 0x8012_3456]);
        assert_eq!(
            icons[0].rgba(),
            [0x12, 0x34, 0x56, 0x80, 0x12, 0x34, 0x56, 0x80]
        );
    }

    #[test]
    fn the_net_wm_icon_closest_to_256_wins() {
        let icons = parse_net_wm_icon(&icon_words(&[
            (16, 16, 1),
            (48, 48, 2),
            (256, 256, 3),
            (512, 512, 4),
        ]));
        assert_eq!(pick_net_wm_icon(&icons).unwrap().width, 256);
        let icons = parse_net_wm_icon(&icon_words(&[(16, 16, 1), (32, 32, 2), (128, 128, 3)]));
        assert_eq!(pick_net_wm_icon(&icons).unwrap().width, 128);
        let icons = parse_net_wm_icon(&icon_words(&[(16, 16, 1), (256, 128, 2), (256, 256, 3)]));
        assert_eq!(
            pick_net_wm_icon(&icons).unwrap().height,
            256,
            "the larger on a tie"
        );
    }

    #[test]
    fn truncated_net_wm_icon_data_stops_at_the_last_whole_image() {
        let mut words = icon_words(&[(2, 2, 1)]);
        words.extend_from_slice(&[2, 2, 2, 2, 2]);
        let icons = parse_net_wm_icon(&words);
        assert_eq!(icons.len(), 1);
        assert_eq!(icons[0].width, 2);
        assert!(parse_net_wm_icon(&[2, 2, 7]).is_empty());
        assert!(parse_net_wm_icon(&[]).is_empty());
    }

    #[test]
    fn zero_sized_and_oversized_net_wm_icons_are_skipped() {
        let mut words = vec![0, 0];
        words.extend(icon_words(&[(1, 1, 9)]));
        let icons = parse_net_wm_icon(&words);
        assert_eq!(icons.len(), 1);
        assert_eq!(icons[0].argb, [9]);

        let mut words = icon_words(&[(2, 2, 1)]);
        words.extend_from_slice(&[2048, 2048]);
        words.extend(std::iter::repeat_n(0, 2048 * 2048));
        let icons = parse_net_wm_icon(&words);
        assert_eq!(icons.len(), 1, "the 2048 px image is refused");
    }

    #[test]
    fn a_written_icon_is_a_hashed_png_and_the_entry_names_it_absolutely() {
        let temp = TempDir::new();
        let icon = a_red_icon(4);
        let path = write_icon(&temp.path, "foo", &icon).unwrap();
        assert!(path.is_absolute());
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap(),
            format!("xwlbridge-foo-{}.png", icon.hash8())
        );
        assert!(path.starts_with(temp.path.join("icons/hicolor/4x4/apps")));
        assert!(path.is_file());
        assert_eq!(
            &fs::read(&path).unwrap()[..8],
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
        );

        let entry = generated_entry("foo", "Foo", "/usr/bin/xwlbridge", None, Some(&path));
        assert!(
            entry.contains(&format!("Icon={}\n", path.display())),
            "{entry}"
        );
        assert_eq!(generated_icon(&entry).as_deref(), Some(path.as_path()));
        let plain = generated_entry("foo", "Foo", "/usr/bin/xwlbridge", None, None);
        assert!(!plain.contains("Icon="), "{plain}");
    }

    #[test]
    fn clean_generated_removes_entries_in_both_places_and_no_foreign_file() {
        let temp = TempDir::new();
        let apps = temp.applications("applications");
        let legacy = apps.join("xwlbridge");
        fs::create_dir_all(&legacy).unwrap();
        let top = apps.join("xwlbridge-top.desktop");
        let old = legacy.join("old.desktop");
        let top_foreign = apps.join("xwlbridge-foreign.desktop");
        let old_foreign = legacy.join("foreign.desktop");
        let entry = generated_entry(
            "top",
            "Top",
            "/usr/bin/xwlbridge",
            Some("/nonexistent/top"),
            None,
        );
        fs::write(&top, &entry).unwrap();
        let old_entry = generated_entry(
            "old",
            "Old",
            "/usr/bin/xwlbridge",
            Some("/nonexistent/old"),
            None,
        );
        fs::write(&old, &old_entry).unwrap();
        fs::write(
            &top_foreign,
            "[Desktop Entry]\nType=Application\nName=Not ours\n",
        )
        .unwrap();
        fs::write(
            &old_foreign,
            "[Desktop Entry]\nType=Application\nName=Not ours\n",
        )
        .unwrap();

        assert_eq!(clean_generated(&apps).unwrap(), 2);
        assert!(!top.exists());
        assert!(!old.exists());
        assert!(top_foreign.exists());
        assert!(old_foreign.exists());
        assert!(apps.exists(), "the applications directory itself stays");
        assert!(legacy.exists(), "a foreign file keeps the old directory");
    }

    #[test]
    fn clean_generated_removes_the_entrys_icon_and_no_other_png() {
        let temp = TempDir::new();
        let apps = temp.applications("apps");
        let icon = a_red_icon(3);
        let png = write_icon(&temp.path, "foo", &icon).unwrap();
        let foreign = png.parent().unwrap().join("xwlbridge-other.png");
        fs::write(&foreign, b"not ours").unwrap();
        let other = png.parent().unwrap().join("other.png");
        fs::write(&other, b"not ours either").unwrap();
        let path = apps.join("xwlbridge-foo.desktop");
        let entry = generated_entry("foo", "Foo", "/bin/sh", None, Some(&png));
        write_generated(&path, &entry).unwrap();
        make_stale(&path);
        assert_eq!(clean_generated(&apps).unwrap(), 1);
        assert!(!path.exists());
        assert!(!png.exists(), "the generated entry's PNG goes too");
        assert!(foreign.exists(), "another bridge PNG is not touched");
        assert!(other.exists(), "another app's PNG is not touched");
    }

    #[test]
    fn the_start_sweep_removes_a_stopped_bridges_early_entries_only() {
        // V36 T8: a list naming entries, whose owner no longer runs: the start
        // removes the entries still as written (and their PNGs) and the list;
        // an entry rewritten since, a generated entry on no list, and a
        // running bridge's list and entries stay. A list of this pid with
        // another start time is a stopped bridge's (a reused pid).
        let tmp = TempDir::new();
        let apps = tmp.applications("applications");
        let lists = tmp.path.join(EARLY_LIST_DIR);
        let png = tmp
            .path
            .join("icons/hicolor/64x64/apps/xwlbridge-Dead-0011223344556677.png");
        fs::create_dir_all(png.parent().unwrap()).unwrap();
        fs::write(&png, b"png").unwrap();
        let entry = |name: &str, icon: Option<&Path>| {
            let path = apps.join(format!("xwlbridge-{name}.desktop"));
            let contents = generated_entry(name, name, "/opt/xwlbridge", Some("/bin/sh"), icon);
            fs::write(&path, &contents).unwrap();
            (path, contents)
        };
        let (dead, dead_c) = entry("Dead", Some(&png));
        let (changed, _) = entry("Changed", None);
        let (live, live_c) = entry("Live", None);
        let (other, _) = entry("Other", None);
        let me = EarlyOwner::current().unwrap();
        let stopped = EarlyOwner {
            pid: 0x7fff_fff0,
            start: 1,
        };
        assert!(!stopped.running());
        assert!(me.running());
        let stopped_list = early_list_path(&lists, stopped);
        write_early_list(
            &stopped_list,
            stopped,
            &[
                (entry_hash(&dead_c), dead.as_path()),
                (entry_hash("what was written then"), changed.as_path()),
            ],
        )
        .unwrap();
        let live_list = early_list_path(&lists, me);
        write_early_list(&live_list, me, &[(entry_hash(&live_c), live.as_path())]).unwrap();

        assert_eq!(sweep_early_lists(&lists), 1);
        assert!(!dead.exists(), "a stopped bridge's early entry goes");
        assert!(!png.exists(), "with its PNG");
        assert!(!stopped_list.exists(), "and its list");
        assert!(changed.exists(), "an entry rewritten since stays");
        assert!(other.exists(), "an entry on no list stays");
        assert!(live.exists(), "a running bridge's entry stays");
        assert!(live_list.exists(), "and its list");

        let reused = EarlyOwner {
            pid: me.pid,
            start: me.start + 1,
        };
        write_early_list(&live_list, reused, &[(entry_hash(&live_c), live.as_path())]).unwrap();
        assert_eq!(sweep_early_lists(&lists), 1);
        assert!(!live.exists());
        assert!(!live_list.exists());
        // an empty list is no file
        write_early_list(&live_list, me, &[]).unwrap();
        assert!(!live_list.exists());
    }
}
