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
    /// A sync request paces the resize (`framesync`): the ConfigureWindow of
    /// the newest configure waits for the frame callback of the commit
    /// carrying the answered frame. Commits are not held for it, and they ack
    /// the configure before it, whose size X has (mutter places a top- or
    /// left-edge resize by the acked configure); the newest one is acked once
    /// its resize went and X answered it.
    Deferred,
}

/// The configure a shown toplevel has not acked yet, and what its ack waits
/// for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigureAck {
    /// The newest configure's serial, to ack with the next commit.
    serial: Option<u32>,
    /// The configure before it, not acked yet.
    older: Option<u32>,
    /// The newest configure while its resize is deferred.
    deferred: Option<u32>,
    hold: Hold,
}

impl ConfigureAck {
    /// The compositor configured the surface (`xdg_surface.configure`).
    pub fn configured(&mut self, serial: u32) {
        if self.hold == Hold::Deferred {
            // a configure that asks for no size (a copy, or a 0x0 one) while
            // a resize is deferred is the newest configure: its serial is
            // the held one, acked only after the held resize went. Commits
            // meanwhile ack the configure whose size X has.
            self.deferred = Some(serial);
            return;
        }
        if let Some(s) = self.serial {
            self.older = Some(s);
        }
        self.serial = Some(serial);
    }

    /// The configure asked for a size: its ack waits until the resize of X
    /// is decided. A size-asking configure supersedes the drag resize a sync
    /// request deferred: that ConfigureWindow will not be sent.
    pub fn request(&mut self) {
        if self.hold == Hold::Deferred {
            self.deferred = None;
        }
        self.hold = Hold::Request;
    }

    /// X was asked for the size by the request numbered `seq`: the ack
    /// waits for the X server's answer to it.
    pub fn resizing(&mut self, seq: u64) {
        if let Some(d) = self.deferred.take() {
            self.serial = Some(d);
        }
        self.hold = Hold::X(seq);
    }

    /// The newest configure's resize waits for a sync request's answer
    /// (`Hold::Deferred`): until it goes, a commit acks the configure before
    /// it, if that one is not acked yet.
    pub fn deferred(&mut self) {
        if self.hold != Hold::Deferred {
            self.deferred = self.serial.take();
            self.serial = self.older.take();
        }
        self.hold = Hold::Deferred;
    }

    /// The deferred resize went and X had that size already: the newest
    /// configure is acked by the next commit.
    pub fn undeferred(&mut self) {
        if let Some(d) = self.deferred.take() {
            self.serial = Some(d);
        }
        if self.hold == Hold::Deferred {
            self.hold = Hold::Free;
        }
    }

    /// The resize of X is decided, and X was not asked for a size (it has
    /// it already, or the size is not one X takes): nothing to wait for.
    pub fn decided(&mut self) {
        if self.hold == Hold::Request {
            self.hold = Hold::Free;
        }
    }

    /// A newer configure supersedes the drag resize a sync request deferred:
    /// that ConfigureWindow will not be sent. The newer configure, which came
    /// after it, is the one to ack; one that asked for no size of its own
    /// (a copy or a 0x0 configure) still supersedes the held step, so its
    /// serial stays the one to ack.
    pub fn cancel_deferred(&mut self) {
        if self.hold == Hold::Deferred {
            if let Some(d) = self.deferred.take() {
                self.serial = Some(d);
                self.older = None;
            }
            self.hold = Hold::Free;
        } else {
            // a newer size-asking configure already replaced the held one
            // (`request` took it)
            self.deferred = None;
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
    /// configure with the X window from before its resize. A deferred resize
    /// does not hold them.
    pub fn held(&self) -> bool {
        matches!(self.hold, Hold::Request | Hold::X(_))
    }

    /// Whether `take` would give a serial: a configure is waiting to be
    /// acked (true exactly when `take` would return `Some`).
    pub fn pending(&self) -> bool {
        !self.held() && self.serial.is_some()
    }

    /// The serial to ack with the commit being made, if any (none while
    /// held: that commit answers nothing; while a resize is deferred, the
    /// configure before it).
    pub fn take(&mut self) -> Option<u32> {
        if self.held() {
            return None;
        }
        let s = self.serial.take();
        if s.is_some() {
            // the ack covers every configure before it
            self.older = None;
        }
        s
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
    fn pending_is_true_exactly_when_take_gives_a_serial() {
        let mut a = ConfigureAck::default();
        assert!(!a.pending(), "nothing configured");
        a.configured(2);
        assert!(a.pending(), "a configure waits for its ack");
        assert_eq!(a.take(), Some(2));
        assert!(!a.pending(), "acked");
        a.request();
        a.configured(3);
        assert!(!a.pending(), "held: take would give nothing");
        a.decided();
        assert!(a.pending(), "X has the size: the next commit acks it");
        assert_eq!(a.take(), Some(3));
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
    fn a_counter_paced_resize_does_not_block_commits_until_it_is_sent() {
        let mut a = ConfigureAck::default();
        a.request();
        a.configured(6);
        a.deferred();
        assert!(!a.held(), "the frame callback does not block commits");
        assert_eq!(a.take(), None, "nothing to ack while its resize waits");
        a.resizing(300);
        assert!(a.held() && a.waits_for_x());
        a.x_answered(300);
        assert_eq!(a.take(), Some(6));
    }

    #[test]
    fn while_a_resize_is_deferred_a_commit_acks_the_configure_x_has() {
        let mut a = ConfigureAck::default();
        // configure 5 resized X; its commit waits for the sync answer
        a.request();
        a.configured(5);
        a.resizing(100);
        a.x_answered(100);
        // configure 6 comes while the request is unanswered: deferred
        a.request();
        a.configured(6);
        a.deferred();
        assert!(!a.held());
        assert_eq!(a.take(), Some(5), "the answered frame at 5 acks 5");
        assert_eq!(a.take(), None, "not 6: its resize has not gone");
        // configure 7 supersedes the deferred 6, and X has its size already
        a.request();
        a.configured(7);
        a.cancel_deferred();
        a.decided();
        assert_eq!(a.take(), Some(7));
        // a deferred resize that goes and finds X at its size
        a.request();
        a.configured(8);
        a.deferred();
        a.undeferred();
        assert!(!a.held());
        assert_eq!(a.take(), Some(8));
    }

    #[test]
    fn a_copy_while_a_resize_is_held_is_acked_after_it_never_before() {
        // the spec's acks in order: a state-change configure of the held size
        // (a Copy: it asks for no size of its own) must not be acked by the
        // answered frame's commit, and its serial must still be acked once
        let mut a = ConfigureAck::default();
        a.configured(5);
        a.resizing(5);
        a.x_answered(5);
        a.request();
        a.configured(6);
        a.deferred();
        // a copy of 6's size, while 6's resize has not gone
        a.configured(7);
        assert_eq!(a.take(), Some(5), "only the configure X has");
        assert_eq!(a.take(), None, "7 waits for the held resize");
        a.resizing(9);
        a.x_answered(9);
        assert_eq!(a.take(), Some(7), "7, never 6");
        assert_eq!(a.take(), None);
    }

    #[test]
    fn a_no_size_configure_while_a_resize_is_deferred_is_acked_after_it() {
        // D2's 0x0 (NoSize) path: a configure that asks for no size of its
        // own while the hold is Deferred (it makes no request()) is still the
        // newest configure: cancel_deferred must keep its serial ackable,
        // never drop it and ack the older one again
        let mut a = ConfigureAck::default();
        a.request();
        a.configured(5);
        a.resizing(100);
        a.x_answered(100);
        a.request();
        a.configured(6);
        a.deferred();
        a.configured(7);
        a.cancel_deferred();
        a.decided();
        assert_eq!(a.take(), Some(7), "the 0x0 configure's serial");
        assert_eq!(a.take(), None);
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
