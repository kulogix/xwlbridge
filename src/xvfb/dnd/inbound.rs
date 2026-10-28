//! Wayland -> X: a Wayland app's drag (Nautilus' files, Firefox's links)
//! over a shown X window, with the bridge as the XDND source on the engine
//! display, from its window D, as mutter is for its own Xwayland
//! (`meta_x11_drag_dest_*`, `xdnd_send_*` in `meta-xwayland-dnd.c`):
//!
//! - `enter` on a shown window's content: D takes `XdndSelection` unless it
//!   has it, the window is raised in X (the X stacking need not be the
//!   desktop's, and a target that hit-tests the point, as Tk's
//!   `winfo containing` does, must find itself), then `XdndEnter` with the
//!   offer's types verbatim (more than three: in `XdndTypeList`) in the
//!   version both speak (the lower of 5 and the target's `XdndAware`;
//!   mutter always says 5), sent to the target's proxy if it has a valid
//!   one; then the first `XdndPosition`. The offer's actions are the
//!   source's, with no preference until the first status; the compositor's
//!   choice is then exactly what mutter's `xdnd_send_position` asks for
//!   (the user's action when the source offers it, else copy before move
//!   before ask), and each `XdndPosition` asks for it; when it changes (the
//!   user pressed or let go of Shift, Ctrl or Alt), a position is sent
//!   again at once, as mutter's `drag_grab_key` does. A status that accepts
//!   makes the target's action the offer's preference (`set_actions`), so
//!   the source sees the target's answer as mutter does.
//! - `motion`: `XdndPosition`, one at a time: while one waits for its
//!   `XdndStatus` the newest position waits (XDND's flow), at most
//!   [`STATUS_WAIT`].
//! - `XdndStatus` from the target: `accept` with the source's first type
//!   (or none when the target refuses, or accepts with no action or link,
//!   which mutter's `atom_to_action` makes no action either), and
//!   `set_actions` with the source's actions and the target's action
//!   preferred when the source offers it (else no preference).
//! - `drop`: `XdndDrop` when the target's last status accepted and the
//!   offer is accepted, with the X server time the caller passes (mutter's
//!   `meta_display_get_current_time_roundtrip`), else `XdndLeave` and the
//!   offer is destroyed (the source is told `cancelled`).
//! - `XdndFinished` from the target: the offer is finished with the
//!   target's action ([`final_action`]) or destroyed; [`FINISH_TIMEOUT`]
//!   after the drop, with no conversion running, it is destroyed.
//! - `leave` before a drop: `XdndLeave`, offer destroyed.
//! - A conversion of `XdndSelection` ([`Inbound::request`]) goes to the drag
//!   whose `XdndDrop` time it names, else the drag under the pointer (an
//!   earlier drop's target may still be reading while a new drag goes on).
//! - D keeps `XdndSelection` once it has it, as mutter keeps it for its own
//!   window (it is mutter's at rest on GNOME's Xwayland): it is never given
//!   up, only taken by an X client (an X source at the start of its drag),
//!   which XFixes reports ([`Inbound::lost_selection`]). A disown could
//!   only clear the ownership of a client that took it since.
//!
//! The header and shadow surfaces of a shown window are no drop target (a
//! title bar takes no drop on GNOME's Xwayland either: its target refuses
//! positions outside its window); nor is a window without `XdndAware` 3 or
//! later. Over those the offer is neither accepted nor given actions, so the
//! compositor shows that no drop is possible.

use super::codec::XAction;
use super::offer::{Offers, final_action};
use super::tables::{Serve, enter_types, serve, to_wl, to_x};
use super::{ALL, Cmd, Enter, Millis, NONE, OfferId, XTarget, XWindow};

/// How long an `XdndPosition` waits for its `XdndStatus` before the newest
/// position goes anyway: XDND has the source wait, which would freeze the
/// drag over a target that never answers.
pub const STATUS_WAIT: Millis = 200;
/// How long a dropped offer waits for its target's `XdndFinished` once no
/// conversion of its data is running (a dead or hung target).
pub const FINISH_TIMEOUT: Millis = 10_000;
/// The most drops whose targets may still be reading at once; beyond that
/// the oldest is given up.
pub const MAX_FINISHING: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Drag {
    offer: OfferId,
    /// The shown window whose surface the drag is on (content, header or
    /// shadow).
    on: Option<XWindow>,
    /// That window went away: the compositor's leave is its surface's
    /// destruction, and the offer is kept then ([`Offers::park`]).
    gone: bool,
    /// The X target, `None` over a header, a shadow or a window that does
    /// not speak XDND.
    to: Option<XTarget>,
    /// `XdndEnter` was sent: an `XdndLeave` or an `XdndDrop` is owed.
    entered: bool,
    /// An `XdndPosition` sent then waits for its `XdndStatus`.
    waiting: Option<Millis>,
    /// The newest position not sent yet, and its time.
    pending: Option<((i16, i16), u32)>,
    /// The last `XdndPosition` sent: its point, time and action.
    sent: Option<((i16, i16), u32, XAction)>,
    /// The target's last `XdndStatus`: whether it takes the drop, and its
    /// action.
    status: Option<(bool, XAction)>,
    /// The `XdndDrop` time, once dropped.
    drop_time: Option<u32>,
    /// Dropped: given up at this time unless a conversion runs.
    deadline: Millis,
    /// Conversions of its data running.
    transfers: u32,
    /// The target's `XdndFinished`, held while a conversion of its data still
    /// runs (the target may report before the bridge has served the last
    /// chunk).
    finished: Option<(bool, XAction)>,
}

/// The Wayland -> X drags: the one under the pointer, and dropped ones whose
/// targets are still reading.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Inbound {
    active: Option<Drag>,
    finishing: Vec<Drag>,
    /// D owns `XdndSelection`.
    owned: bool,
}

impl Inbound {
    /// Whether a drag needs D's `XdndSelection`.
    pub fn busy(&self) -> bool {
        self.active.is_some() || !self.finishing.is_empty()
    }

    /// D owns `XdndSelection` (as far as the machine was told).
    pub fn owns_selection(&self) -> bool {
        self.owned
    }

    /// `wl_data_device.enter` `e` (its offer introduced, not named yet) on a
    /// surface whose X target is `to` (see the module's rules for `None`).
    pub fn enter(
        &mut self,
        offers: &mut Offers,
        e: &Enter,
        to: Option<XTarget>,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        // the compositor leaves before it enters again; if not, this is that
        // leave
        self.leave(offers, out);
        let Some(offer) = e.offer else {
            return;
        };
        if !offers.entered(offer, e.serial) {
            return;
        }
        let (types, source_actions) = offers
            .get(offer)
            .map(|o| (enter_types(&o.mimes), o.source_actions))
            .unwrap_or_default();
        let to = to.filter(|_| !types.is_empty() && source_actions & ALL != 0);
        let mut d = Drag {
            offer,
            on: e.window,
            gone: e.destroyed,
            to,
            entered: false,
            waiting: None,
            pending: None,
            sent: None,
            status: None,
            drop_time: None,
            deadline: 0,
            transfers: 0,
            finished: None,
        };
        if let Some(t) = to {
            if !self.owned {
                self.owned = true;
                out.push(Cmd::OwnSelection);
            }
            out.push(Cmd::RaiseWindow { window: t.window });
            out.push(Cmd::SendEnter { to: t, types });
            d.entered = true;
            offers.set_actions(offer, source_actions & ALL, NONE, out);
            Self::position(&mut d, offers, e.root, e.time, now, out);
        }
        self.active = Some(d);
    }

    /// The action an `XdndPosition` asks for: the compositor's choice (with
    /// the offer's actions the source's and no preference: the user's action
    /// if the source offers it, else the first of copy, move and ask the
    /// source offers, which is what mutter asks for), or before it made one,
    /// the same from the source's actions (mutter's `action_to_atom`).
    fn requested(offers: &Offers, offer: OfferId) -> XAction {
        let Some(o) = offers.get(offer) else {
            return XAction::None;
        };
        let chosen = o.action & o.source_actions;
        to_x(if chosen != NONE {
            chosen
        } else {
            o.source_actions
        })
    }

    fn position(
        d: &mut Drag,
        offers: &Offers,
        root: (i16, i16),
        time: u32,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        let Some(to) = d.to.filter(|_| d.entered) else {
            return;
        };
        if d.waiting.is_some() {
            d.pending = Some((root, time));
            return;
        }
        let action = Self::requested(offers, d.offer);
        out.push(Cmd::SendPosition {
            to,
            root,
            time,
            action,
        });
        d.sent = Some((root, time, action));
        d.waiting = Some(now);
    }

    /// `wl_data_device.motion` of the drag under the pointer.
    pub fn motion(
        &mut self,
        offers: &Offers,
        root: (i16, i16),
        time: u32,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        if let Some(d) = self.active.as_mut() {
            Self::position(d, offers, root, time, now, out);
        }
    }

    /// `wl_data_offer.action` of `offer` (already recorded): when it is the
    /// drag under the pointer's and changes what a position asks for (a
    /// modifier pressed or let go), the last position goes again with it,
    /// without a motion, as mutter's `drag_grab_key` sends one at once.
    pub fn action_changed(
        &mut self,
        offers: &Offers,
        offer: OfferId,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        let Some(d) = self.active.as_mut().filter(|d| d.offer == offer) else {
            return;
        };
        let Some((root, time, asked)) = d.sent else {
            return;
        };
        if d.pending.is_none() && Self::requested(offers, offer) != asked {
            Self::position(d, offers, root, time, now, out);
        }
    }

    /// An `XdndStatus` to D from window `from`.
    pub fn status(
        &mut self,
        offers: &mut Offers,
        from: XWindow,
        accept: bool,
        action: XAction,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        // only the target of the drag under the pointer speaks: a late
        // status after XdndLeave carries another window, or comes after drop
        let Some(d) = self
            .active
            .as_mut()
            .filter(|d| d.entered && d.to.is_some_and(|t| t.window == from))
        else {
            return;
        };
        d.waiting = None;
        let takes = accept && to_wl(action) != NONE;
        d.status = Some((takes, action));
        if takes {
            offers.accept_any(d.offer, out);
            // the target's preferred action, when the source offers it (one
            // it does not is no preference, never an invalid request)
            let source = offers.get(d.offer).map_or(NONE, |o| o.source_actions);
            let preferred = to_wl(action);
            let preferred = if preferred != NONE && source & preferred != 0 {
                preferred
            } else {
                NONE
            };
            offers.set_actions(d.offer, source & ALL, preferred, out);
        } else {
            offers.accept(d.offer, None, out);
        }
        if let Some((root, time)) = d.pending.take() {
            Self::position(d, offers, root, time, now, out);
        }
    }

    /// `wl_data_device.leave`: before a drop, the drag left for another
    /// surface or ended there; after one (mutter sends drop, then leave),
    /// nothing.
    pub fn leave(&mut self, offers: &mut Offers, out: &mut Vec<Cmd>) {
        if let Some(d) = self.active.take() {
            if let (true, Some(to)) = (d.entered, d.to) {
                out.push(Cmd::SendLeave { to });
            }
            if d.gone {
                offers.park(d.offer);
            } else {
                offers.destroy(d.offer, out);
            }
        }
    }

    /// `wl_data_device.drop`, with `x_time` the engine's server time now.
    pub fn drop(&mut self, offers: &mut Offers, x_time: u32, now: Millis, out: &mut Vec<Cmd>) {
        let Some(mut d) = self.active.take() else {
            return;
        };
        offers.dropped(d.offer);
        let takes = d.status.is_some_and(|s| s.0) && offers.accepted(d.offer);
        let to = d.to;
        match to {
            Some(to) if d.entered && takes => {
                out.push(Cmd::SendDrop { to, time: x_time });
                d.drop_time = Some(x_time);
                d.deadline = now + FINISH_TIMEOUT;
                d.waiting = None;
                d.pending = None;
                if self.finishing.len() >= MAX_FINISHING {
                    let oldest = self.finishing.remove(0);
                    offers.destroy(oldest.offer, out);
                }
                self.finishing.push(d);
            }
            to => {
                if let (true, Some(to)) = (d.entered, to) {
                    out.push(Cmd::SendLeave { to });
                }
                offers.destroy(d.offer, out);
            }
        }
    }

    /// An `XdndFinished` to D from window `from`: `accepted` and `action` as
    /// the message has them (they count from version 5 on). A conversion of
    /// the drop's data still running holds it: the offer is finished once
    /// the last one is done, as the target may report before the bridge has
    /// served the final chunk.
    pub fn finished(
        &mut self,
        offers: &mut Offers,
        from: XWindow,
        accepted: bool,
        action: XAction,
        out: &mut Vec<Cmd>,
    ) {
        // the oldest drop on that window first; a finished message before
        // the drop is the target's mistake and changes nothing
        let Some(i) = self
            .finishing
            .iter()
            .position(|d| d.to.is_some_and(|t| t.window == from))
        else {
            return;
        };
        if self.finishing[i].transfers > 0 {
            self.finishing[i].finished = Some((accepted, action));
            return;
        }
        let d = self.finishing.remove(i);
        Self::finish(offers, d, accepted, action, out);
    }

    /// Ends a dropped drag with what its target said.
    fn finish(offers: &mut Offers, d: Drag, accepted: bool, action: XAction, out: &mut Vec<Cmd>) {
        let version = d.to.map_or(5, |t| t.version);
        let succeeded = version < 5 || accepted;
        let performed = if version >= 5 { to_wl(action) } else { NONE };
        let status = d.status.map_or(NONE, |s| to_wl(s.1));
        let source = offers.get(d.offer).map_or(NONE, |o| o.source_actions);
        match final_action(status, performed, source).filter(|_| succeeded) {
            Some(f) => {
                offers.finalize(d.offer, f, out);
            }
            None => offers.destroy(d.offer, out),
        }
    }

    /// A SelectionRequest on D's `XdndSelection` for target `name` with time
    /// `time` (request `request`, the caller's key for the reply): how to
    /// answer it. [`Serve::Receive`] comes with its `Receive` command.
    pub fn request(
        &mut self,
        offers: &mut Offers,
        time: u32,
        name: &str,
        request: u64,
        out: &mut Vec<Cmd>,
    ) -> Serve {
        let d = match self
            .finishing
            .iter()
            .rposition(|d| d.drop_time == Some(time))
        {
            Some(i) => &mut self.finishing[i],
            None => match self.active.as_mut() {
                Some(d) if d.to.is_some() => d,
                _ => match self.finishing.last_mut() {
                    Some(d) => d,
                    None => return Serve::Refuse,
                },
            },
        };
        let Some(o) = offers.get(d.offer) else {
            return Serve::Refuse;
        };
        match serve(&o.mimes, name) {
            Serve::Receive(mime) => {
                if offers.receive(d.offer, &mime, request, out) {
                    d.transfers += 1;
                    Serve::Receive(mime)
                } else {
                    Serve::Refuse
                }
            }
            s => s,
        }
    }

    /// A conversion `Receive` started for `offer` is over. If the target's
    /// `XdndFinished` waited for it, the commands that end the drop.
    pub fn transfer_done(
        &mut self,
        offers: &mut Offers,
        offer: OfferId,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        if let Some(d) = self.active.as_mut()
            && d.offer == offer
            && d.transfers > 0
        {
            d.transfers -= 1;
            if d.drop_time.is_some() {
                d.deadline = now + FINISH_TIMEOUT;
            }
        }
        let mut i = 0;
        while i < self.finishing.len() {
            let d = &mut self.finishing[i];
            if d.offer != offer || d.transfers == 0 {
                i += 1;
                continue;
            }
            d.transfers -= 1;
            if d.drop_time.is_some() {
                d.deadline = now + FINISH_TIMEOUT;
            }
            if d.transfers == 0 && d.finished.is_some() {
                let d = self.finishing.remove(i);
                let (accepted, action) = d.finished.unwrap();
                Self::finish(offers, d, accepted, action, out);
            } else {
                i += 1;
            }
        }
    }

    /// The drag under the pointer has no X target any more: no XDND to it,
    /// and its offer accepts nothing (it stays until the compositor's leave
    /// or drop ends it).
    fn untarget(d: &mut Drag, offers: &mut Offers, out: &mut Vec<Cmd>) {
        d.to = None;
        d.entered = false;
        d.waiting = None;
        d.pending = None;
        d.sent = None;
        d.status = None;
        offers.accept(d.offer, None, out);
    }

    /// Window `window` is gone (before the caller destroys its surfaces): no
    /// more XDND to it, and if the drag is on one of its surfaces, that
    /// surface's leave comes next.
    pub fn target_gone(&mut self, offers: &mut Offers, window: XWindow, out: &mut Vec<Cmd>) {
        if let Some(d) = self.active.as_mut() {
            if d.to.is_some_and(|t| t.window == window) {
                Self::untarget(d, offers, out);
            }
            if d.on == Some(window) {
                d.gone = true;
            }
        }
        let mut i = 0;
        while i < self.finishing.len() {
            if self.finishing[i].to.is_some_and(|t| t.window == window) {
                let d = self.finishing.remove(i);
                offers.destroy(d.offer, out);
            } else {
                i += 1;
            }
        }
    }

    /// XFixes: another client took `XdndSelection` from D. Nothing gives it
    /// up later. The drag under the pointer cannot give its data to an X
    /// target any more (a conversion now reaches the new owner), so its XDND
    /// session ends; dropped ones whose targets still read keep going, as
    /// they do on GNOME's Xwayland.
    pub fn lost_selection(&mut self, offers: &mut Offers, out: &mut Vec<Cmd>) {
        self.owned = false;
        if let Some(d) = self.active.as_mut()
            && let (true, Some(to)) = (d.entered, d.to)
        {
            out.push(Cmd::SendLeave { to });
            Self::untarget(d, offers, out);
        }
    }

    /// Timeouts at `now`.
    pub fn tick(&mut self, offers: &mut Offers, now: Millis, out: &mut Vec<Cmd>) {
        if let Some(d) = self.active.as_mut()
            && d.waiting.is_some_and(|t| now >= t + STATUS_WAIT)
        {
            d.waiting = None;
            if let Some((root, time)) = d.pending.take() {
                Self::position(d, offers, root, time, now, out);
            }
        }
        let mut i = 0;
        while i < self.finishing.len() {
            let d = &self.finishing[i];
            if d.transfers == 0 && now >= d.deadline {
                let d = self.finishing.remove(i);
                offers.destroy(d.offer, out);
            } else {
                i += 1;
            }
        }
    }

    /// The next time [`Inbound::tick`] has something to do.
    pub fn deadline(&self) -> Option<Millis> {
        let a = self
            .active
            .as_ref()
            .and_then(|d| d.waiting.filter(|_| d.pending.is_some()))
            .map(|t| t + STATUS_WAIT);
        let f = self
            .finishing
            .iter()
            .filter(|d| d.transfers == 0)
            .map(|d| d.deadline)
            .min();
        a.into_iter().chain(f).min()
    }

    /// Ends every drag on the X side: `XdndLeave` to the target under the
    /// pointer, the dropped offers destroyed. The offer under the pointer
    /// (returned) accepts nothing and is kept: it is still the compositor's
    /// current offer until its leave or drop (which destroy it), and
    /// destroying it now would leave mutter 50.1 pointing to freed memory
    /// (see the offer module's `destroy` rule).
    pub fn reset(&mut self, offers: &mut Offers, out: &mut Vec<Cmd>) -> Option<OfferId> {
        if let Some(d) = self.active.as_mut() {
            if let (true, Some(to)) = (d.entered, d.to) {
                out.push(Cmd::SendLeave { to });
            }
            Self::untarget(d, offers, out);
        }
        for d in std::mem::take(&mut self.finishing) {
            offers.destroy(d.offer, out);
        }
        self.active.as_ref().map(|d| d.offer)
    }
}
