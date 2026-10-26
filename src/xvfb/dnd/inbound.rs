//! Wayland -> X: a Wayland app's drag (Nautilus' files, Firefox's links)
//! over a shown X window, with the bridge as the XDND source on the engine
//! display, from its window D, as mutter is for its own Xwayland
//! (`meta_x11_drag_dest_*`, `xdnd_send_*` in `meta-xwayland-dnd.c`):
//!
//! - `enter` on a shown window's content: D takes `XdndSelection`, then
//!   `XdndEnter` with the offer's types verbatim (more than three: in
//!   `XdndTypeList`) in the version both speak (the lower of 5 and the
//!   target's `XdndAware`; mutter always says 5), sent to the target's
//!   proxy if it has a valid one; then the first `XdndPosition`. The offer's
//!   actions are set to the source's, with no preference, so the
//!   compositor's choice (the user's modifier, else copy before move before
//!   ask) is the action each `XdndPosition` asks for, as mutter asks for
//!   the user's action or else the source's (`xdnd_send_position`).
//! - `motion`: `XdndPosition`, one at a time: while one waits for its
//!   `XdndStatus` the newest position waits (XDND's flow), at most
//!   [`STATUS_WAIT`].
//! - `XdndStatus` from the target: `accept` with the source's first type
//!   (or none when the target refuses, or accepts with no action or link,
//!   which mutter's `atom_to_action` makes no action either), and the
//!   target's action as the preferred one.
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
//!
//! The header and shadow surfaces of a shown window are no drop target (a
//! title bar takes no drop on GNOME's Xwayland either: its target refuses
//! positions outside its window); nor is a window without `XdndAware` 3 or
//! later. Over those the offer is neither accepted nor given actions, so the
//! compositor shows that no drop is possible.

use super::codec::XAction;
use super::offer::{Offers, final_action};
use super::tables::{Serve, enter_types, serve, to_wl, to_x};
use super::{ALL, Cmd, Millis, NONE, OfferId, XTarget, XWindow};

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
    /// The X target, `None` over a header, a shadow or a window that does
    /// not speak XDND.
    to: Option<XTarget>,
    /// `XdndEnter` was sent: an `XdndLeave` or an `XdndDrop` is owed.
    entered: bool,
    /// An `XdndPosition` sent then waits for its `XdndStatus`.
    waiting: Option<Millis>,
    /// The newest position not sent yet, and its time.
    pending: Option<((i16, i16), u32)>,
    /// The target's last `XdndStatus`: whether it takes the drop, and its
    /// action.
    status: Option<(bool, XAction)>,
    /// The `XdndDrop` time, once dropped.
    drop_time: Option<u32>,
    /// Dropped: given up at this time unless a conversion runs.
    deadline: Millis,
    /// Conversions of its data running.
    transfers: u32,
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

    /// `wl_data_device.enter` with `offer` (introduced, not named yet) on a
    /// surface whose X target is `to` (see the module's rules for `None`),
    /// at root position `root` and compositor time `time` (ms).
    #[allow(clippy::too_many_arguments)]
    pub fn enter(
        &mut self,
        offers: &mut Offers,
        offer: OfferId,
        serial: u32,
        to: Option<XTarget>,
        root: (i16, i16),
        time: u32,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        // the compositor leaves before it enters again; if not, this is that
        // leave
        self.leave(offers, out);
        if !offers.entered(offer, serial) {
            return;
        }
        let (types, source_actions) = offers
            .get(offer)
            .map(|o| (enter_types(&o.mimes), o.source_actions))
            .unwrap_or_default();
        let to = to.filter(|_| !types.is_empty() && source_actions & ALL != 0);
        let mut d = Drag {
            offer,
            to,
            entered: false,
            waiting: None,
            pending: None,
            status: None,
            drop_time: None,
            deadline: 0,
            transfers: 0,
        };
        if let Some(t) = to {
            if !self.owned {
                self.owned = true;
                out.push(Cmd::OwnSelection);
            }
            out.push(Cmd::SendEnter { to: t, types });
            d.entered = true;
            offers.set_actions(offer, source_actions & ALL, NONE, out);
            Self::position(&mut d, offers, root, time, now, out);
        }
        self.active = Some(d);
    }

    /// The action an `XdndPosition` asks for: the compositor's choice, or
    /// before it made one, the source's actions' first (mutter's
    /// `action_to_atom` of them).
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
        out.push(Cmd::SendPosition {
            to,
            root,
            time,
            action: Self::requested(offers, d.offer),
        });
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
        let wl = to_wl(action);
        let takes = accept && wl != NONE;
        d.status = Some((takes, action));
        if takes {
            offers.accept_any(d.offer, out);
            let source = offers.get(d.offer).map_or(NONE, |o| o.source_actions) & ALL;
            let preferred = if source & wl != 0 { wl } else { NONE };
            offers.set_actions(d.offer, source, preferred, out);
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
            offers.destroy(d.offer, out);
        }
        self.release_selection(out);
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
                self.release_selection(out);
            }
        }
    }

    /// An `XdndFinished` to D from window `from`: `accepted` and `action` as
    /// the message has them (they count from version 5 on).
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
        let d = self.finishing.remove(i);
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
        self.release_selection(out);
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

    /// A conversion `Receive` started for `offer` is over.
    pub fn transfer_done(&mut self, offer: OfferId, now: Millis) {
        for d in self.active.iter_mut().chain(self.finishing.iter_mut()) {
            if d.offer == offer && d.transfers > 0 {
                d.transfers -= 1;
                if d.drop_time.is_some() {
                    d.deadline = now + FINISH_TIMEOUT;
                }
            }
        }
    }

    /// Window `window` is gone: no more XDND to it.
    pub fn target_gone(&mut self, offers: &mut Offers, window: XWindow, out: &mut Vec<Cmd>) {
        if let Some(d) = self
            .active
            .as_mut()
            .filter(|d| d.to.is_some_and(|t| t.window == window))
        {
            d.to = None;
            d.entered = false;
            d.waiting = None;
            d.pending = None;
            offers.accept(d.offer, None, out);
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
        self.release_selection(out);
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
        self.release_selection(out);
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

    /// Ends every drag: `XdndLeave` to the one under the pointer, every offer
    /// destroyed.
    pub fn reset(&mut self, offers: &mut Offers, out: &mut Vec<Cmd>) {
        self.leave(offers, out);
        for d in std::mem::take(&mut self.finishing) {
            offers.destroy(d.offer, out);
        }
        self.release_selection(out);
    }

    fn release_selection(&mut self, out: &mut Vec<Cmd>) {
        if self.owned && !self.busy() {
            self.owned = false;
            out.push(Cmd::DisownSelection);
        }
    }
}
