//! V36: a generated entry written before its window maps, when the bridge can
//! tell that the window is a top-level being prepared for its show.
//!
//! GNOME Shell loads a new `.desktop` file only when its app cache's debounce
//! runs out (`src/shell-app-cache.c`, gnome-shell 50.1: `DEFAULT_TIMEOUT_SECONDS`
//! 5, restarted by each `GAppInfoMonitor` change, then `g_app_info_get_all` in
//! a thread), and every lookup reads that cache. A window shown before then is
//! the generic window-backed app first and regroups ~5 s later. An app whose
//! top-level is prepared seconds before its show (Electron's `show: false`, a
//! frame packed long before `setVisible`, a slow start) is in its own app from
//! its first frame when its entry is written early enough.
//!
//! X has no "will map" signal, so every early write is a guess, made only when
//! all of these hold [`EARLY_ENTRY_DELAY`] after the last change of the
//! window's `WM_CLASS`, `_NET_WM_ICON`, `WM_NORMAL_HINTS`,
//! `_NET_WM_WINDOW_TYPE`, `WM_CLIENT_LEADER` or `WM_HINTS` (armed at its
//! CreateNotify too; a map before then cancels it and the map path writes as
//! before):
//! 1. still an existing, unmapped, InputOutput, not override-redirect direct
//!    child of the root, not the bridge's own and not shown;
//! 2. a `WM_CLASS` with a non-empty class half (an instance-only identity is
//!    PyGObject's leader's);
//! 3. prepared for management: `WM_NORMAL_HINTS` or `_NET_WM_WINDOW_TYPE`
//!    (ICCCM 4.1.2.3: a client sets its normal hints before it maps);
//! 4. not a leader: not its own `WM_CLIENT_LEADER` without a window type (a
//!    GDK leader), not named as `WM_CLIENT_LEADER` or `WM_HINTS`
//!    `window_group` by another window of its client, and no `_XEMBED_INFO`
//!    (a tray icon before it is docked);
//! 5. its app id matches no entry, or the match is this client's own early
//!    entry (then refreshed, written only when its contents differ).
//!
//! Such an entry is provisional until a shown toplevel has its app id. Until
//! then it is removed (only while it is still the file this bridge wrote)
//! when its window is destroyed or reparented away and no other prepared
//! window of the client has the app id, when its window's `WM_CLASS` names
//! another app, and when the bridge exits. Each bridge lists its provisional
//! entries in `<data home>/xwlbridge/early-entries.<pid>`, outside
//! `applications/`, so the next start removes those a killed bridge left.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, MapState, Window, WindowClass};

use super::State;
use crate::xvfb::identity;

/// How long after the last change of a candidate's identity and management
/// properties the early write is decided: long enough that a toolkit's burst
/// (`WM_CLASS`, hints, `_NET_WM_ICON`, a few milliseconds apart) is one
/// write, short enough to cost the regroup little.
pub(super) const EARLY_ENTRY_DELAY: Duration = Duration::from_millis(250);

/// How long the generated entry of a shown window waits for the window's
/// first frame before it is written anyway (`State::pending_entries_due`).
pub(super) const PENDING_ENTRY_BOUND: Duration = Duration::from_millis(100);

/// An early entry no shown window has used yet.
#[derive(Clone, Debug)]
pub(super) struct Provisional {
    pub app_id: String,
    pub path: PathBuf,
    /// The X client of the window it was written for.
    pub client: u32,
    /// The unmapped window it is kept for.
    pub writer: Window,
    /// What the bridge wrote (the file is removed only while it is this).
    pub contents: String,
}

/// This bridge's provisional entries and their list; shared with the exit
/// path ([`withdraw_early_entries`]).
#[derive(Debug, Default)]
pub(super) struct ProvisionalSet {
    pub entries: Vec<Provisional>,
    /// `<data home>/xwlbridge/early-entries.<pid>`, from the first record on.
    list: Option<PathBuf>,
    owner: Option<identity::EarlyOwner>,
    /// The bridge is exiting: no more early entries.
    closed: bool,
}

impl ProvisionalSet {
    /// Rewrites the list for the entries now recorded (removed when there are
    /// none). `data_home` names it at the first save.
    fn save(&mut self, data_home: Option<&Path>) {
        if self.list.is_none() {
            let Some(home) = data_home else { return };
            let Some(owner) = identity::EarlyOwner::current() else {
                return;
            };
            self.owner = Some(owner);
            self.list = Some(identity::early_list_path(
                &home.join(identity::EARLY_LIST_DIR),
                owner,
            ));
        }
        let (Some(list), Some(owner)) = (&self.list, self.owner) else {
            return;
        };
        let lines: Vec<(u64, &Path)> = self
            .entries
            .iter()
            .map(|p| (identity::entry_hash(&p.contents), p.path.as_path()))
            .collect();
        if let Err(e) = identity::write_early_list(list, owner, &lines) {
            crate::vlog!("-showwindows: can't write {}: {e}", list.display());
        }
    }

    /// Removes every provisional entry (still ours and unchanged) and the
    /// list; no early entry is written after this. Returns how many entries
    /// went.
    pub(super) fn withdraw(&mut self) -> usize {
        self.closed = true;
        let mut removed = 0;
        for p in std::mem::take(&mut self.entries) {
            if identity::remove_early_entry(&p.path, identity::entry_hash(&p.contents)) {
                removed += 1;
            }
        }
        self.save(None);
        removed
    }
}

/// The running bridge's set, for [`withdraw_early_entries`].
static EARLY: Mutex<Option<Arc<Mutex<ProvisionalSet>>>> = Mutex::new(None);

/// Makes `set` the one a clean exit withdraws.
pub(super) fn register(set: &Arc<Mutex<ProvisionalSet>>) {
    *EARLY.lock().unwrap_or_else(PoisonError::into_inner) = Some(set.clone());
}

/// At a clean exit: removes the bridge's provisional entries (no window of
/// their app was shown). A killed bridge's are removed at its next start.
pub fn withdraw_early_entries() {
    let set = EARLY.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(set) = set {
        let n = set
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .withdraw();
        if n > 0 {
            crate::vlog!(
                "-showwindows: removed {n} early desktop entry(s) no window was shown for"
            );
        }
    }
}

impl State {
    fn provisional(&self) -> std::sync::MutexGuard<'_, ProvisionalSet> {
        self.provisional
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A new top-level (CreateNotify, not override-redirect): its early write
    /// is decided [`EARLY_ENTRY_DELAY`] from now.
    pub(super) fn early_arm(&mut self, w: Window) {
        if !self.desktop_files || self.screen_mode() || self.windows.contains_key(&w) {
            return;
        }
        let at = Instant::now() + self.early_delay;
        self.early_windows.insert(w, Some(at));
    }

    /// A property of `w` changed: an unshown candidate's decision moves to
    /// [`EARLY_ENTRY_DELAY`] after a change of its identity or management
    /// properties, and a provisional entry whose window now names another app
    /// goes (that app gets its own decision).
    pub(super) fn early_property(&mut self, w: Window, atom: u32) {
        let a = &self.atoms;
        let watched = atom == u32::from(AtomEnum::WM_CLASS)
            || atom == u32::from(AtomEnum::WM_NORMAL_HINTS)
            || atom == u32::from(AtomEnum::WM_HINTS)
            || atom == a.net_wm_icon
            || atom == a.net_wm_window_type
            || atom == a.wm_client_leader;
        if !watched {
            return;
        }
        if atom == u32::from(AtomEnum::WM_CLASS) {
            let written: Vec<String> = self
                .provisional()
                .entries
                .iter()
                .filter(|p| p.writer == w)
                .map(|p| p.app_id.clone())
                .collect();
            for app_id in written {
                let (instance, class) = self.wm_class(w);
                if identity::app_id(self.desktop_index(), &instance, &class) != app_id {
                    self.early_hand_over(w, &app_id);
                }
            }
        }
        if !self.windows.contains_key(&w)
            && let Some(at) = self.early_windows.get_mut(&w)
        {
            *at = Some(Instant::now() + self.early_delay);
        }
    }

    /// `w` mapped: the map path writes its entry (after its first frame:
    /// `pending_entries_due`), as before.
    pub(super) fn early_mapped(&mut self, w: Window) {
        self.early_windows.remove(&w);
    }

    /// `w` was destroyed or reparented away from the root: no early write for
    /// it, and an entry it kept goes unless another prepared window of its
    /// client has the same app id.
    pub(super) fn early_gone(&mut self, w: Window) {
        self.early_windows.remove(&w);
        let written: Vec<String> = self
            .provisional()
            .entries
            .iter()
            .filter(|p| p.writer == w)
            .map(|p| p.app_id.clone())
            .collect();
        for app_id in written {
            self.early_hand_over(w, &app_id);
        }
    }

    /// The provisional entry `app_id` that `w` kept: kept on for another
    /// unshown, eligible root child of the same client with that app id (a
    /// window re-made before its show), else removed.
    fn early_hand_over(&mut self, w: Window, app_id: &str) {
        let client = self.client_of(w);
        let others: Vec<Window> = self
            .early_windows
            .keys()
            .copied()
            .filter(|&c| c != w && self.client_of(c) == client)
            .collect();
        let heir = others
            .into_iter()
            .find(|&c| self.early_eligible(c).is_some_and(|(id, _)| id == app_id));
        if let Some(heir) = heir {
            for p in &mut self.provisional().entries {
                if p.writer == w && p.app_id == app_id {
                    p.writer = heir;
                }
            }
            crate::vlog!(
                "-showwindows: the early entry of {app_id:?} is kept for {heir:#x} ({w:#x} is gone)"
            );
            return;
        }
        self.remove_provisional(app_id);
    }

    /// Removes the provisional entry `app_id`: its file and PNG while they
    /// are what this bridge wrote, and its list line.
    fn remove_provisional(&mut self, app_id: &str) {
        let data_home = self.generated_data_home();
        let gone: Vec<Provisional> = {
            let mut set = self.provisional();
            let (gone, kept) = std::mem::take(&mut set.entries)
                .into_iter()
                .partition(|p| p.app_id == app_id);
            set.entries = kept;
            set.save(data_home.as_deref());
            gone
        };
        for p in gone {
            if identity::remove_early_entry(&p.path, identity::entry_hash(&p.contents)) {
                crate::log!(
                    "-showwindows: removed {}: no window of {app_id:?} was shown",
                    p.path.display()
                );
                if let Some(name) = identity::generated_file_name(app_id) {
                    self.desktop_icons.remove(&name);
                }
                self.desktop_index = None;
                self.desktop_index_checked = None;
            }
        }
    }

    /// Whether `app_id`'s entry is a provisional one this bridge wrote for a
    /// window of `client`.
    pub(super) fn own_provisional(&self, app_id: &str, client: u32) -> bool {
        self.provisional()
            .entries
            .iter()
            .any(|p| p.app_id == app_id && p.client == client)
    }

    /// A toplevel with `app_id` is shown: its provisional entry (any client's)
    /// is in use and lives on like any generated entry.
    pub(super) fn confirm_provisional(&mut self, app_id: &str) {
        let data_home = self.generated_data_home();
        let mut set = self.provisional();
        let before = set.entries.len();
        set.entries.retain(|p| p.app_id != app_id);
        if set.entries.len() != before {
            set.save(data_home.as_deref());
            crate::vlog!("-showwindows: the early entry of {app_id:?} is in use");
        }
    }

    /// The generated entries of shown windows that are due: written once the
    /// window's first frame is committed (`frames >= 1`), or
    /// `pending_entry_bound` after its show (a window that never draws). The
    /// write (the entry and its icon, each synced) is 2-3 ms, more on a slow
    /// disk; GNOME loads a new entry about 5 s after it appears, so the
    /// first frame need not wait for it, and the reverse thread does not
    /// either: what the live window gives is read here, the I/O is a job of
    /// the writer thread (`entryio`), whose answer is worked at the top of a
    /// later turn (`entry_writes_done`). The loop calls this first in its
    /// turn, after the previous turn's flush. The entry of a window that is
    /// gone (hidden or destroyed before its first frame) goes to another shown
    /// window of its app, which show() gave none (one pending entry per app),
    /// else it is dropped: its write would read no argv0 and no icon from the
    /// live window, and such a degraded entry would match the app from then
    /// on; the app's next unmatched map writes the whole one.
    pub(super) fn pending_entries_due(&mut self) {
        if self.pending_entries.is_empty() {
            return;
        }
        let now = Instant::now();
        for (w, app_id, class, shown_at) in std::mem::take(&mut self.pending_entries) {
            // (the window, or another shown window of its app: see above)
            let Some(w) = self.windows.contains_key(&w).then_some(w).or_else(|| {
                let of_app = self.windows.iter().filter(|(_, s)| s.app_id == app_id);
                of_app.map(|(&x, _)| x).min()
            }) else {
                continue;
            };
            let frames = self.windows[&w].frames;
            if frames >= 1 || now.saturating_duration_since(shown_at) >= self.pending_entry_bound {
                #[cfg(test)]
                self.entry_written_at_frames.push(frames);
                self.queue_generated_desktop(w, &app_id, &class);
            } else {
                self.pending_entries.push((w, app_id, class, shown_at));
            }
        }
    }

    /// How long the main loop may sleep before a pending entry is due: 0
    /// once one is (its window's first frame, or its window gone), else
    /// until the oldest one's bound.
    pub(super) fn pending_entry_timeout_ms(&self) -> Option<i32> {
        let now = Instant::now();
        let mut next: Option<i32> = None;
        for (w, _, _, shown_at) in &self.pending_entries {
            if self.windows.get(w).is_none_or(|s| s.frames >= 1) {
                return Some(0);
            }
            let ms = (*shown_at + self.pending_entry_bound)
                .saturating_duration_since(now)
                .as_micros()
                .div_ceil(1000)
                .min(1000) as i32;
            next = Some(next.map_or(ms, |n| n.min(ms)));
        }
        next
    }

    /// The early writes whose deadline has passed.
    pub(super) fn early_entries_due(&mut self) {
        if self.early_windows.is_empty() {
            return;
        }
        let now = Instant::now();
        let due: Vec<Window> = self
            .early_windows
            .iter()
            .filter(|(_, at)| at.is_some_and(|at| at <= now))
            .map(|(w, _)| *w)
            .collect();
        for w in due {
            if let Some(at) = self.early_windows.get_mut(&w) {
                *at = None;
            }
            self.early_write(w);
        }
    }

    /// How long the main loop may sleep before an early write is due.
    pub(super) fn early_entry_timeout_ms(&self) -> Option<i32> {
        let next = self.early_windows.values().flatten().min()?;
        Some(
            next.saturating_duration_since(Instant::now())
                .as_micros()
                .div_ceil(1000)
                .min(1000) as i32,
        )
    }

    /// The early write for `w`, when it is eligible.
    fn early_write(&mut self, w: Window) {
        let Some((app_id, class)) = self.early_eligible(w) else {
            return;
        };
        let client = self.client_of(w);
        let Some(written) = self.ensure_generated_desktop(w, &app_id, &class) else {
            return;
        };
        let data_home = self.generated_data_home();
        match written.outcome {
            identity::WriteOutcome::Created => {
                let mut set = self.provisional();
                if set.closed {
                    drop(set);
                    identity::remove_early_entry(
                        &written.path,
                        identity::entry_hash(&written.contents),
                    );
                    return;
                }
                set.entries.retain(|p| p.app_id != app_id);
                set.entries.push(Provisional {
                    app_id: app_id.clone(),
                    path: written.path.clone(),
                    client,
                    writer: w,
                    contents: written.contents,
                });
                set.save(data_home.as_deref());
                drop(set);
                crate::vlog!(
                    "-showwindows: {} is written before {w:#x} maps (kept only if a window of {app_id:?} is shown)",
                    written.path.display()
                );
            }
            identity::WriteOutcome::Rewritten => {
                let mut set = self.provisional();
                if let Some(p) = set
                    .entries
                    .iter_mut()
                    .find(|p| p.app_id == app_id && p.client == client)
                {
                    p.contents = written.contents;
                    set.save(data_home.as_deref());
                }
            }
            identity::WriteOutcome::Unchanged | identity::WriteOutcome::NotOurs => {}
        }
    }

    /// Whether `w` gets an early entry now (the rules in the module's
    /// documentation): its app id and `WM_CLASS` class when it does.
    pub(super) fn early_eligible(&mut self, w: Window) -> Option<(String, String)> {
        if !self.desktop_files
            || self.screen_mode()
            || w == self.root
            || self.bridge_window(w)
            || self.windows.contains_key(&w)
        {
            return None;
        }
        // 1: an existing, unmapped InputOutput root child that a window
        // manager would manage at its map (mutter never manages InputOnly)
        let attrs = self.x.get_window_attributes(w).ok()?.reply().ok()?;
        if attrs.map_state != MapState::UNMAPPED
            || attrs.override_redirect
            || attrs.class != WindowClass::INPUT_OUTPUT
        {
            return None;
        }
        if self.x.query_tree(w).ok()?.reply().ok()?.parent != self.root {
            return None;
        }
        // 2: both halves of the identity
        let (instance, class) = self.wm_class(w);
        if class.is_empty() {
            return None;
        }
        // 3: prepared for management
        let typed = self.has_property(w, self.atoms.net_wm_window_type);
        if !typed && !self.has_property(w, u32::from(AtomEnum::WM_NORMAL_HINTS)) {
            return None;
        }
        // 4: not a leader nor an embed client
        if !typed && self.window_property(w, self.atoms.wm_client_leader) == Some(w) {
            return None;
        }
        if self.has_property(w, self.atoms.xembed_info) {
            return None;
        }
        let client = self.client_of(w);
        let siblings: Vec<Window> = self
            .x
            .query_tree(self.root)
            .ok()?
            .reply()
            .ok()?
            .children
            .into_iter()
            .filter(|&c| c != w && self.client_of(c) == client)
            .collect();
        for c in siblings {
            if self.window_property(c, self.atoms.wm_client_leader) == Some(w) {
                return None;
            }
            let hints = self.wm_hints(c);
            const WINDOW_GROUP_HINT: u32 = 1 << 6;
            if hints.len() >= 9 && hints[0] & WINDOW_GROUP_HINT != 0 && hints[8] == w {
                return None;
            }
        }
        // 5: no entry for it yet, or this client's own early one
        let app_id = identity::app_id(self.desktop_index(), &instance, &class);
        if app_id.is_empty() || app_id == super::SCREEN_APP_ID {
            return None;
        }
        if self.desktop_index().resolve(&instance, &class).is_some() {
            if !self.own_provisional(&app_id, client) {
                return None;
            }
        } else if self
            .generated_applications_dir()
            .and_then(|dir| identity::generated_path(&dir, &app_id))
            .is_some_and(|path| path.exists())
        {
            // a file the index has not seen yet (another bridge's, just
            // written): the map path decides, as before
            return None;
        }
        Some((app_id, class))
    }

    /// Whether `w` has the property `atom` (of any type, even empty).
    fn has_property(&self, w: Window, atom: u32) -> bool {
        self.x
            .get_property(false, w, atom, AtomEnum::ANY, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.type_ != u32::from(AtomEnum::NONE))
    }

    /// The first value of `w`'s WINDOW property `atom`, as it is (itself
    /// included).
    fn window_property(&self, w: Window, atom: u32) -> Option<Window> {
        self.x
            .get_property(false, w, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }
}
