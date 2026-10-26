//! Test builds only: the log lines ([`logat!`](crate::logat) and the macros on
//! it) that code under test emitted on the test's own thread, each with the
//! level it needs, so that a test can say what is logged, how often and at
//! which level without depending on the process-wide `LOG_LEVEL` (which
//! other tests running at the same time may see differently).

use std::cell::RefCell;

thread_local! {
    static LINES: RefCell<Option<Vec<(u8, String)>>> = const { RefCell::new(None) };
}

/// Whether this thread is capturing.
pub fn capturing() -> bool {
    LINES.with(|l| l.borrow().is_some())
}

/// Keeps one line needing level `min`, if this thread is capturing.
pub fn keep(min: u8, line: &str) {
    LINES.with(|l| {
        if let Some(lines) = l.borrow_mut().as_mut() {
            lines.push((min, line.to_owned()));
        }
    });
}

/// Runs `f` and returns what it returned with the lines it logged on this
/// thread: `(min, line)`, `min` being the level the line is shown from
/// (0 always, 1 unless `-quiet`, 2 with `-verbose`).
pub fn capture<R>(f: impl FnOnce() -> R) -> (R, Vec<(u8, String)>) {
    let outer = LINES.with(|l| l.borrow_mut().replace(Vec::new()));
    let r = f();
    let lines = LINES.with(|l| std::mem::replace(&mut *l.borrow_mut(), outer));
    (r, lines.unwrap_or_default())
}
