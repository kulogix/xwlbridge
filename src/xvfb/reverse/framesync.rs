//! `_NET_WM_SYNC_REQUEST`: the frame-sync counter of one shown window.
//!
//! A client with a SYNC counter (GTK 3, Qt) asks the window manager to wait
//! for its own frame clock: the WM sends `_NET_WM_SYNC_REQUEST` before it
//! resizes the X window during its interactive resize drag, and the client
//! draws, then writes the request's wait value to the counter. Until the
//! counter reaches it the window is frozen (nothing reaches the screen); the
//! answer ends the hold. An extended counter also paces every frame: each
//! even value gets `_NET_WM_FRAME_DRAWN` once the frame was painted and
//! `_NET_WM_FRAME_TIMINGS` once it was presented, and an odd value (a frame
//! being drawn) freezes the window, without a time limit.
//!
//! This is the pure per-window state machine: X requests (the counter
//! property, the alarm, the counter writes and the frame messages) and the
//! commits are made by the wiring in `reverse.rs` and `frame.rs`, which only
//! asks this type what to do. The rules are mutter 50.1's
//! (`x11/meta-sync-counter.c`, `x11/window-x11.c`,
//! `compositor/meta-window-actor-x11.c`):
//!
//! - `_NET_WM_SYNC_REQUEST_COUNTER`: 0 counters none, 1 basic (counter 0),
//!   >= 2 extended (counter 1).
//! - Frozen while (extended and serial odd) or serial < wait. The values
//!   are the X SYNC counter's INT64 and mutter's `int64_t`
//!   (meta-sync-counter.h:34-35): compared signed, and "odd" is C's
//!   `serial % 2 == 1`, which a negative value never is.
//! - A request is `wait = serial + 240`; only one is outstanding (mutter's
//!   `sync_request_timeout_id`, not the wait's value, says so); an alarm
//!   value answers it when it is >= wait (and even, for an extended counter);
//!   the wait value stays after its answer; after 1 s without an answer the
//!   wait is 0 and the alarm is disabled, until the counter is updated again.
//! - Every extended even value queues one frame (`FrameData`), at the head
//!   of the window's list (mutter's `g_list_prepend`): every walk of the
//!   list, so every batch of frame messages, goes newest first. The commit
//!   that shows it carries it (mutter assigns the stage's frame counter at the
//!   paint); its frame callback sends `FRAME_DRAWN` (mutter: after the
//!   paint), its presentation `FRAME_TIMINGS` (`complete_frame`). A frame
//!   that cannot be painted (mutter: an obscured window, or one on no stage
//!   view) is sent by the frame-message timer instead, with zeroed timings,
//!   at the last `FRAME_DRAWN` + 6 refresh intervals (`finish_incomplete`).

use std::time::{Duration, Instant};

/// `wait = serial + 240`, as mutter sends it.
pub(super) const WAIT_DELTA: u64 = 240;

/// How long an unanswered request waits before the window thaws.
pub(super) const TIMEOUT: Duration = Duration::from_secs(1);

/// The refresh interval the frame-message timer assumes when the compositor
/// has not said its own (mutter: 60 Hz when the window is on no monitor).
pub(super) const DEFAULT_REFRESH_US: u32 = 16_667;

/// The two kinds of counter `_NET_WM_SYNC_REQUEST_COUNTER` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// One counter: `wait = serial + 240`, no frame messages.
    Basic,
    /// Two or more counters: the second one paces frames too.
    Extended,
}

/// What an alarm notification did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Answer {
    /// The value answered an outstanding request.
    pub answered: bool,
    /// The serial an extended even value queued a frame for.
    pub frame: Option<u64>,
}

/// A presentation of a commit: the `CLOCK_MONOTONIC` time in us and the
/// refresh interval in ns (`None`: discarded).
pub(super) type Presented = Option<(u64, u32)>;

/// One queued frame (mutter's `FrameData`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frame {
    serial: u64,
    /// The commit that carries it (mutter's frame counter; `None` is -1).
    commit: Option<u64>,
    /// mutter's t of its `FRAME_DRAWN`, once that went.
    drawn: Option<u64>,
    /// Its commit's presentation, when it came before the `FRAME_DRAWN`.
    presented: Option<Presented>,
}

/// One window's sync counter.
#[derive(Clone, Debug, Default)]
pub(super) struct FrameSync {
    mode: Option<Mode>,
    /// The counter's X resource.
    counter: Option<u32>,
    /// The alarm the bridge created for it.
    alarm: Option<u32>,
    /// The current counter value (mutter's `sync_request_serial`).
    serial: u64,
    /// mutter's `sync_request_wait_serial`: the last request's wait value,
    /// kept after its answer, 0 before the first request and after a
    /// timeout. Whether a request is outstanding is `requested_at`'s.
    wait: u64,
    /// The alarm was disabled after a timeout (`false` again on an update).
    disabled: bool,
    /// When the outstanding request was sent (mutter's
    /// `sync_request_timeout_id`: `None` when none is outstanding).
    requested_at: Option<Instant>,
    /// The queued frames, newest first (mutter's `frames` list, which
    /// `meta_sync_counter_queue_frame_drawn` prepends to).
    frames: Vec<Frame>,
    /// When the last `FRAME_DRAWN` went (mutter's `frame_drawn_time`).
    last_drawn: Option<Instant>,
    /// The frame-message timer (mutter's `send_frame_messages_timer`): while
    /// it is set no commit carries the queued frames; it sends them all.
    timer: Option<Instant>,
    /// The frame callback of a commit carrying frames is due by then; when it
    /// does not come (the surface is covered: mutter 50.1 sends frame
    /// callbacks only for a surface on its primary, unobscured view) the
    /// frames go as the timer sends them.
    callback_due: Option<Instant>,
    /// The commits of the window, numbered (the last one made).
    commits: u64,
    /// The commit whose frame callback is outstanding.
    inflight: Option<u64>,
    /// The frame callback of the last commit came (the surface is shown).
    shown: bool,
    /// The commit that carries the answered frame while a drag resize waits:
    /// its frame callback sends that resize (mutter's after_paint ->
    /// `check_update_resize`).
    release: Option<u64>,
    /// That drag resize was let go while the counter froze the window again
    /// (an odd value, or one below the wait, written since the answer): it
    /// goes when the window thaws, after the paint the thaw makes, as
    /// mutter's `check_update_resize` returns until the after_paint of a
    /// window no longer waiting (`hold_release`).
    release_held: bool,
    /// The compositor's refresh interval in us (0: not said yet).
    refresh_us: u32,
    /// Since when an odd extended value freezes the window, and whether the
    /// freeze was logged (once per freeze).
    odd_since: Option<Instant>,
    odd_logged: bool,
    /// `QueryCounter`'s value right after the alarm was made: an alarm
    /// notification up to it is a write the query saw already (made between
    /// the alarm and the query), not a new one.
    queried: Option<u64>,
}

impl FrameSync {
    /// `counters` is `_NET_WM_SYNC_REQUEST_COUNTER` (empty: none; a counter
    /// of 0 is None, no counter).
    pub(super) fn set_counters(&mut self, counters: &[u32]) {
        let (mode, counter) = match counters {
            [] | [0] | [_, 0, ..] => (None, None),
            [c] => (Some(Mode::Basic), Some(*c)),
            [_, c, ..] => (Some(Mode::Extended), Some(*c)),
        };
        if self.mode != mode || self.counter != counter {
            // a changed counter is a new protocol state: nothing outstanding
            // from the old one carries over (the wiring destroys its alarm).
            // The commit in flight is the surface's, not the counter's: a drag
            // step held for the callback of the answered frame's commit still
            // goes at that callback (or when it does not come), as mutter's
            // after_paint check_update_resize sends it. mutter keeps its wait
            // serial across set_counter, so there it goes only when the new
            // counter's value has reached that wait, and a lower one freezes
            // the window with no bound until the client's writes reach it;
            // the bridge's new state has no wait and does not freeze
            let release = self.release;
            *self = FrameSync {
                commits: self.commits,
                refresh_us: self.refresh_us,
                inflight: self.inflight.filter(|_| release.is_some()),
                release,
                release_held: self.release_held,
                callback_due: self.callback_due.filter(|_| release.is_some()),
                ..FrameSync::default()
            };
        }
        self.mode = mode;
        self.counter = counter;
    }

    /// The counter is gone (it could not be queried, or its alarm made): no
    /// frame sync for the window.
    pub(super) fn drop_counter(&mut self) {
        self.set_counters(&[]);
    }

    pub(super) fn mode(&self) -> Option<Mode> {
        self.mode
    }

    pub(super) fn counter(&self) -> Option<u32> {
        self.counter
    }

    pub(super) fn alarm(&self) -> Option<u32> {
        self.alarm
    }

    pub(super) fn set_alarm(&mut self, alarm: Option<u32>) {
        self.alarm = alarm;
    }

    pub(super) fn serial(&self) -> u64 {
        self.serial
    }

    /// The counter's value as `QueryCounter` gave it, or 0 as the bridge set
    /// a basic counter at its first request.
    pub(super) fn update_serial(&mut self, value: u64, now: Instant) {
        self.serial = value;
        self.disabled = false;
        self.track_odd(now);
    }

    /// The counter's value from `QueryCounter`, asked right after its alarm
    /// was made. A value the write the old alarm never saw (the property was
    /// re-read while a request was outstanding) answers the request as an
    /// `AlarmNotify` would: lower latency than mutter 50.1, which waits for
    /// its 1 s timeout here (beyond R). It queues no frame: on R a frame is
    /// queued only by an `AlarmNotify` or at show.
    pub(super) fn queried(&mut self, value: u64, now: Instant) -> Answer {
        let answered = value != self.serial && self.answers(value);
        if answered {
            self.requested_at = None;
        }
        self.update_serial(value, now);
        self.queried = Some(value);
        Answer {
            answered,
            frame: None,
        }
    }

    /// `value` answers the outstanding request (mutter's
    /// `meta_sync_counter_update`, meta-sync-counter.c:296-303): one is
    /// outstanding, the value is >= its wait (as the INT64 they are) and,
    /// for an extended counter, even.
    fn answers(&self, value: u64) -> bool {
        self.has_wait()
            && int64(value) >= int64(self.wait)
            && (self.mode == Some(Mode::Basic) || value.is_multiple_of(2))
    }

    fn track_odd(&mut self, now: Instant) {
        if self.mode == Some(Mode::Extended) && odd(self.serial) {
            self.odd_since.get_or_insert(now);
        } else {
            self.odd_since = None;
            self.odd_logged = false;
        }
    }

    /// Nothing of the window reaches the screen: an odd extended value (no
    /// time limit) or a value below the wait (an unanswered request, bounded
    /// by [`TIMEOUT`]). mutter's `meta_sync_counter_is_waiting`
    /// (meta-sync-counter.c:333-344), signed as its `int64_t`s are.
    pub(super) fn frozen(&self) -> bool {
        let below = int64(self.serial) < int64(self.wait);
        match self.mode {
            None => false,
            Some(Mode::Basic) => below,
            Some(Mode::Extended) => odd(self.serial) || below,
        }
    }

    /// A request is outstanding (the window is paced by it). Keyed on when it
    /// went, as mutter keys it on its timeout source, not on the wait's
    /// value: at serial -240 (2^64 - 240 here) the wait is 0, which read as
    /// "none" and left the request's 1 s bound due on every turn
    /// (ux_s8small 2).
    pub(super) fn has_wait(&self) -> bool {
        self.requested_at.is_some()
    }

    /// A request may go: a counter, an alarm, none outstanding, not disabled.
    pub(super) fn can_request(&self) -> bool {
        self.mode.is_some()
            && self.counter.is_some()
            && self.alarm.is_some()
            && !self.has_wait()
            && !self.disabled
    }

    /// A request goes: the wait value the caller sends. A basic counter's
    /// first one needs its alarm first (the caller sets the counter to 0 and
    /// makes it, as mutter's `create_sync_alarm` at the first resize).
    pub(super) fn request(&mut self, now: Instant) -> Option<u64> {
        if !self.can_request() {
            return None;
        }
        self.wait = self.serial.wrapping_add(WAIT_DELTA);
        self.requested_at = Some(now);
        Some(self.wait)
    }

    /// An `AlarmNotify` with the counter's `value` (an Inactive one for a
    /// destroyed counter carries its last value: an update as any other, as
    /// mutter handles it).
    pub(super) fn alarm_notify(&mut self, value: u64, now: Instant) -> Answer {
        if let Some(q) = self.queried {
            if int64(value) <= int64(q) {
                return Answer::default();
            }
            self.queried = None;
        }
        self.serial = value;
        self.disabled = false;
        self.track_odd(now);
        // (the wait stays: a value below it later freezes the window again,
        // as mutter's is_waiting reads its kept wait serial)
        let answered = self.answers(value);
        if answered {
            self.requested_at = None;
        }
        let frame = match self.mode {
            Some(Mode::Extended) if value.is_multiple_of(2) => {
                self.frames.insert(
                    0,
                    Frame {
                        serial: value,
                        commit: None,
                        drawn: None,
                        presented: None,
                    },
                );
                Some(value)
            }
            _ => None,
        };
        Answer { answered, frame }
    }

    /// mutter's `constructed`: an extended window not frozen when it is shown
    /// queues a frame for its current value at once. Returns whether it did.
    pub(super) fn queue_at_show(&mut self) -> bool {
        if self.mode != Some(Mode::Extended) || self.frozen() {
            return false;
        }
        self.frames.insert(
            0,
            Frame {
                serial: self.serial,
                commit: None,
                drawn: None,
                presented: None,
            },
        );
        true
    }

    /// The outstanding request aged out: disable the alarm and reset the
    /// wait, which thaws the window unless its value freezes it on its own
    /// (odd, or below 0: mutter's `sync_request_timeout`,
    /// meta-sync-counter.c:189-216).
    pub(super) fn timeout(&mut self, now: Instant) -> bool {
        let Some(t) = self.requested_at else {
            return false;
        };
        if now.saturating_duration_since(t) < TIMEOUT {
            return false;
        }
        self.wait = 0;
        self.requested_at = None;
        self.disabled = true;
        true
    }

    /// How long until the request times out (for the poll timeout).
    pub(super) fn remaining(&self, now: Instant) -> Option<Duration> {
        let t = self.requested_at?;
        Some(TIMEOUT.saturating_sub(now.saturating_duration_since(t)))
    }

    /// Since when an odd extended value freezes the window (the client is in
    /// the middle of a frame), or None.
    pub(super) fn odd_since(&self) -> Option<Instant> {
        self.odd_since
    }

    /// The client may be making a frame that its counter does not say yet: it
    /// has an extended counter, at an even value, and no frame of its own to
    /// wait for the `FRAME_DRAWN` of (it begins no other before that). GTK 4
    /// writes the odd value of a frame together with what it drew.
    pub(super) fn may_be_drawing(&self) -> bool {
        self.mode == Some(Mode::Extended) && !odd(self.serial) && !self.undrawn()
    }

    /// An odd value has frozen the window for longer than [`TIMEOUT`] (or
    /// since `show`), not logged yet: the caller logs it once.
    pub(super) fn odd_freeze_to_log(&mut self, now: Instant, show: bool) -> bool {
        let Some(since) = self.odd_since else {
            return false;
        };
        if self.odd_logged || !(show || now.saturating_duration_since(since) >= TIMEOUT) {
            return false;
        }
        self.odd_logged = true;
        true
    }

    /// When the odd freeze is due to be logged (for the poll timeout).
    pub(super) fn odd_log_due(&self) -> Option<Instant> {
        self.odd_since
            .filter(|_| !self.odd_logged)
            .map(|t| t + TIMEOUT)
    }

    /// Queued frames no commit carries yet.
    pub(super) fn unassigned(&self) -> bool {
        self.frames.iter().any(|f| f.commit.is_none())
    }

    /// Whether the window has frames whose `FRAME_DRAWN` has not gone.
    pub(super) fn undrawn(&self) -> bool {
        self.frames.iter().any(|f| f.drawn.is_none())
    }

    /// How many frames the window still tracks (a leak check).
    #[cfg(test)]
    pub(super) fn frames_len(&self) -> usize {
        self.frames.len()
    }

    /// The frame-message timer is armed.
    pub(super) fn timer_armed(&self) -> bool {
        self.timer.is_some()
    }

    /// A commit of the window is made: its number. It carries the queued
    /// frames (none while the timer is armed: mutter's
    /// `assign_frame_counter_to_frames`), and `answered_resize` (a drag resize
    /// waits and no request is outstanding) marks it as the commit of the
    /// answered frame. `callback`: a frame callback was asked for it.
    pub(super) fn commit(
        &mut self,
        now: Instant,
        callback: bool,
        answered_resize: bool,
    ) -> (u64, usize) {
        self.commits += 1;
        let id = self.commits;
        let mut carried = 0;
        // without a frame callback nothing would send them: the timer does
        if callback && self.timer.is_none() {
            for f in self.frames.iter_mut().filter(|f| f.commit.is_none()) {
                f.commit = Some(id);
                carried += 1;
            }
        }
        if callback {
            self.inflight = Some(id);
            if carried > 0 || answered_resize {
                // the frames (and the resize) of a covered window go when its
                // callback does not come within six refresh intervals
                self.callback_due
                    .get_or_insert(now + six_intervals(self.refresh_us));
            }
        }
        if answered_resize {
            self.release = Some(id);
        }
        (id, carried)
    }

    /// The commit in flight carries the queued frames too: their drawing came
    /// before the counter write, with nothing to copy since that commit.
    pub(super) fn carry_inflight(&mut self, now: Instant) -> bool {
        let Some(id) = self.inflight.filter(|_| self.timer.is_none()) else {
            return false;
        };
        let mut any = false;
        for f in self.frames.iter_mut().filter(|f| f.commit.is_none()) {
            f.commit = Some(id);
            any = true;
        }
        if any {
            self.callback_due
                .get_or_insert(now + six_intervals(self.refresh_us));
        }
        any
    }

    /// The commit in flight (its frame callback is outstanding).
    pub(super) fn inflight(&self) -> Option<u64> {
        self.inflight
    }

    /// Queued frames wait for the paint after the frame callback of the
    /// commit in flight: when that callback does not come within six refresh
    /// intervals (the surface is covered), they go as the timer sends them.
    pub(super) fn expect_callback(&mut self, now: Instant) {
        if self.inflight.is_some() {
            self.callback_due
                .get_or_insert(now + six_intervals(self.refresh_us));
        }
    }

    /// The frame callback of the commit in flight came, at `now` (`t` is
    /// mutter's `frame_time` of now): the serials whose `FRAME_DRAWN` goes
    /// (every frame of that commit or an earlier one, newest first as
    /// `meta_sync_counter_send_frame_drawn` walks them), each with its
    /// presentation if that came first (its `FRAME_TIMINGS` goes right after),
    /// and whether the drag resize waiting for this commit goes now.
    /// `presentation`: the connection has wp_presentation; without it the
    /// caller sends the zeroed timings right away, so the frame is done then
    /// (mutter always has a presentation to wait for).
    pub(super) fn frame_done(
        &mut self,
        now: Instant,
        t: u64,
        presentation: bool,
    ) -> (Vec<(u64, Option<Presented>)>, bool) {
        self.shown = true;
        let Some(id) = self.inflight.take() else {
            return (Vec::new(), false);
        };
        let mut drawn = Vec::new();
        for f in self
            .frames
            .iter_mut()
            .filter(|f| f.drawn.is_none() && f.commit.is_some_and(|c| c <= id))
        {
            f.drawn = Some(t);
            drawn.push((f.serial, f.presented));
        }
        if !drawn.is_empty() {
            self.last_drawn = Some(now);
        }
        // a frame with its timings sent is done
        if presentation {
            self.frames
                .retain(|f| !(f.drawn.is_some() && f.presented.is_some()));
        } else {
            // its zeroed timings go with its FRAME_DRAWN: nothing waits for
            // a presentation it cannot get
            self.frames.retain(|f| f.drawn.is_none());
        }
        // the callback came: the surface is shown, nothing waits for it
        self.callback_due = None;
        if !self.undrawn() {
            self.timer = None;
        }
        let release = self.release.is_some_and(|r| r <= id);
        if release {
            self.release = None;
        }
        (drawn, release)
    }

    /// Without frame callbacks (`XWLBRIDGE_SHOW_NOTHROTTLE`) the commit of
    /// the answered frame sends the drag resize right after it.
    pub(super) fn take_release(&mut self, id: u64) -> bool {
        let r = self.release == Some(id);
        if r {
            self.release = None;
        }
        r
    }

    /// The drag resize waiting for a commit's callback went another way (a
    /// newer configure, a timeout): nothing waits for that callback.
    pub(super) fn clear_release(&mut self) {
        self.release = None;
        self.release_held = false;
    }

    /// The drag resize let go now (the answered frame's callback, its missed
    /// deadline, or the request's bound) waits: the counter froze the window
    /// again. It goes when the window thaws ([`FrameSync::take_held_release`]).
    pub(super) fn hold_release(&mut self) {
        self.release_held = true;
    }

    /// A held drag resize goes now: the counter no longer freezes the window
    /// (the client's even write, or an answer). Once; nothing waits for a
    /// commit's callback for it any more.
    pub(super) fn take_held_release(&mut self) -> bool {
        let go = self.release_held && !self.frozen();
        if go {
            self.release_held = false;
            self.release = None;
        }
        go
    }

    /// The commit numbered `id` was presented (or discarded: `None`): the
    /// `FRAME_TIMINGS` that go now, (serial, mutter's t of its
    /// `FRAME_DRAWN`), newest first (`meta_sync_counter_complete_frame`'s
    /// walk). Frames of that commit or an earlier one whose
    /// `FRAME_DRAWN` has not gone keep the presentation for it.
    pub(super) fn presented(&mut self, id: u64, p: Presented) -> Vec<(u64, u64)> {
        if let Some((_, refresh_ns)) = p
            && refresh_ns != 0
        {
            self.refresh_us = ((u64::from(refresh_ns) + 500) / 1000) as u32;
        }
        let mut out = Vec::new();
        self.frames.retain_mut(|f| {
            if f.commit.is_none_or(|c| c > id) || f.presented.is_some() {
                return true;
            }
            match f.drawn {
                Some(t) => {
                    out.push((f.serial, t));
                    false
                }
                None => {
                    f.presented = Some(p);
                    true
                }
            }
        });
        out
    }

    /// The frame-message timer for frames no commit or callback can show
    /// now (mutter's `queue_send_frame_messages_timeout`): it fires at the
    /// last `FRAME_DRAWN` + 6 refresh intervals (at once when none went yet),
    /// unless it is armed already.
    pub(super) fn arm_timer(&mut self, now: Instant) {
        if self.timer.is_some() {
            return;
        }
        let due = self
            .last_drawn
            .map_or(now, |d| (d + six_intervals(self.refresh_us)).max(now));
        self.timer = Some(due);
    }

    /// The same timer at the compositor's next refresh: a shown window the
    /// bridge itself holds (a request or a resize hold freezes it) cannot
    /// commit, where mutter paints its frozen actor at the next stage update
    /// and sends `FRAME_DRAWN` after that paint.
    pub(super) fn arm_timer_next_refresh(&mut self, now: Instant) {
        if self.timer.is_some() {
            return;
        }
        let interval = Duration::from_micros(u64::from(refresh_or_default(self.refresh_us)));
        self.timer = Some(now + interval);
    }

    /// The same timer at the pace of the compositor's paints, for a window
    /// mutter paints that the bridge does not show (`unshown`): mutter sends
    /// its `FRAME_DRAWN` after the stage's next paint, which comes at once on
    /// an idle stage and at most once a refresh interval; with nothing to
    /// paint the timer keeps that pace: at once, or one refresh interval
    /// after the last `FRAME_DRAWN` when that is later.
    pub(super) fn arm_timer_paint(&mut self, now: Instant) {
        if self.timer.is_some() {
            return;
        }
        let interval = Duration::from_micros(u64::from(refresh_or_default(self.refresh_us)));
        let due = self.last_drawn.map_or(now, |d| (d + interval).max(now));
        self.timer = Some(due);
    }

    /// An armed timer goes to the paint pace ([`FrameSync::arm_timer_paint`]),
    /// never later than it was: mutter now paints the window, and its
    /// `paint()` cancels the frame-message timer of a window it paints and
    /// gives the frames to that paint, whose after_paint sends them
    /// (meta-window-actor-x11.c:1137-1145, 1219-1229).
    pub(super) fn rearm_timer_paint(&mut self, now: Instant) {
        let Some(armed) = self.timer.take() else {
            return;
        };
        self.arm_timer_paint(now);
        self.timer = self.timer.map(|t| t.min(armed));
    }

    /// The compositor's refresh interval in us as another window's
    /// presentation said it (0: not known, kept as it is): a window with no
    /// surface of its own has no presentation to learn it from, and mutter's
    /// timer uses its monitor's refresh rate.
    pub(super) fn set_refresh_us(&mut self, refresh_us: u32) {
        if refresh_us != 0 {
            self.refresh_us = refresh_us;
        }
    }

    /// The last commit's frame callback came: the surface is shown (a commit
    /// now would be painted and get its callback).
    pub(super) fn is_shown(&self) -> bool {
        self.shown
    }

    /// The next deadline of the frame messages (the timer, or the callback
    /// of a commit carrying frames).
    pub(super) fn frame_deadline(&self) -> Option<Instant> {
        match (self.timer, self.callback_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The frame messages are due at `now`: the timer fired, or the callback
    /// of a commit carrying frames did not come (the surface is not shown).
    /// mutter's `finish_incomplete`: every frame whose `FRAME_DRAWN` has not
    /// gone, newest first (its walk from the list's head,
    /// meta-sync-counter.c:544-567); the caller sends `FRAME_DRAWN` and then
    /// zeroed `FRAME_TIMINGS` for each. A later callback or presentation sends
    /// nothing more for them. The second value: a drag resize waited for the
    /// callback that did not come (it goes now).
    pub(super) fn frames_due(&mut self, now: Instant) -> Option<(Vec<u64>, bool)> {
        let missed = self.callback_due.is_some_and(|d| now >= d);
        if !(self.timer.is_some_and(|d| now >= d) || missed) {
            return None;
        }
        self.timer = None;
        self.callback_due = None;
        if missed {
            self.shown = false;
            self.inflight = None;
        }
        let mut out = Vec::new();
        self.frames.retain(|f| {
            if f.drawn.is_none() {
                out.push(f.serial);
                false
            } else {
                true
            }
        });
        if !out.is_empty() {
            self.last_drawn = Some(now);
        }
        let release = missed && self.release.take().is_some();
        Some((out, release))
    }
}

/// A counter value as the X SYNC INT64 it is (mutter's `int64_t`).
fn int64(v: u64) -> i64 {
    v as i64
}

/// mutter's `serial % 2 == 1` on its `int64_t`: C's remainder of a negative
/// odd value is -1, so only a positive odd value is odd
/// (meta-sync-counter.c:336-337).
fn odd(v: u64) -> bool {
    int64(v) % 2 == 1
}

fn refresh_or_default(refresh_us: u32) -> u32 {
    if refresh_us == 0 {
        DEFAULT_REFRESH_US
    } else {
        refresh_us
    }
}

/// mutter's timer interval: six refresh intervals.
fn six_intervals(refresh_us: u32) -> Duration {
    Duration::from_micros(u64::from(refresh_or_default(refresh_us)) * 6)
}

/// mutter's `t` from `CLOCK_MONOTONIC` microseconds
/// (`meta_compositor_monotonic_to_high_res_xserver_time`):
/// `((us/1000) & 0xffffffff) * 1000 + us % 1000`.
pub(super) fn frame_time(us: u64) -> u64 {
    ((us / 1000) & 0xffff_ffff) * 1000 + us % 1000
}

/// `_NET_WM_FRAME_DRAWN`'s words for `serial` drawn at mutter's `t`.
pub(super) fn frame_drawn(serial: u64, t: u64) -> [u32; 4] {
    [lo(serial), hi(serial), lo(t), hi(t)]
}

/// `_NET_WM_FRAME_TIMINGS`' words (`do_send_frame_timings`): `t` is the
/// frame's `FRAME_DRAWN` time; the presentation (`CLOCK_MONOTONIC` us, ns
/// refresh) gives data[2] = frame_time(presentation) - t (0 becomes 1; sent
/// as the int32 it is when it fits, else 0) and data[3] = the refresh
/// interval in us (0 unknown); a discarded or unknown presentation gives 0
/// and 0 (`finish_incomplete`, R measured `[0,0,0,0,2000]`). data[4] is
/// mutter's `1000 * META_SYNC_DELAY`.
pub(super) fn frame_timings(serial: u64, t: u64, p: Presented) -> [u32; 5] {
    let (offset, refresh) = match p {
        Some((us, refresh_ns)) if us != 0 => {
            let d = frame_time(us) as i64 - t as i64;
            let d = if d == 0 { 1 } else { d };
            (
                i32::try_from(d).map_or(0, |v| v as u32),
                ((u64::from(refresh_ns) + 500) / 1000) as u32,
            )
        }
        _ => (0, 0),
    };
    [lo(serial), hi(serial), offset, refresh, 2000]
}

pub(super) fn lo(v: u64) -> u32 {
    v as u32
}

pub(super) fn hi(v: u64) -> u32 {
    (v >> 32) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Instant {
        static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *BASE.get_or_init(Instant::now)
    }

    fn at(ms: u64) -> Instant {
        base() + Duration::from_millis(ms)
    }

    fn extended() -> FrameSync {
        let mut s = FrameSync::default();
        s.set_counters(&[10, 11]);
        s.set_alarm(Some(20));
        s
    }

    #[test]
    fn one_counter_is_basic_and_two_are_extended() {
        let mut s = FrameSync::default();
        assert_eq!(s.mode(), None, "no counters");
        s.set_counters(&[10]);
        assert_eq!((s.mode(), s.counter()), (Some(Mode::Basic), Some(10)));
        s.set_counters(&[10, 11]);
        assert_eq!((s.mode(), s.counter()), (Some(Mode::Extended), Some(11)));
        s.set_counters(&[10, 11, 12]);
        assert_eq!((s.mode(), s.counter()), (Some(Mode::Extended), Some(11)));
        s.set_counters(&[]);
        assert_eq!((s.mode(), s.counter()), (None, None));
        s.set_counters(&[10, 0]);
        assert_eq!(s.mode(), None, "a counter of None is no counter");
    }

    #[test]
    fn extended_odd_values_freeze_without_a_bound_and_even_values_do_not() {
        let mut s = extended();
        s.update_serial(1, at(0));
        assert!(s.frozen(), "odd");
        assert!(!s.timeout(at(100_000)), "no request: nothing times out");
        assert!(s.frozen(), "an odd value freezes without a bound");
        s.update_serial(0, at(0));
        assert!(!s.frozen(), "even");
        s.update_serial(2, at(0));
        assert!(!s.frozen(), "even");
        let mut b = FrameSync::default();
        b.set_counters(&[10]);
        b.update_serial(1, at(0));
        assert!(!b.frozen(), "a basic counter's odd value is not a frame");
    }

    #[test]
    fn an_odd_freeze_is_logged_once_at_show_or_after_a_second() {
        let mut s = extended();
        s.update_serial(1, at(0));
        assert!(s.odd_freeze_to_log(at(0), true), "odd at show");
        assert!(!s.odd_freeze_to_log(at(5000), false), "once per freeze");
        s.alarm_notify(2, at(10));
        s.alarm_notify(3, at(20));
        assert!(!s.odd_freeze_to_log(at(1019), false), "under a second");
        assert_eq!(s.odd_log_due(), Some(at(1020)));
        assert!(s.odd_freeze_to_log(at(1020), false), "a second frozen");
        assert!(!s.odd_freeze_to_log(at(9000), false));
    }

    #[test]
    fn writes_the_query_saw_are_not_counted_twice() {
        // the alarm is made before the query: a write between the two fires
        // it, and the query has that write already
        let mut s = extended();
        s.queried(4, at(0));
        assert!(s.queue_at_show(), "the even value at show queues its frame");
        assert_eq!(
            s.alarm_notify(3, at(1)),
            Answer::default(),
            "an older write"
        );
        assert_eq!(
            s.alarm_notify(4, at(1)),
            Answer::default(),
            "the queried one"
        );
        assert_eq!(s.serial(), 4);
        assert_eq!(s.alarm_notify(6, at(2)).frame, Some(6), "a new write");
        let (_, carried) = s.commit(at(3), true, false);
        assert_eq!(carried, 2, "frames 4 and 6, once each");
        assert_eq!(
            s.alarm_notify(5, at(4)).frame,
            None,
            "later values count again"
        );
        assert_eq!(s.serial(), 5);
    }

    #[test]
    fn a_wait_value_freezes_basic_and_extended_until_the_answer() {
        let mut s = extended();
        s.update_serial(4, at(0));
        let wait = s.request(at(0)).expect("a request");
        assert_eq!(wait, 4 + WAIT_DELTA);
        assert!(s.frozen(), "serial < wait");
        assert!(!s.can_request(), "one outstanding");
        // an odd value does not answer an extended request
        let a = s.alarm_notify(wait + 1, at(1));
        assert!(!a.answered && s.frozen());
        let a = s.alarm_notify(wait - 2, at(2));
        assert!(!a.answered && s.frozen(), "an even value below the wait");
        assert_eq!(a.frame, Some(wait - 2), "still queues its frame");
        let a = s.alarm_notify(wait, at(3));
        assert!(a.answered && !s.frozen());
        assert_eq!(a.frame, Some(wait), "extended even queues a frame");
        assert!(s.can_request(), "the answer ended it");
    }

    #[test]
    fn basic_answers_an_odd_value_and_has_no_frame_messages() {
        let mut s = FrameSync::default();
        s.set_counters(&[10]);
        s.set_alarm(Some(20));
        // the wiring sets the counter to 0 before the first basic request
        s.update_serial(0, at(0));
        let wait = s.request(at(0)).expect("a request");
        assert_eq!(wait, WAIT_DELTA, "serial 0 + 240");
        let a = s.alarm_notify(wait + 1, at(1));
        assert!(a.answered, "basic answers any value >= wait");
        assert_eq!(a.frame, None, "no frame messages for a basic counter");
        assert!(!s.queue_at_show(), "nor at show");
    }

    #[test]
    fn no_request_without_a_counter_or_an_alarm() {
        let mut s = FrameSync::default();
        assert_eq!(s.request(at(0)), None, "no counter");
        s.set_counters(&[10]);
        assert_eq!(s.request(at(0)), None, "a basic counter before its alarm");
        s.set_alarm(Some(20));
        assert!(s.request(at(0)).is_some());
    }

    #[test]
    fn only_one_request_is_outstanding_and_a_timeout_disables_and_thaws() {
        let mut s = extended();
        s.update_serial(4, at(0));
        assert!(s.request(at(0)).is_some());
        assert!(s.request(at(1)).is_none(), "one outstanding");
        assert_eq!(s.remaining(at(400)), Some(Duration::from_millis(600)));
        assert!(!s.timeout(at(999)), "before the bound");
        assert!(s.timeout(at(1000)), "the 1 s bound");
        assert!(!s.frozen(), "thawed");
        assert!(!s.can_request(), "disabled");
        assert_eq!(s.request(at(1001)), None, "no request while disabled");
        let a = s.alarm_notify(6, at(1100));
        assert!(!a.answered);
        assert!(s.can_request(), "a counter update re-enables");
    }

    #[test]
    fn the_wait_is_serial_plus_240_and_is_split_in_two_words() {
        let mut s = extended();
        s.update_serial(0x1_0000_0000, at(0));
        let wait = s.request(at(0)).expect("request");
        assert_eq!(wait, 0x1_0000_0000 + 240);
        assert_eq!(u64::from(lo(wait)) | (u64::from(hi(wait)) << 32), wait);
        assert_eq!(lo(wait), 240);
        assert_eq!(hi(wait), 1);
    }

    #[test]
    fn a_wait_that_wraps_to_zero_is_still_a_request() {
        // ux_s8small 2: `wait = serial + 240` is 0 at serial -240 (2^64 - 240
        // as the u64 the model keeps), which used to read as "no request":
        // timeout() returned at `wait == 0` and never cleared requested_at,
        // so remaining() stayed Some(0) and the main loop never slept, and a
        // second request was accepted while one was outstanding. Practically
        // unreachable (GTK 3 and Qt count up from 0); a latent spin all the
        // same. The request is keyed on requested_at, as mutter keys it on
        // its timeout source (meta-sync-counter.c:226-229, 296-303)
        let serial = 0u64.wrapping_sub(240);
        assert_eq!(serial.wrapping_add(WAIT_DELTA), 0, "the wrap");
        let mut s = extended();
        s.update_serial(serial, at(0));
        assert_eq!(s.request(at(0)), Some(0), "the request goes, wait 0");
        assert!(s.has_wait(), "an outstanding request");
        assert!(!s.can_request(), "one outstanding, whatever its value");
        assert_eq!(s.request(at(1)), None);
        assert_eq!(
            s.remaining(at(400)),
            Some(Duration::from_millis(600)),
            "its 1 s bound, never due before it"
        );
        assert!(!s.timeout(at(999)), "before the bound");
        assert!(s.timeout(at(1000)), "the bound ends it");
        assert!(!s.has_wait() && s.remaining(at(1000)).is_none());
        assert!(!s.can_request(), "disabled, as after any timeout");
        // and an answer ends it as any other: 0 is >= the wait 0
        let mut s = extended();
        s.update_serial(serial, at(0));
        s.request(at(0));
        let a = s.alarm_notify(0, at(10));
        assert!(a.answered && !s.has_wait() && s.remaining(at(10)).is_none());
        assert!(s.can_request() && !s.frozen());
    }

    #[test]
    fn counter_values_compare_as_the_int64_they_are() {
        // the X SYNC counter is an INT64 and so are mutter's serials
        // (meta-sync-counter.h:34-35): -240 < 0 = its wait, so it freezes
        // (is_waiting, meta-sync-counter.c:340), -238 is no answer to a wait
        // of 0 (296), 0 is; C's `serial % 2 == 1` (336-337) is false for a
        // negative odd value, which freezes only below the wait. The bridge's
        // unsigned compare read -238 >= 0 and thawed the window at -240
        let v = |n: i64| n as u64;
        for basic in [false, true] {
            let mut s = if basic {
                let mut b = FrameSync::default();
                b.set_counters(&[10]);
                b.set_alarm(Some(20));
                b
            } else {
                extended()
            };
            s.update_serial(v(-240), at(0));
            assert_eq!(s.request(at(0)), Some(0));
            assert!(s.frozen(), "-240 is below the wait of 0");
            let a = s.alarm_notify(v(-239), at(1));
            assert!(!a.answered && s.frozen(), "-239 < 0");
            let a = s.alarm_notify(v(-238), at(2));
            assert!(!a.answered && s.frozen(), "-238 < 0: no answer");
            if basic {
                assert_eq!(a.frame, None);
            } else {
                assert_eq!(a.frame, Some(v(-238)), "an even value: a frame");
            }
            let a = s.alarm_notify(0, at(3));
            assert!(a.answered && !s.frozen(), "0 answers the wait of 0");
        }
        // a negative odd value is not mutter's odd (C's -259 % 2 is -1): past
        // the wait, which stays after its answer, it freezes nothing; a
        // positive odd value does. Before any request the wait is 0, so a
        // negative value freezes the window as on mutter
        let mut s = extended();
        s.update_serial(v(-500), at(0));
        assert!(s.frozen(), "below mutter's initial wait serial of 0");
        assert_eq!(s.request(at(0)), Some(v(-260)));
        assert!(s.alarm_notify(v(-260), at(1)).answered);
        s.alarm_notify(v(-259), at(2));
        assert!(!s.frozen(), "-259: not odd in C, and past the kept wait");
        s.alarm_notify(1, at(3));
        assert!(s.frozen(), "1 is odd");
    }

    #[test]
    fn frames_are_queued_only_for_even_extended_values_and_one_per_value() {
        let mut s = extended();
        assert_eq!(s.alarm_notify(9, at(0)).frame, None, "odd");
        assert_eq!(s.alarm_notify(10, at(1)).frame, Some(10));
        assert_eq!(s.alarm_notify(12, at(2)).frame, Some(12));
        let (id, carried) = s.commit(at(3), true, false);
        assert_eq!(carried, 2, "one commit carries both");
        // (newest first, as mutter's prepended list: ux_s8small 5)
        let (drawn, _) = s.frame_done(at(10), 77, true);
        assert_eq!(drawn, vec![(12, None), (10, None)], "one FRAME_DRAWN each");
        assert_eq!(s.presented(id, Some((5, 0))), vec![(12, 77), (10, 77)]);
        assert_eq!(s.presented(id, Some((5, 0))), vec![], "one TIMINGS each");
        let (drawn, _) = s.frame_done(at(20), 78, true);
        assert!(drawn.is_empty(), "nothing more");
    }

    #[test]
    fn frames_go_newest_first_as_mutters_prepended_list_has_them() {
        // ux_s8small 5: meta_sync_counter_queue_frame_drawn prepends each
        // frame (g_list_prepend, meta-sync-counter.c:491) and every walk of
        // the list starts at its head: finish_incomplete (the timer, 544-567),
        // send_frame_drawn (after the paint, 569-585) and complete_frame (the
        // presentation, 511-542) each send the newest frame first
        let mut s = extended();
        s.alarm_notify(2, at(0));
        s.arm_timer(at(0));
        assert_eq!(s.frames_due(at(0)), Some((vec![2], false)), "at once");
        // two even values inside one six-interval wait: by the timer
        for v in [3, 4, 5, 6] {
            s.alarm_notify(v, at(10));
        }
        s.arm_timer(at(10));
        let due = at(0) + Duration::from_micros(100_002);
        assert_eq!(s.frames_due(due), Some((vec![6, 4], false)), "newest first");
        // two carried by one commit: its callback, then its presentation
        s.alarm_notify(8, at(200));
        s.alarm_notify(10, at(201));
        let (id, carried) = s.commit(at(202), true, false);
        assert_eq!(carried, 2);
        let (drawn, _) = s.frame_done(at(210), 7, true);
        assert_eq!(drawn, vec![(10, None), (8, None)], "newest first");
        assert_eq!(s.presented(id, Some((9, 0))), vec![(10, 7), (8, 7)]);
    }

    #[test]
    fn a_painted_timer_comes_forward_to_the_paint_pace_never_later() {
        // ux_s8small 3: mutter's paint() cancels the frame-message timer of
        // a window it paints (meta-window-actor-x11.c:1137-1145): an armed
        // six-interval timer goes to the paint pace, one refresh interval
        // after the last FRAME_DRAWN (or at once when that is past)
        let mut s = extended();
        s.alarm_notify(2, at(0));
        s.arm_timer(at(0));
        assert_eq!(s.frames_due(at(0)), Some((vec![2], false)));
        s.alarm_notify(4, at(5));
        s.arm_timer(at(5));
        assert_eq!(
            s.frame_deadline(),
            Some(at(0) + Duration::from_micros(100_002))
        );
        s.rearm_timer_paint(at(8));
        assert_eq!(
            s.frame_deadline(),
            Some(at(0) + Duration::from_micros(16_667)),
            "the paint pace"
        );
        // past one interval since the last: at once
        let mut l = extended();
        l.alarm_notify(2, at(0));
        l.arm_timer(at(0));
        l.frames_due(at(0));
        l.alarm_notify(4, at(40));
        l.arm_timer(at(40));
        l.rearm_timer_paint(at(50));
        assert_eq!(l.frame_deadline(), Some(at(50)));
        // never later than it was armed (a refresh interval learnt since
        // that is longer than the six intervals it was armed with), and
        // nothing armed stays so
        let mut e = extended();
        e.alarm_notify(2, at(0));
        e.arm_timer(at(0));
        e.frames_due(at(0));
        e.alarm_notify(4, at(5));
        e.arm_timer(at(5));
        e.set_refresh_us(200_000);
        e.rearm_timer_paint(at(8));
        assert_eq!(
            e.frame_deadline(),
            Some(at(0) + Duration::from_micros(100_002))
        );
        let mut n = extended();
        n.rearm_timer_paint(at(0));
        assert_eq!(n.frame_deadline(), None);
    }

    #[test]
    fn frame_drawn_goes_at_the_callback_of_the_commit_carrying_it_not_earlier() {
        let mut s = extended();
        // a commit made before the frame was queued, then the frame
        s.commit(at(0), true, false);
        let (drawn, _) = s.frame_done(at(1), 1, true);
        assert!(drawn.is_empty());
        s.alarm_notify(2, at(2));
        assert!(!s.carry_inflight(at(2)), "no commit in flight");
        let (drawn, _) = s.frame_done(at(3), 2, true);
        assert!(
            drawn.is_empty(),
            "a callback without its commit sends nothing"
        );
        let (id, carried) = s.commit(at(4), true, false);
        assert_eq!((id, carried), (2, 1));
        // a frame queued while that commit is in flight, not on it: its
        // callback sends 2 only
        s.alarm_notify(4, at(5));
        let (drawn, _) = s.frame_done(at(6), 9, true);
        assert_eq!(drawn, vec![(2, None)], "4 is not on that commit");
        let (id, carried) = s.commit(at(7), true, false);
        assert_eq!((id, carried), (3, 1));
        let (drawn, _) = s.frame_done(at(8), 10, true);
        assert_eq!(drawn, vec![(4, None)]);
        // one that rides the commit in flight (nothing new to copy)
        s.commit(at(9), true, false);
        s.alarm_notify(6, at(10));
        assert!(s.carry_inflight(at(10)));
        let (drawn, _) = s.frame_done(at(11), 11, true);
        assert_eq!(drawn, vec![(6, None)]);
    }

    #[test]
    fn a_presentation_before_the_callback_waits_for_the_frame_drawn() {
        let mut s = extended();
        s.alarm_notify(2, at(0));
        let (id, _) = s.commit(at(1), true, false);
        assert_eq!(s.presented(id, Some((1000, 16_666_666))), vec![]);
        let (drawn, _) = s.frame_done(at(2), 1, true);
        assert_eq!(drawn, vec![(2, Some(Some((1000, 16_666_666))))]);
        assert!(!s.undrawn());
        assert_eq!(s.presented(id, None), vec![], "it is done");
    }

    #[test]
    fn a_property_read_back_answers_a_pending_request_only_when_the_value_is_new() {
        // the property is re-read while a request is outstanding: a write the
        // old alarm never saw is the answer an AlarmNotify would have given
        let mut s = extended();
        s.queried(4, at(0));
        let wait = s.request(at(1)).expect("a request");
        let a = s.queried(4, at(2));
        assert!(
            !a.answered && s.has_wait(),
            "the same value answers nothing"
        );
        assert_eq!(a.frame, None, "a query queues no frame (R does not)");
        let a = s.queried(wait, at(3));
        assert!(a.answered && !s.has_wait() && !s.frozen());
        assert_eq!(a.frame, None);
        // an odd extended value is no answer
        let mut e = extended();
        e.queried(4, at(0));
        e.request(at(1));
        let a = e.queried(wait + 1, at(2));
        assert!(!a.answered && e.has_wait(), "odd: not an answer");
    }

    #[test]
    fn without_a_presentation_a_drawn_frame_is_done_once_its_timings_went() {
        // no wp_presentation: the zeroed TIMINGS go with FRAME_DRAWN, so the
        // frame must not stay in the list for the counter's lifetime
        let mut s = extended();
        for i in 0..32u64 {
            let v = (i + 1) * 2;
            s.alarm_notify(v, at(i));
            s.commit(at(i), true, false);
            let (drawn, _) = s.frame_done(at(i), v, false);
            assert_eq!(drawn.iter().map(|d| d.0).collect::<Vec<_>>(), vec![v]);
        }
        assert_eq!(s.frames_len(), 0, "no frame kept without a presentation");
        // with wp_presentation a frame stays until its commit is presented
        let mut p = extended();
        p.alarm_notify(2, at(0));
        let (id, _) = p.commit(at(0), true, false);
        p.frame_done(at(1), 3, true);
        assert_eq!(p.frames_len(), 1, "it waits for the presentation");
        assert_eq!(p.presented(id, None), vec![(2, 3)]);
        assert_eq!(p.frames_len(), 0);
    }

    #[test]
    fn the_timer_fires_at_once_at_show_and_six_intervals_after_the_last_frame() {
        let mut s = extended();
        assert!(s.queue_at_show(), "even at show");
        s.arm_timer(at(0));
        assert_eq!(
            s.frame_deadline(),
            Some(at(0)),
            "nothing drawn yet: at once"
        );
        let (id, carried) = s.commit(at(0), true, false);
        assert_eq!(
            carried, 0,
            "no commit carries a frame while the timer is armed"
        );
        assert_eq!(id, 1);
        assert_eq!(s.frames_due(at(0)), Some((vec![0], false)));
        assert_eq!(s.frames_due(at(1)), None, "fired once");
        let (drawn, _) = s.frame_done(at(2), 5, true);
        assert!(drawn.is_empty(), "a later callback sends nothing for it");
        // a suspended window's frame 6 x 16667 us after the last FRAME_DRAWN
        s.alarm_notify(2, at(10));
        s.arm_timer(at(10));
        assert_eq!(
            s.frame_deadline(),
            Some(at(0) + Duration::from_micros(100_002))
        );
        assert_eq!(s.frames_due(at(100)), None);
        assert_eq!(
            s.frames_due(at(0) + Duration::from_micros(100_002)),
            Some((vec![2], false))
        );
        // the presented refresh changes the interval
        s.presented(id, Some((1, 10_000_000)));
        s.alarm_notify(4, at(150));
        s.arm_timer(at(150));
        assert_eq!(
            s.frame_deadline(),
            Some(at(0) + Duration::from_micros(100_002) + Duration::from_micros(60_000))
        );
    }

    #[test]
    fn a_missing_callback_sends_the_frames_and_the_waiting_resize() {
        let mut s = extended();
        s.alarm_notify(2, at(0));
        let (_, carried) = s.commit(at(0), true, true);
        assert_eq!(carried, 1);
        assert_eq!(s.frames_due(at(99)), None);
        assert_eq!(s.frames_due(at(101)), Some((vec![2], true)));
        assert!(!s.is_shown(), "the surface is not shown");
        let (drawn, release) = s.frame_done(at(120), 1, true);
        assert!(
            drawn.is_empty() && !release,
            "nothing more at a late callback"
        );
    }

    #[test]
    fn frames_waiting_behind_a_callback_that_does_not_come_go_by_the_timer() {
        let mut s = extended();
        s.commit(at(0), true, false);
        s.alarm_notify(2, at(10));
        s.expect_callback(at(10));
        assert_eq!(s.frames_due(at(110)), None);
        assert_eq!(s.frames_due(at(111)), Some((vec![2], false)));
    }

    #[test]
    fn the_resize_goes_at_the_callback_of_the_answered_frames_commit() {
        let mut s = extended();
        s.commit(at(0), true, false);
        let (_, release) = s.frame_done(at(1), 1, true);
        assert!(!release, "an earlier commit's callback releases nothing");
        let (id, _) = s.commit(at(2), true, true);
        assert_eq!(id, 2);
        let (_, release) = s.frame_done(at(3), 2, true);
        assert!(release, "the answered frame's commit");
        let (_, release) = s.frame_done(at(4), 3, true);
        assert!(!release, "once");
        // without callbacks, right after its own commit only
        s.commit(at(5), false, true);
        assert!(!s.take_release(2));
        assert!(s.take_release(3));
        assert!(!s.take_release(3));
    }

    #[test]
    fn a_frozen_shown_window_sends_its_frame_at_the_next_refresh() {
        let mut s = extended();
        s.commit(at(0), true, false);
        s.frame_done(at(5), 1, true);
        assert!(s.is_shown());
        s.alarm_notify(2, at(10));
        s.arm_timer_next_refresh(at(10));
        assert_eq!(
            s.frame_deadline(),
            Some(at(10) + Duration::from_micros(16_667))
        );
    }

    #[test]
    fn a_painted_window_the_bridge_does_not_show_gets_its_frames_at_the_paint_pace() {
        // an on-screen window mutter paints (a drag icon): its FRAME_DRAWN
        // goes after the stage's next paint, at once on an idle stage and at
        // most once a refresh interval, never mutter's six intervals of an
        // unpainted window
        let mut s = extended();
        s.alarm_notify(2, at(0));
        s.arm_timer_paint(at(0));
        assert_eq!(s.frame_deadline(), Some(at(0)), "none drawn: at once");
        assert_eq!(s.frames_due(at(0)), Some((vec![2], false)));
        s.alarm_notify(4, at(5));
        s.arm_timer_paint(at(5));
        assert_eq!(
            s.frame_deadline(),
            Some(at(0) + Duration::from_micros(16_667)),
            "one interval after the last FRAME_DRAWN"
        );
        assert_eq!(s.frames_due(at(16)), None);
        assert_eq!(
            s.frames_due(at(0) + Duration::from_micros(16_667)),
            Some((vec![4], false))
        );
        // an idle stage: a frame long after the last goes at once
        s.alarm_notify(6, at(500));
        s.arm_timer_paint(at(500));
        assert_eq!(s.frame_deadline(), Some(at(500)));
        assert_eq!(s.frames_due(at(500)), Some((vec![6], false)));
        // another window's presented refresh (144 Hz) sets the pace
        s.set_refresh_us(6_944);
        s.set_refresh_us(0);
        s.alarm_notify(8, at(501));
        s.arm_timer_paint(at(501));
        assert_eq!(
            s.frame_deadline(),
            Some(at(500) + Duration::from_micros(6_944)),
            "0 keeps the known interval"
        );
    }

    #[test]
    fn a_new_counter_forgets_the_old_ones_state() {
        let mut s = extended();
        s.update_serial(4, at(0));
        s.request(at(0));
        s.alarm_notify(6, at(1));
        s.set_counters(&[30, 31]);
        assert!(!s.has_wait() && !s.undrawn() && s.alarm().is_none());
        s.set_counters(&[30, 31]);
        assert_eq!(s.counter(), Some(31));
    }

    #[test]
    fn a_new_counter_keeps_the_held_steps_release_at_the_answered_frames_commit() {
        // the property changes between the answered frame's commit and its
        // callback: the held drag step still goes at that callback
        let answered = || {
            let mut s = extended();
            s.request(at(0));
            assert!(s.alarm_notify(240, at(1)).answered);
            s.commit(at(2), true, true);
            s.set_counters(&[30, 31]);
            assert!(!s.has_wait() && !s.undrawn() && s.alarm().is_none());
            s
        };
        let (_, release) = answered().frame_done(at(3), 1, true);
        assert!(release, "at the callback");
        // a covered window, whose callback does not come: by its deadline
        assert_eq!(answered().frames_due(at(103)), Some((vec![], true)));
        // with no step held, the commit in flight is forgotten as before
        let mut s = extended();
        s.alarm_notify(2, at(0));
        s.commit(at(0), true, false);
        s.set_counters(&[30, 31]);
        assert_eq!((s.inflight(), s.frame_deadline()), (None, None));
    }

    #[test]
    fn frame_time_is_mutters_formula() {
        // 12_345_678 us: ((12345) & 0xffffffff) * 1000 + 678
        assert_eq!(frame_time(12_345_678), 12_345_678);
        // beyond 32 bits of milliseconds the high milliseconds wrap first
        let us = (u64::from(u32::MAX) + 2) * 1000 + 7;
        let t = frame_time(us);
        assert_eq!(t, 1007);
        assert_eq!(lo(t), 1007);
    }

    #[test]
    fn frame_drawn_words() {
        assert_eq!(
            frame_drawn(0x1_0000_0004, 0x2_0000_0005),
            [4, 1, 5, 2],
            "[low32(serial), high32(serial), low32(t), high32(t)]"
        );
    }

    #[test]
    fn timings_words() {
        let us = 12_345_678;
        let t = frame_time(us);
        // refresh 16_667_000 ns = 16_667 us
        assert_eq!(
            frame_timings(9, t, Some((us + 1234, 16_667_000))),
            [9, 0, 1234, 16_667, 2000]
        );
        assert_eq!(
            frame_timings(0x1_0000_0009, t, None),
            [9, 1, 0, 0, 2000],
            "discarded or unknown: 0 and 0 (R measured [0,0,0,0,2000])"
        );
        assert_eq!(
            frame_timings(9, t, Some((0, 16_667_000))),
            [9, 0, 0, 0, 2000],
            "a presentation time of 0 is unknown"
        );
        assert_eq!(
            frame_timings(9, t, Some((us, 16_667_000))),
            [9, 0, 1, 16_667, 2000],
            "a zero offset becomes 1"
        );
    }

    #[test]
    fn timings_keep_a_negative_offset_as_its_int32_bits_and_drop_one_beyond_int32() {
        let us = 10_000_000;
        let t = frame_time(us);
        let d = frame_timings(9, t, Some((us - 2_000, 0)));
        assert_eq!(d[2], (-2_000i32) as u32, "negative: its int32 bits");
        let far = us + i32::MAX as u64 + 1;
        assert_eq!(frame_timings(9, t, Some((far, 0)))[2], 0, "beyond int32: 0");
        let edge = us + i32::MAX as u64;
        assert_eq!(frame_timings(9, t, Some((edge, 0)))[2], i32::MAX as u32);
    }

    #[test]
    fn timings_refresh_is_rounded_from_nanoseconds() {
        let p = |ns| frame_timings(1, 0, Some((5, ns)))[3];
        assert_eq!(p(16_666_666), 16_667);
        assert_eq!(p(16_666_400), 16_666);
        assert_eq!(p(0), 0, "unknown");
    }
}
