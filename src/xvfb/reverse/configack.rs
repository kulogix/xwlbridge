//! When a shown toplevel acks the compositor's configure.
//!
//! An ack says that the next commit is the client's answer to that configure
//! (xdg-shell), and mutter takes it so: the commit that carries the ack ends
//! the configure's wait (`acquire_acked_configuration`), its window geometry
//! becomes the window's size, and until then a state-change configure copies
//! the configure mutter sent last (`surface_state_changed`). Acked at once,
//! the next commit could show X from before the resize the configure asked
//! for and answer it: mutter took that old size as the window's and echoed
//! it, which the bridge cannot tell from a request for it (as a request, the
//! window went back while X was on its way to the size asked for; as an echo,
//! a real request for it, the way back of a desktop resize, was lost).
//!
//! So a configure of a toplevel the bridge shows from its own buffers is
//! acked with the commit that answers it: the next buffer commit, and, when
//! the configure asked X for a size, the first one after the X server has
//! answered that ConfigureWindow (its ConfigureNotify, or a reply that
//! follows it). The ack covers every configure before it, as in mutter.

/// Why the next ack waits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Hold {
    /// It goes with the next commit.
    #[default]
    Free,
    /// A configure asked for a size, and the resize of X is still to be
    /// decided (`after_dispatch`).
    Request,
    /// X was asked for that size by the request with this sequence number;
    /// the commit waits for the X server's answer to it.
    X(u64),
}

/// The configure a shown toplevel has not acked yet, and what its ack waits
/// for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigureAck {
    /// The newest configure's serial, to ack with the next commit.
    serial: Option<u32>,
    hold: Hold,
}

impl ConfigureAck {
    /// The compositor configured the surface (`xdg_surface.configure`).
    pub fn configured(&mut self, serial: u32) {
        self.serial = Some(serial);
    }

    /// The configure asked for a size: its ack waits until the resize of X
    /// is decided.
    pub fn request(&mut self) {
        self.hold = Hold::Request;
    }

    /// X was asked for the size by the request numbered `seq`: the ack
    /// waits for the X server's answer to it.
    pub fn resizing(&mut self, seq: u64) {
        self.hold = Hold::X(seq);
    }

    /// The resize of X is decided, and X was not asked for a size (it has
    /// it already, or the size is not one X takes): nothing to wait for.
    pub fn decided(&mut self) {
        if self.hold == Hold::Request {
            self.hold = Hold::Free;
        }
    }

    /// An X event with sequence number `seq` about the window came: once it
    /// follows the resize, X has answered it.
    pub fn x_answered(&mut self, seq: u64) {
        if let Hold::X(q) = self.hold
            && seq >= q
        {
            self.hold = Hold::Free;
        }
    }

    /// Whether the ack waits for X's answer.
    pub fn waits_for_x(&self) -> bool {
        matches!(self.hold, Hold::X(_))
    }

    /// The X server answered every request sent so far (a reply after the
    /// resize came) and its events are read: nothing is left to wait for.
    pub fn x_done(&mut self) {
        if self.waits_for_x() {
            self.hold = Hold::Free;
        }
    }

    /// Whether the window's commits wait: a commit now would answer the
    /// configure with the X window from before its resize.
    pub fn held(&self) -> bool {
        self.hold != Hold::Free
    }

    /// The serial to ack with the commit being made, if any (none while
    /// held: that commit answers nothing).
    pub fn take(&mut self) -> Option<u32> {
        if self.held() {
            return None;
        }
        self.serial.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configure_with_no_request_is_acked_by_the_next_commit() {
        let mut a = ConfigureAck::default();
        assert_eq!(a.take(), None, "nothing to ack");
        a.configured(7);
        assert!(!a.held());
        assert_eq!(a.take(), Some(7));
        assert_eq!(a.take(), None, "acked once");
        // two configures before a commit: the newest acks both
        a.configured(8);
        a.configured(9);
        assert_eq!(a.take(), Some(9));
    }

    #[test]
    fn a_request_is_acked_with_the_first_commit_after_xs_answer() {
        let mut a = ConfigureAck::default();
        a.request();
        a.configured(3);
        assert!(a.held(), "the resize of X is not decided yet");
        assert_eq!(a.take(), None);
        a.resizing(100);
        assert!(a.held() && a.waits_for_x());
        a.decided();
        assert!(a.waits_for_x(), "decided already: X was asked");
        a.x_answered(99);
        assert!(a.held(), "an event from before the resize");
        a.x_answered(100);
        assert!(!a.held(), "the resize's ConfigureNotify");
        assert_eq!(a.take(), Some(3));
    }

    #[test]
    fn a_request_x_already_has_is_acked_at_once() {
        let mut a = ConfigureAck::default();
        a.request();
        a.configured(4);
        a.decided();
        assert!(!a.held());
        assert_eq!(a.take(), Some(4));
    }

    #[test]
    fn a_resize_x_did_not_report_is_free_once_x_answered_everything() {
        let mut a = ConfigureAck::default();
        a.request();
        a.configured(5);
        a.resizing(200);
        a.x_done();
        assert!(!a.held());
        assert_eq!(a.take(), Some(5));
        // x_done frees only a wait for X
        a.request();
        a.x_done();
        assert!(a.held(), "the resize is not decided yet");
    }
}
