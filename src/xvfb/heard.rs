//! What the bridge hears of the root and of other clients' windows, on one X
//! connection.
//!
//! The X server keeps one event mask per client for each window, and
//! ChangeWindowAttributes replaces all of it. Several parts of the bridge
//! listen to the same window on the same connection: the shown windows' own
//! news (title, size limits), a sync counter, a confining grab, a transfer to
//! the window. Each says here what it wants, and the X server always gets all
//! of it together, so none ends what another one has selected.
//!
//! So every core selection of that connection goes through here, the root's
//! too: a client can name any window as its leader or ask for a value with
//! it, and without the root's events the bridge hears of no window at all.

use std::cell::RefCell;
use std::collections::HashMap;

use x11rb::errors::ConnectionError;
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask, Window};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;

/// What is selected on one window.
#[derive(Clone, Copy)]
struct Wanted {
    /// For as long as the window is there.
    kept: EventMask,
    /// Until the transfers to the window are over.
    transfer: EventMask,
}

/// The windows with something selected, by what for.
#[derive(Default)]
pub struct Heard(RefCell<HashMap<Window, Wanted>>);

impl Heard {
    /// Hears `mask` of `w` too, for as long as it is there.
    pub fn keep(
        &self,
        conn: &RustConnection,
        w: Window,
        mask: EventMask,
    ) -> Result<(), ConnectionError> {
        self.change(conn, w, |now| now.kept |= mask)
    }

    /// Hears `mask` of `w` too, until [`transfer_over`](Self::transfer_over).
    pub fn transfer(
        &self,
        conn: &RustConnection,
        w: Window,
        mask: EventMask,
    ) -> Result<(), ConnectionError> {
        self.change(conn, w, |now| now.transfer |= mask)
    }

    /// No transfer to `w` needs to hear of it any more: what the others hear
    /// of it stays. A window no transfer listened to is left alone.
    pub fn transfer_over(&self, conn: &RustConnection, w: Window) -> Result<(), ConnectionError> {
        let listened = |now: &Wanted| now.transfer != EventMask::NO_EVENT;
        if !self.0.borrow().get(&w).is_some_and(listened) {
            return Ok(());
        }
        self.change(conn, w, |now| now.transfer = EventMask::NO_EVENT)
    }

    /// Takes in an event: with a window goes all that was selected on it.
    /// (A DestroyNotify that a client sent says nothing about that.)
    pub fn event(&self, ev: &Event) {
        let gone = match ev {
            Event::DestroyNotify(e) if e.response_type & 0x80 == 0 => e.window,
            Event::Error(e) if e.error_kind == ErrorKind::Window => e.bad_value,
            _ => return,
        };
        self.0.borrow_mut().remove(&gone);
    }

    /// (Always sent, also when nothing changes here: a new window can have
    /// the number of one whose end was not heard.)
    fn change(
        &self,
        conn: &RustConnection,
        w: Window,
        how: impl FnOnce(&mut Wanted),
    ) -> Result<(), ConnectionError> {
        let mut windows = self.0.borrow_mut();
        let now = windows.entry(w).or_insert(Wanted {
            kept: EventMask::NO_EVENT,
            transfer: EventMask::NO_EVENT,
        });
        how(now);
        let mask = now.kept | now.transfer;
        if mask == EventMask::NO_EVENT {
            windows.remove(&w);
        }
        conn.change_window_attributes(w, &ChangeWindowAttributesAux::new().event_mask(mask))?;
        Ok(())
    }
}
