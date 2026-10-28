//! GNOME's activation tokens for tray icons: `ProvideXdgActivationToken`.
//!
//! GNOME's AppIndicator extension calls `ProvideXdgActivationToken` on a
//! StatusNotifierItem just before it turns a click into `Activate`,
//! `SecondaryActivate` or a dbusmenu event. The token comes from a launch
//! context and is valid for about 15 seconds. The reverse thread hands it to
//! the compositor when the X application raises or maps one of its windows in
//! that time, so the click focuses the window as it does on GNOME's own
//! Xwayland.
//!
//! One token is kept per X client: a newer one replaces it, and using it
//! consumes it. A token that is older than [`LIFETIME`] is gone.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::util::wire;

/// How long a token from the desktop can be used.
pub const LIFETIME: Duration = Duration::from_secs(15);

/// Whether `token` can be sent as `xdg_activation_v1.activate`'s token: not
/// empty, no NUL, and no longer than one request carries.
pub fn valid(token: &str) -> bool {
    !token.is_empty() && wire::ident(token, wire::ACTIVATE_TOKEN).is_some()
}

struct Held {
    token: String,
    at: Instant,
}

/// The tokens the tray was given, by X client (resource base).
pub struct Store {
    held: Mutex<HashMap<u32, Held>>,
    clock: fn() -> Instant,
    /// Raised when a token comes, for the reverse thread's poll.
    wake: Option<OwnedFd>,
}

impl Store {
    /// A store that reads `clock` (the tests use a fake one).
    pub fn new(clock: fn() -> Instant) -> Store {
        Store {
            held: Mutex::new(HashMap::new()),
            clock,
            wake: eventfd(),
        }
    }

    /// The bridge's store, with the wake-up the reverse thread polls.
    pub fn global() -> Arc<Store> {
        static GLOBAL: OnceLock<Arc<Store>> = OnceLock::new();
        GLOBAL
            .get_or_init(|| Arc::new(Store::new(Instant::now)))
            .clone()
    }

    /// Keeps `token` for `client`, replacing an older one; whether it was
    /// valid and kept.
    pub fn put(&self, client: u32, token: &str) -> bool {
        if !valid(token) {
            return false;
        }
        let Ok(mut held) = self.held.lock() else {
            return false;
        };
        held.insert(
            client,
            Held {
                token: token.to_string(),
                at: (self.clock)(),
            },
        );
        drop(held);
        self.raise();
        true
    }

    /// The client's token, if it is still valid, removed either way: a token
    /// is used once.
    pub fn take(&self, client: u32) -> Option<String> {
        let held = self.held.lock().ok()?.remove(&client)?;
        ((self.clock)().saturating_duration_since(held.at) < LIFETIME).then_some(held.token)
    }

    /// Readable once a token was put (the reverse thread polls it).
    pub fn fd(&self) -> RawFd {
        self.wake.as_ref().map_or(-1, |fd| fd.as_raw_fd())
    }

    /// The wake-up was noticed: back to unreadable.
    pub fn drain(&self) {
        let Some(fd) = self.wake.as_ref() else {
            return;
        };
        let mut value: u64 = 0;
        // (non-blocking: nothing to read is no wait)
        unsafe { libc::read(fd.as_raw_fd(), (&mut value as *mut u64).cast(), 8) };
    }

    fn raise(&self) {
        let Some(fd) = self.wake.as_ref() else {
            return;
        };
        let one: u64 = 1;
        unsafe { libc::write(fd.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }
}

fn eventfd() -> Option<OwnedFd> {
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::OnceLock;

    thread_local! {
        static NOW: Cell<u64> = const { Cell::new(0) };
    }

    fn clock() -> Instant {
        static BASE: OnceLock<Instant> = OnceLock::new();
        *BASE.get_or_init(Instant::now) + Duration::from_millis(NOW.with(Cell::get))
    }

    fn advance(ms: u64) {
        NOW.with(|c| c.set(c.get() + ms));
    }

    #[test]
    fn a_token_is_valid_until_fifteen_seconds() {
        let store = Store::new(clock);
        assert!(store.put(0x400000, "token"));
        advance(14_999);
        assert_eq!(store.take(0x400000).as_deref(), Some("token"));

        assert!(store.put(0x400000, "token"));
        advance(15_000);
        assert_eq!(store.take(0x400000), None);
    }

    #[test]
    fn one_token_per_client_and_used_once() {
        let store = Store::new(clock);
        assert!(store.put(0x400000, "old"));
        assert!(store.put(0x400000, "new"));
        assert_eq!(store.take(0x400000).as_deref(), Some("new"));
        assert_eq!(store.take(0x400000), None);
    }

    #[test]
    fn only_tokens_that_fit_are_kept() {
        let store = Store::new(clock);
        assert!(!store.put(0x400000, ""));
        assert!(!store.put(0x400000, "nul\0token"));
        assert!(!store.put(0x400000, &"x".repeat(wire::ACTIVATE_TOKEN + 1)));
        assert!(store.put(0x400000, &"x".repeat(wire::ACTIVATE_TOKEN)));
        assert!(store.take(0x400000).is_some());
    }
}
