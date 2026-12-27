//! The generated entries' file I/O, off the reverse thread (v_entryio).
//!
//! An app no installed entry matches gets a hidden `.desktop` entry of its
//! own, and the entry's icon is a PNG beside it: each is a temporary file, a
//! `write`, an `fsync` and a rename (`identity::write_atomic`). On the
//! development machine that is 2-3 ms for the two files, and tens of
//! milliseconds on a slow disk, and the reverse thread, which also reads the
//! X events and answers the compositor, waited for it in the turn that wrote
//! (v_firstframe moved the write after the window's first frame; this moves
//! the I/O off the thread).
//!
//! The split is by what needs the live window. The reverse thread prepares a
//! [`Job`] from it (the app's argv0 through X-Resource, its `_NET_WM_ICON`
//! and whether that picture is a new one: X round trips, which only it can
//! make), and a writer thread of its own does the rest in the order the jobs
//! came: the icon's PNG, the entry's text, its write and the old icon's
//! removal ([`Job::run`]). The writer answers with a [`Done`] and raises an
//! eventfd that the reverse loop polls; the thread works the answer at the top
//! of its next turn (`State::generated_entries_turn`), and only then does what
//! follows a write: the app index is rebuilt and the app id is sent again at
//! 1 s, 3 s and 8 s (`State::entry_landed`). The entry is on disk before the
//! desktop is told about it, as when the write was inline; a slow disk
//! delays the resends, not the windows.
//!
//! Until its answer is worked, a write counts as in flight
//! ([`Writer::busy_with`]): show() adds no second pending entry for the app
//! (the index does not list the file yet, and a second write would rewrite
//! the entry: the one-entry-per-app rule), and a `_NET_WM_ICON` change that
//! arrives meanwhile is remembered and refreshed once the entry has landed.
//!
//! The thread also records, at most once a day for an entry, that a window of
//! the entry's app is shown (`State::entry_used`), so that the sweep of the
//! unused entries keeps it.
//!
//! One thread serves all jobs, started at the first one (a bridge that never
//! uses an entry has none), so two writes of one file never run at once. One
//! job that panics is that job's failure and not the thread's ([`work`]): it is
//! answered as the failed write [`Job::run`] answers an I/O error, so the loop
//! takes the app's count with its answer and the app can still get an entry,
//! and the thread goes on with the jobs after it. The V36 early write keeps its
//! inline write (`State::ensure_generated_desktop`: its provisional-entry
//! bookkeeping needs the outcome before the window can be shown or destroyed);
//! it first lets the jobs in flight land.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::SystemTime;

use x11rb::protocol::xproto::Window;

use super::State;
use crate::xvfb::identity;

/// What the entry's icon is to be: read from the live window on the reverse
/// thread (nothing to write when it is the picture the entry already has).
pub(super) enum IconPlan {
    /// No file to write: the entry names this icon (none: the generic one).
    Keep(Option<PathBuf>),
    /// A new picture, or none now: its PNG is written, and a previous one
    /// goes once the entry names the new one.
    Write(IconWrite),
}

pub(super) struct IconWrite {
    pub data_home: PathBuf,
    /// The picture and its [`identity::NetWmIcon::hash`], or none when the
    /// window has no icon now.
    pub icon: Option<(identity::NetWmIcon, u64)>,
    /// The PNG the entry names now, if any.
    pub old: Option<PathBuf>,
}

/// One entry's write, prepared from its live window (`State::generated_job`).
pub(super) struct Job {
    pub window: Window,
    pub app_id: String,
    /// The icon's name: the entry's file name stem.
    pub name: String,
    pub path: PathBuf,
    pub shown_name: String,
    pub exec_bin: String,
    pub argv0: Option<String>,
    pub icon: IconPlan,
}

/// What a [`Job`] did to the icon: the state the reverse thread keeps for it
/// (`State::desktop_icons`).
pub(super) struct IconDone {
    pub hash: Option<u64>,
    pub path: Option<PathBuf>,
}

/// What a [`Job`] works on, kept for the answer a panicking job cannot give
/// (`Done::panicked`): a panic consumes the job with it.
struct Ident {
    pub window: Window,
    pub app_id: String,
    pub name: String,
    pub path: PathBuf,
}

impl Job {
    /// The job's identity: which window, which app, which entry. Three small
    /// clones, beside the two synced files a job writes.
    fn ident(&self) -> Ident {
        Ident {
            window: self.window,
            app_id: self.app_id.clone(),
            name: self.name.clone(),
            path: self.path.clone(),
        }
    }
}

/// A finished [`Job`].
pub(super) struct Done {
    pub window: Window,
    pub app_id: String,
    pub name: String,
    pub path: PathBuf,
    /// The contents the entry has (or would have had) now.
    pub contents: String,
    pub outcome: io::Result<identity::WriteOutcome>,
    /// Set when the icon was decided by this job (written, or none now).
    pub icon: Option<IconDone>,
}

impl Done {
    /// The answer of a job that died panicking: what a write that failed with an
    /// I/O error answers, so the loop reports it the same way (`entry_landed`'s
    /// one warning line, no write recorded, no resend armed), `take_done` takes
    /// the app's `in_flight` count with it, and nothing is claimed about the icon
    /// the dead job may or may not have written (`None`: the entry keeps the
    /// state it had, as for a PNG whose write failed). The contents are unknown,
    /// as they are for any failed write.
    fn panicked(ident: Ident, why: &str) -> Done {
        Done {
            window: ident.window,
            app_id: ident.app_id,
            name: ident.name,
            path: ident.path,
            contents: String::new(),
            outcome: Err(io::Error::other(format!(
                "its writer thread panicked: {why}"
            ))),
            icon: None,
        }
    }
}

impl Job {
    /// The I/O: the icon's PNG (a failed one leaves the entry the icon it
    /// had), the entry, then the previous PNG's removal. On the writer
    /// thread, or inline for the early write.
    pub(super) fn run(self) -> Done {
        let Job {
            window,
            app_id,
            name,
            path,
            shown_name,
            exec_bin,
            argv0,
            icon,
        } = self;
        let mut previous = None;
        let (icon_path, icon_done) = match icon {
            IconPlan::Keep(path) => (path, None),
            IconPlan::Write(IconWrite {
                data_home,
                icon: Some((icon, hash)),
                old,
            }) => match identity::write_icon(&data_home, &name, &icon) {
                Ok(png) => {
                    previous = old;
                    let done = IconDone {
                        hash: Some(hash),
                        path: Some(png.clone()),
                    };
                    (Some(png), Some(done))
                }
                Err(e) => {
                    crate::warning!("-showwindows: can't write the icon for {name}: {e}");
                    (old, None)
                }
            },
            IconPlan::Write(IconWrite {
                icon: None, old, ..
            }) => {
                previous = old;
                (
                    None,
                    Some(IconDone {
                        hash: None,
                        path: None,
                    }),
                )
            }
        };
        let contents = identity::generated_entry(
            &app_id,
            &shown_name,
            &exec_bin,
            argv0.as_deref(),
            icon_path.as_deref(),
        );
        let outcome = identity::write_generated(&path, &contents);
        // (the entry names the new picture now; the old one is unused)
        if let Some(previous) = previous
            && Some(&previous) != icon_path.as_ref()
        {
            identity::remove_icon(&previous);
        }
        Done {
            window,
            app_id,
            name,
            path,
            contents,
            outcome,
            icon: icon_done,
        }
    }
}

/// What the writer thread has finished, and the wake-up for the reverse
/// loop's poll.
struct Shared {
    finished: Mutex<Finished>,
    /// Signalled whenever a job finished or the thread ended.
    landed: Condvar,
    /// Readable while `Finished::raised`.
    wake: Option<OwnedFd>,
    /// Tests hold the thread's jobs here (a slow disk).
    #[cfg(test)]
    gate: Gate,
    /// Tests hold one job's death here (a job that panics).
    #[cfg(test)]
    panic: Mutex<Option<String>>,
}

#[derive(Default)]
struct Finished {
    done: VecDeque<Done>,
    /// The eventfd is readable (lowered when the answers are taken).
    raised: bool,
    /// The thread has ended: nothing more will finish. A job's panic is not
    /// such an end (`work` answers it as a failed write and goes on); only a
    /// panic outside the jobs, or the queue's end, is.
    exited: bool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Finished> {
        self.finished.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `done` for the reverse thread, wakes its poll and any waiter.
    fn finish(&self, done: Done) {
        let mut finished = self.lock();
        finished.done.push_back(done);
        // (under the lock, as `Writer::take_done` lowers it: a raise is
        // either taken with its answer or leaves its answer to the next turn)
        if !finished.raised
            && let Some(fd) = self.wake.as_ref()
        {
            let one: u64 = 1;
            // (an eventfd only refuses a write when its counter would overflow)
            unsafe { libc::write(fd.as_raw_fd(), (&one as *const u64).cast(), 8) };
            finished.raised = true;
        }
        drop(finished);
        self.landed.notify_all();
    }

    /// Tests: the job of the armed app dies here, inside the catch, once, as a
    /// defect in [`Job::run`] would.
    #[cfg(test)]
    fn panic_if_armed(&self, app_id: &str) {
        let armed = {
            let mut armed = self.panic.lock().unwrap_or_else(PoisonError::into_inner);
            if armed.as_deref() == Some(app_id) {
                armed.take()
            } else {
                None
            }
        };
        // (the arming is taken out before the panic: the app's next job runs)
        if let Some(app_id) = armed {
            panic!("the desktop entry writer panicked in {app_id:?}'s job (a test)");
        }
    }
}

/// What the writer thread is sent.
enum Task {
    Write(Job),
    /// The generated entry `path` in `applications` is in use now
    /// ([`identity::record_use`]). Nothing waits for it: it has no answer.
    Used {
        applications: PathBuf,
        path: PathBuf,
    },
}

/// Records an entry's use ([`Task::Used`]).
fn record_use(applications: &Path, path: &Path) {
    if let Err(e) = identity::record_use(applications, path, SystemTime::now()) {
        crate::vlog!(
            "-showwindows: can't record that {} is in use: {e}",
            path.display()
        );
    }
}

/// The writer thread and what the reverse thread knows of its jobs.
pub(super) struct Writer {
    shared: Arc<Shared>,
    /// None until the first job (and after the thread is gone).
    tx: Option<mpsc::Sender<Task>>,
    thread: Option<thread::JoinHandle<()>>,
    /// The jobs submitted and not yet taken, by app id.
    in_flight: HashMap<String, usize>,
}

impl Writer {
    pub(super) fn new() -> Writer {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        Writer {
            shared: Arc::new(Shared {
                finished: Mutex::new(Finished::default()),
                landed: Condvar::new(),
                wake: (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) }),
                #[cfg(test)]
                gate: Gate::default(),
                #[cfg(test)]
                panic: Mutex::new(None),
            }),
            tx: None,
            thread: None,
            in_flight: HashMap::new(),
        }
    }

    /// Readable once a job finished (the reverse thread polls it; -1 when
    /// there is no eventfd, which poll passes over).
    pub(super) fn fd(&self) -> RawFd {
        self.shared.wake.as_ref().map_or(-1, |fd| fd.as_raw_fd())
    }

    /// Hands `job` to the writer thread, which runs it after the jobs before
    /// it; without a thread (it could not be made) the job runs here.
    pub(super) fn submit(&mut self, job: Job) {
        *self.in_flight.entry(job.app_id.clone()).or_default() += 1;
        if self.tx.is_none() {
            self.start();
        }
        let job = match self.tx.as_ref() {
            Some(tx) => match tx.send(Task::Write(job)) {
                Ok(()) | Err(mpsc::SendError(Task::Used { .. })) => return,
                Err(mpsc::SendError(Task::Write(job))) => job,
            },
            None => job,
        };
        self.shared.finish(job.run());
    }

    /// A window of the app of the generated entry `path` in `applications` is
    /// shown: the thread records it (without a thread, this does).
    pub(super) fn used(&mut self, applications: PathBuf, path: PathBuf) {
        if self.tx.is_none() {
            self.start();
        }
        let task = Task::Used { applications, path };
        let unsent = match self.tx.as_ref() {
            Some(tx) => tx.send(task).err().map(|mpsc::SendError(task)| task),
            None => Some(task),
        };
        if let Some(Task::Used { applications, path }) = unsent {
            record_use(&applications, &path);
        }
    }

    fn start(&mut self) {
        let (tx, rx) = mpsc::channel();
        let shared = self.shared.clone();
        match thread::Builder::new()
            .name("xwlbridge-entryio".to_owned())
            .spawn(move || work(&shared, &rx))
        {
            Ok(handle) => {
                self.tx = Some(tx);
                self.thread = Some(handle);
            }
            Err(e) => crate::warning!("-showwindows: no thread for the desktop entries' I/O: {e}"),
        }
    }

    /// Whether a write for `app_id` was submitted and its answer not taken.
    pub(super) fn busy_with(&self, app_id: &str) -> bool {
        self.in_flight.contains_key(app_id)
    }

    /// The jobs finished since the last call, in order.
    pub(super) fn take_done(&mut self) -> Vec<Done> {
        let mut finished = self.shared.lock();
        let done: Vec<Done> = finished.done.drain(..).collect();
        if std::mem::take(&mut finished.raised)
            && let Some(fd) = self.shared.wake.as_ref()
        {
            let mut value: u64 = 0;
            // (non-blocking: nothing to read is no wait)
            unsafe { libc::read(fd.as_raw_fd(), (&mut value as *mut u64).cast(), 8) };
        }
        drop(finished);
        for d in &done {
            if let Some(n) = self.in_flight.get_mut(&d.app_id) {
                *n -= 1;
                if *n == 0 {
                    self.in_flight.remove(&d.app_id);
                }
            }
        }
        done
    }

    /// Waits until every job submitted so far has finished, and takes the
    /// answers. This blocks on the I/O: only the inline early write and
    /// tests use it.
    pub(super) fn settle(&mut self) -> Vec<Done> {
        let want: usize = self.in_flight.values().sum();
        if want == 0 {
            return Vec::new();
        }
        let mut finished = self.shared.lock();
        while finished.done.len() < want && !finished.exited {
            finished = self
                .shared
                .landed
                .wait(finished)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let lost = finished.done.len() < want;
        drop(finished);
        let done = self.take_done();
        if lost {
            // the thread died with jobs unfinished: nothing is in flight now
            crate::warning!("-showwindows: the desktop entries' writer thread ended early");
            self.in_flight.clear();
        }
        done
    }

    /// Tests: from here the writer thread runs no job until `release`.
    #[cfg(test)]
    pub(super) fn hold(&self) {
        *self.shared.gate.held.lock().unwrap() = true;
    }

    #[cfg(test)]
    pub(super) fn release(&self) {
        *self.shared.gate.held.lock().unwrap() = false;
        self.shared.gate.open.notify_all();
    }

    /// Tests: `release`, callable from another thread (a disk that answers
    /// after a while).
    #[cfg(test)]
    pub(super) fn releaser(&self) -> impl Fn() + Send + 'static {
        let shared = self.shared.clone();
        move || {
            *shared.gate.held.lock().unwrap() = false;
            shared.gate.open.notify_all();
        }
    }

    #[cfg(test)]
    pub(super) fn is_held(&self) -> bool {
        *self.shared.gate.held.lock().unwrap()
    }

    /// Tests: the jobs submitted and not yet taken.
    #[cfg(test)]
    pub(super) fn in_flight(&self) -> usize {
        self.in_flight.values().sum()
    }

    /// Tests: the next job the writer thread runs for `app_id` panics inside
    /// [`Job::run`], where a defect in it would (v_entryio2: one job's panic is
    /// that job's failure, not the thread's and not the app's for good).
    #[cfg(test)]
    pub(super) fn panic_next(&self, app_id: &str) {
        *self
            .shared
            .panic
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(app_id.to_owned());
    }

    /// Tests: whether the writer thread has ended.
    #[cfg(test)]
    pub(super) fn exited(&self) -> bool {
        self.shared.lock().exited
    }
}

impl Drop for Writer {
    /// The jobs still queued are written (the thread ends once its queue is
    /// empty), so a stopping bridge does not leave a temporary file behind.
    fn drop(&mut self) {
        #[cfg(test)]
        self.release();
        self.tx = None;
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// The writer thread.
fn work(shared: &Shared, rx: &mpsc::Receiver<Task>) {
    /// Marks the thread ended, however it ends.
    struct Exit<'a>(&'a Shared);
    impl Drop for Exit<'_> {
        fn drop(&mut self) {
            self.0.lock().exited = true;
            self.0.landed.notify_all();
        }
    }
    let _exit = Exit(shared);
    while let Ok(task) = rx.recv() {
        #[cfg(test)]
        shared.gate.pass();
        let job = match task {
            Task::Write(job) => job,
            Task::Used { applications, path } => {
                record_use(&applications, &path);
                continue;
            }
        };
        // (v_entryio2: a panic inside one job is that job's failure, and the
        // thread's end with it would strand the app — its `Done` is what takes
        // the job's `in_flight` count, and without it `busy_with` refuses that
        // app a second entry and its parked `entry_refresh` never goes. So the
        // panic is caught, the job answers as the failed write `Job::run`
        // answers an I/O error with (one line in the loop's log, `entry_landed`),
        // and the thread goes on with the jobs after it. What the job works on is
        // taken out first: the panic consumes the job with it, and three small
        // clones beside the two synced files a job writes is nothing)
        let ident = job.ident();
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // (the test's armed death, where a defect in the job would be)
            #[cfg(test)]
            shared.panic_if_armed(&job.app_id);
            job.run()
        }));
        shared.finish(ran.unwrap_or_else(|p| Done::panicked(ident, &panic_text(&*p))));
    }
}

/// What a panic carried, taken from the payload by hand (`Any` does not display).
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| "a panic that carried no message".to_owned())
}

/// Tests: a latch that holds the writer thread's jobs (a slow disk). It lets
/// a job through after 20 s anyway, so a test that forgot to release it fails
/// on its assertions rather than hanging.
#[cfg(test)]
#[derive(Default)]
struct Gate {
    held: Mutex<bool>,
    open: Condvar,
}

#[cfg(test)]
impl Gate {
    fn pass(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut held = self.held.lock().unwrap();
        while *held {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            held = self.open.wait_timeout(held, left).unwrap().0;
        }
    }
}

impl State {
    /// What the loop does first in a turn for the generated entries: the
    /// writes the writer thread finished are worked, then the entries due are
    /// handed to it (`Bed::turn` runs the same).
    pub(super) fn generated_entries_turn(&mut self) {
        self.entry_writes_done();
        self.pending_entries_due();
        self.icon_rechecks_due();
        self.shown_entries_used();
    }

    /// A window of `app_id` is shown. When GNOME has it under the entry the
    /// bridge generated, that entry is in use: the writer thread records it, so
    /// that a later start's sweep ([`identity::clean_generated`]) keeps an app
    /// that is still used, however old its entry. The first window of an app
    /// in a day costs that; the others, and those of installed apps, nothing.
    pub(super) fn entry_used(&mut self, app_id: &str) {
        let now = SystemTime::now();
        let known = self.entry_uses.get(app_id);
        if known.is_some_and(|at| identity::used_lately(*at, now))
            || !self.desktop_files
            || self.screen_mode()
            || !self.desktop_index().generated_for(app_id)
        {
            return;
        }
        let Some(dir) = self.generated_applications_dir() else {
            return;
        };
        let Some(path) = identity::generated_path(&dir, app_id) else {
            return;
        };
        self.entry_uses.insert(app_id.to_owned(), now);
        self.entry_io.used(dir, path);
    }

    /// Once a day the windows that are shown are uses of their entries again:
    /// an app may stay open for longer than an unused entry is kept.
    fn shown_entries_used(&mut self) {
        let now = SystemTime::now();
        if identity::used_lately(self.entry_uses_checked, now) {
            return;
        }
        self.entry_uses_checked = now;
        let shown: HashSet<String> = self.windows.values().map(|s| s.app_id.clone()).collect();
        for app_id in shown {
            self.entry_used(&app_id);
        }
    }

    /// The entries the writer thread finished since the last turn, worked
    /// (the writer's eventfd wakes the loop's poll). Their effects are the
    /// write's own (`entry_landed`), and an icon refresh that waited for the
    /// write to land goes now.
    fn entry_writes_done(&mut self) {
        let done = self.entry_io.take_done();
        self.entry_writes_worked(done);
    }

    /// Waits for every write in flight to land, and works them. Only the
    /// inline early write needs this (and the tests, as a fast disk).
    pub(super) fn entry_writes_settle(&mut self) {
        let done = self.entry_io.settle();
        self.entry_writes_worked(done);
    }

    fn entry_writes_worked(&mut self, done: Vec<Done>) {
        for d in done {
            let app_id = d.app_id.clone();
            self.entry_landed(d);
            if !self.entry_io.busy_with(&app_id)
                && let Some(w) = self.entry_refresh.remove(&app_id)
            {
                self.refresh_generated_icon(w);
            }
        }
    }

    /// Tests: what a fast disk does (`Bed::turn`): the writes in flight land
    /// within the turn, unless the test holds the writer, and so do the
    /// writes their landing queues (an icon refresh). It gives up after 20 s,
    /// so a write that never lands fails the test instead of hanging it.
    #[cfg(test)]
    pub(super) fn entry_writes_land_for_test(&mut self) {
        if self.entry_io.is_held() {
            return;
        }
        let start = std::time::Instant::now();
        loop {
            let done = self.entry_io.take_done();
            self.entry_writes_worked(done);
            if self.entry_io.in_flight() == 0 {
                return;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(20),
                "the writer thread's jobs did not land in 20 s"
            );
            thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// A fresh data home (its `applications` directory is made by the write).
    fn home(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "xwlbridge-entryio-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn job(home: &Path, app_id: &str, argv0: Option<&str>, icon: IconPlan) -> Job {
        let name = identity::generated_file_name(app_id).unwrap();
        Job {
            window: 7,
            app_id: app_id.to_owned(),
            path: identity::generated_path(&home.join("applications"), app_id).unwrap(),
            name,
            shown_name: app_id.to_owned(),
            exec_bin: "/usr/bin/xwlbridge".to_owned(),
            argv0: argv0.map(str::to_owned),
            icon,
        }
    }

    fn icon(argb: u32) -> identity::NetWmIcon {
        identity::NetWmIcon {
            width: 4,
            height: 4,
            argb: vec![argb; 16],
        }
    }

    /// How long a wake that must come is waited for (ms): a hang's limit, not
    /// the disk's, whose fsync or rename can take over 5 s on a loaded host.
    const WAKE: i32 = 120_000;

    /// Waits up to `ms` for `fd` to be readable, as the reverse loop's poll does.
    fn readable(fd: RawFd, ms: i32) -> bool {
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut p, 1, ms) == 1 && p.revents & libc::POLLIN != 0 }
    }

    #[test]
    fn the_answer_and_its_wake_come_after_the_file_and_not_before() {
        // a slow disk (the writer held): the job is in flight, nothing is on disk, nothing is to work and the
        // loop's poll is quiet; when the disk answers the poll wakes, the file is there, and taking the answer
        // quiets the poll again
        let home = home("answer");
        let mut writer = Writer::new();
        writer.hold();
        let j = job(&home, "Answer", None, IconPlan::Keep(None));
        let path = j.path.clone();
        writer.submit(j);
        assert!(writer.busy_with("Answer"));
        assert_eq!(writer.in_flight(), 1);
        assert!(!path.exists());
        assert!(writer.take_done().is_empty());
        assert!(!readable(writer.fd(), 50), "no wake before the write");
        writer.release();
        assert!(readable(writer.fd(), WAKE), "the write's wake");
        assert!(path.exists(), "the file is on disk when the wake comes");
        assert!(
            writer.busy_with("Answer"),
            "in flight until its answer is taken"
        );
        let done = writer.take_done();
        assert_eq!(done.len(), 1);
        assert!(matches!(
            done[0].outcome,
            Ok(identity::WriteOutcome::Created)
        ));
        assert_eq!(done[0].path, path);
        assert!(!writer.busy_with("Answer"));
        assert!(!readable(writer.fd(), 0), "taken: the wake is lowered");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn jobs_run_in_the_order_they_were_submitted() {
        let home = home("order");
        let mut writer = Writer::new();
        writer.hold();
        for argv0 in [None, Some("/bin/one"), Some("/bin/one")] {
            writer.submit(job(&home, "Order", argv0, IconPlan::Keep(None)));
        }
        writer.release();
        let done = writer.settle();
        let outcomes: Vec<_> = done.iter().map(|d| *d.outcome.as_ref().unwrap()).collect();
        assert_eq!(
            outcomes,
            [
                identity::WriteOutcome::Created,
                identity::WriteOutcome::Rewritten,
                identity::WriteOutcome::Unchanged
            ]
        );
        assert_eq!(writer.in_flight(), 0);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_new_icon_is_written_before_the_entry_names_it_and_the_old_one_goes() {
        let home = home("icon");
        let mut writer = Writer::new();
        let write = |argb: u32, old: Option<PathBuf>| {
            let picture = icon(argb);
            let hash = picture.hash();
            IconPlan::Write(IconWrite {
                data_home: home.clone(),
                icon: Some((picture, hash)),
                old,
            })
        };
        writer.submit(job(&home, "Icon", None, write(0xffff_0000, None)));
        let first = writer.settle().remove(0);
        let first_png = first.icon.as_ref().unwrap().path.clone().unwrap();
        assert!(first_png.is_file(), "{}", first_png.display());
        assert!(
            first
                .contents
                .contains(&format!("Icon={}", first_png.display())),
            "{}",
            first.contents
        );
        assert_eq!(
            std::fs::read_to_string(&first.path).unwrap(),
            first.contents
        );
        // another picture: a new file, the entry names it, the old file goes
        writer.submit(job(
            &home,
            "Icon",
            None,
            write(0xff00_ff00, Some(first_png.clone())),
        ));
        let second = writer.settle().remove(0);
        let second_png = second.icon.as_ref().unwrap().path.clone().unwrap();
        assert_ne!(second_png, first_png);
        assert!(second_png.is_file());
        assert!(!first_png.exists(), "the old PNG goes");
        assert!(
            second
                .contents
                .contains(&format!("Icon={}", second_png.display()))
        );
        // the window has none now: the generic icon, and the PNG goes
        writer.submit(job(
            &home,
            "Icon",
            None,
            IconPlan::Write(IconWrite {
                data_home: home.clone(),
                icon: None,
                old: Some(second_png.clone()),
            }),
        ));
        let third = writer.settle().remove(0);
        let state = third.icon.as_ref().unwrap();
        assert!(state.hash.is_none() && state.path.is_none());
        assert!(!third.contents.contains("Icon="), "{}", third.contents);
        assert!(!second_png.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn settle_waits_for_the_jobs_in_flight() {
        // the early write's barrier: a disk that answers after 150 ms is waited for, and what it finished is
        // returned
        let home = home("settle");
        let mut writer = Writer::new();
        writer.hold();
        let j = job(&home, "Settle", None, IconPlan::Keep(None));
        let path = j.path.clone();
        writer.submit(j);
        let release = writer.releaser();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            release();
        });
        let start = Instant::now();
        let done = writer.settle();
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert_eq!(done.len(), 1);
        assert!(path.exists());
        t.join().unwrap();
        assert!(writer.settle().is_empty(), "nothing in flight: no wait");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn dropping_the_writer_finishes_what_is_queued() {
        // a stopping bridge leaves no job half done (a temporary file in the applications directory)
        let home = home("drop");
        let mut writer = Writer::new();
        writer.hold();
        let j = job(&home, "Drop", None, IconPlan::Keep(None));
        let path = j.path.clone();
        writer.submit(j);
        assert!(!path.exists());
        drop(writer);
        assert!(path.exists(), "the queued job ran before the drop returned");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// One held job of `app_id`: submitted, waited for the thread to answer (a
    /// dead thread answers nothing, and this must fail the test, not hang it).
    /// The writer is held while it is queued, so an answer that arrives before
    /// the release can only mean the job ran on the caller instead.
    fn one_held_job(writer: &mut Writer, home: &Path, app_id: &str, argv0: Option<&str>) -> Done {
        writer.hold();
        writer.submit(job(home, app_id, argv0, IconPlan::Keep(None)));
        assert_eq!(writer.in_flight(), 1, "{app_id:?}'s write is in flight");
        assert!(
            !readable(writer.fd(), 0),
            "{app_id:?}'s job waits for the disk: it did not run on the caller"
        );
        writer.release();
        assert!(
            readable(writer.fd(), WAKE),
            "{app_id:?}'s answer wakes the loop's poll, as any write's does"
        );
        let start = Instant::now();
        loop {
            let mut done = writer.take_done();
            if !done.is_empty() {
                assert_eq!(done.len(), 1, "one job, one answer");
                return done.remove(0);
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "the writer thread answered {app_id:?}'s job in 10 s: is it alive?"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_job_that_panics_answers_as_a_failed_write_and_the_thread_goes_on() {
        // v_entryio2: a panic inside one job used to end the writer thread with its
        // answer unsaid, and the app stayed in flight for the life of the bridge:
        // busy_with refused it a second entry and its parked entry_refresh never
        // went. The job now answers as the failed write an I/O error answers, and
        // the same app's next job is accepted and lands on the thread that survived
        let home = home("panic");
        let mut writer = Writer::new();
        let path = identity::generated_path(&home.join("applications"), "Panic").unwrap();

        // the first job dies panicking: the loop is told, as it is told a failed write
        writer.panic_next("Panic");
        let dead = one_held_job(&mut writer, &home, "Panic", None);
        assert_eq!(dead.app_id, "Panic");
        assert_eq!(dead.window, 7);
        assert_eq!(dead.path, path, "the entry it was writing");
        assert!(dead.outcome.is_err(), "answered as a failed write");
        let why = dead.outcome.as_ref().err().unwrap().to_string();
        assert!(why.contains("panicked"), "and says so: {why}");
        assert!(
            why.contains("in \"Panic\"'s job"),
            "and carries what the panic said: {why}"
        );
        assert!(dead.contents.is_empty(), "nothing was written");
        assert!(dead.icon.is_none(), "and the icon's state is not claimed");
        assert!(!path.exists(), "the dead job left no entry behind");
        assert!(
            !writer.busy_with("Panic"),
            "its answer took the app's count"
        );
        assert_eq!(writer.in_flight(), 0);
        assert!(!writer.exited(), "the writer thread survived the panic");

        // the app may have an entry again, and the thread that lives writes it
        let first = one_held_job(&mut writer, &home, "Panic", Some("/bin/one"));
        assert!(
            matches!(first.outcome, Ok(identity::WriteOutcome::Created)),
            "the next job of the app runs and lands: {:?}",
            first.outcome
        );
        assert!(path.exists(), "{}", path.display());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            first.contents,
            "the entry the survivor wrote"
        );
        assert!(!writer.exited());

        // and it is the catch, not a one-time rescue: a second panic is answered
        // the same way, and the job after it lands again
        writer.panic_next("Panic");
        let dead2 = one_held_job(&mut writer, &home, "Panic", Some("/bin/two"));
        assert!(dead2.outcome.is_err(), "{:?}", dead2.outcome);
        assert!(!writer.busy_with("Panic"));
        let second = one_held_job(&mut writer, &home, "Panic", Some("/bin/three"));
        assert!(
            matches!(second.outcome, Ok(identity::WriteOutcome::Rewritten)),
            "{:?}",
            second.outcome
        );
        assert_eq!(writer.in_flight(), 0);
        assert!(!writer.exited(), "the thread is there to the end");
        let _ = std::fs::remove_dir_all(&home);
    }
}
