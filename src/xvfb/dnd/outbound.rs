//! X -> Wayland: an X app's XDND drag that leaves its shown window becomes a
//! Wayland drag of the bridge's, so it can drop on Nautilus, Firefox or
//! another shown X window, as an X app's drag on GNOME's own Xwayland does
//! (`meta_xwayland_dnd_handle_xfixes_selection_notify` and the
//! `meta_x11_source_*` functions of `meta-xwayland-dnd.c`). The bridge is an
//! ordinary Wayland client, not the compositor, so it works with what a
//! client has:
//!
//! - **Armed**: an X client took `XdndSelection` while a pointer or tablet
//!   button is held on a shown window A (mutter's candidate rule; touch is
//!   excluded, as there). A held self-drag is not a drag-and-drop. Drags
//!   inside A stay exactly as before, on the implicit grab.
//! - **Probing**: the pointer left A's window. The bridge's proxy window P
//!   (InputOnly, `XdndAware` 5) is mapped over the whole X screen and the X
//!   pointer nudged, so the X source talks XDND to P: its `XdndEnter` gives
//!   the types, which the Wayland drag must have before it reaches another
//!   client (a Wayland offer's types are fixed when it is made). No enter
//!   within [`PROBE_WAIT`]: the types are fetched (`XdndTypeList`, else
//!   TARGETS) instead.
//! - **Start**: a `wl_data_source` with the types (never a NULL source,
//!   which crashes mutter 50.1), copy, move and ask set once before
//!   `start_drag` (mutter's fixed set for X sources), from A's surface with
//!   the press' serial. The compositor's `wl_pointer.leave` that follows
//!   must not release the X buttons ([`Outbound::holds_buttons`]): the X
//!   source's drag goes on until the Wayland one ends. The drag counts as
//!   running only once the compositor says so: a taken `start_drag` sends
//!   the source a `target` event at once (mutter's drag grab sets its first
//!   focus), and before every enter of the bridge's own offer; a leave
//!   proves nothing (a shell grab such as the lock screen sends one and makes
//!   mutter ignore the `start_drag`). Proof that no drag of the bridge's
//!   runs ends it as if it never started: a button release still delivered
//!   to the pointer (mutter's drag grab takes every button event while it
//!   runs), a `wl_pointer.enter` (it sends none either; one that comes
//!   before the compositor has read `start_drag` proves nothing,
//!   [`Outbound::start_read`]), another drag's enter (one drag at a time).
//! - **Over another client's surface** (or none): P stays mapped and the X
//!   pointer parked on it. Each `XdndPosition` to P is answered with an
//!   `XdndStatus` saying what the Wayland target says (accept: the source
//!   has a target and an action; that action), and a change of target or
//!   action is sent unsolicited, exactly as mutter does
//!   (`meta_x11_source_target`, `meta_x11_source_action`).
//! - **Over a shown X window B** (the compositor enters one of the bridge's
//!   surfaces with the bridge's own offer): P is unmapped, B raised in X and
//!   the X pointer moved over it, so the X source talks XDND to B itself (X
//!   <-> X stays X-internal, with its private types and actions, as between
//!   two Xwayland windows). The bridge's own offer says what B says: with
//!   RECORD, B's `XdndStatus` and `XdndFinished` as the X server saw them;
//!   without, it accepts a copy.
//! - **Drop on another client**: `dnd_drop_performed` releases the X
//!   buttons at the parked point, the X source sends `XdndDrop` to P, and P
//!   is unmapped then (mutter hides its dnd windows at the X source's
//!   `XdndDrop`), or once the X source left P or did not drop within
//!   [`X_DROP_WAIT`] of the release; each `send(mime, fd)` converts
//!   `XdndSelection` into the fd; `dnd_finished` converts `DELETE` for a
//!   move and sends `XdndFinished(1, action)`. A late drop on P (P may be
//!   unmapped by then) is answered the same way, as long as it comes before
//!   the Wayland target is done or within [`X_DROP_WAIT`] after (mutter's
//!   Wayland drop is the X source's `XdndDrop`, so it answers a late one
//!   too).
//! - **Cancel** (Escape, a refused drop, a drop on nothing): the X source
//!   ends its drag through XDND, not a synthetic Escape it may not honour:
//!   an `XdndStatus` that refuses, then the release, so it sends
//!   `XdndLeave` (over B the pointer first goes to P, whose next answer
//!   refuses). A drop it made on P anyway gets `XdndFinished(0)`.
//! - The X source losing `XdndSelection` ends everything at once; so does
//!   the bridge's window D taking it for a Wayland drag over a shown window
//!   ([`Outbound::yield_selection`], as mutter cancels an X source's drag
//!   when a Wayland drag takes the selection), and the origin window going
//!   away ends the drag as a cancel (mutter's `destroy_data_device_origin`).
//! - **A new drag**: an X client taking `XdndSelection` with a press held
//!   arms a new drag whatever the previous owner was, as mutter starts one
//!   at every such notify. The same window taking it again after the old
//!   drag's release (Qt and Chromium keep one owner window) is a new drag
//!   too: what is left of the old one ends first, with nothing more sent to
//!   the X source ([`Outbound::owner`]).
//!
//! Every way out releases the X buttons exactly once, destroys the source
//! exactly once, and answers each `XdndDrop` P received once (but one the
//! X source moved on from). Once the X buttons are released, P stays mapped
//! only for a bounded wait.
//!
//! An offer the compositor left because the bridge destroyed the surface
//! under the drag is not destroyed at that leave but kept ([`Offers::park`])
//! until the source is gone: mutter 50.1 still points to it as the drag's
//! current offer then, and would read the freed offer on the next modifier
//! change.

use super::codec::{VERSION, XAction};
use super::offer::{Offers, final_action};
use super::tables::{source_mimes, to_wl, to_x, x_target};
use super::{ALL, ASK, COPY, Cmd, Enter, MOVE, Millis, Modifier, NONE, OfferId, SourceId, XWindow};

/// The X real modifier bits (`XkbAllModifiersMask`) the bridge mirrors.
const MOD_SHIFT: u8 = 1;
const MOD_CONTROL: u8 = 4;
const MOD_ALT: u8 = 8;
/// The mirrored modifiers in GNOME's rule's order.
const MIRRORED: [(Modifier, u8); 3] = [
    (Modifier::Shift, MOD_SHIFT),
    (Modifier::Control, MOD_CONTROL),
    (Modifier::Alt, MOD_ALT),
];
const MIRRORED_MASK: u8 = MOD_SHIFT | MOD_CONTROL | MOD_ALT;

/// A candidate's rank in [`Outbound::reconcile`], lower first: the bits it
/// changes, the physical keys it releases, three less the injected keys it
/// releases, and which of Shift, Control and Alt it changes.
type Rank = (u32, u32, u32, [bool; 3]);

/// GNOME's user action for the X modifier bits `mods` and button 2
/// (data_source_update_user_dnd_action, meta-wayland-data-device.c:426):
/// Shift moves; else Control copies; else Alt (Mod1) or button 2 asks; else
/// none.
fn user_action_of(mods: u8, button2: bool) -> u32 {
    if mods & MOD_SHIFT != 0 {
        MOVE
    } else if mods & MOD_CONTROL != 0 {
        COPY
    } else if mods & MOD_ALT != 0 || button2 {
        ASK
    } else {
        NONE
    }
}

/// data_offer_choose_action (meta-wayland-data-offer.c:270-297) before the
/// drop: `available` is the source's actions & the offer's. None available:
/// none; else the user action if available; else the offer's preferred if
/// available; else the lowest available bit.
fn choose_action(user: u32, available: u32, preferred: u32) -> u32 {
    if available == NONE {
        NONE
    } else if user & available != 0 {
        user
    } else if preferred & available != 0 {
        preferred
    } else {
        available & available.wrapping_neg()
    }
}

/// How long the X source has to answer P with an `XdndEnter` before its
/// types are fetched.
pub const PROBE_WAIT: Millis = 50;
/// How long a cancel over a shown window waits for the X source's position
/// on P (to refuse it) before it releases the buttons anyway.
pub const CANCEL_WAIT: Millis = 100;
/// How long P stays mapped after the release for the X source's drop on
/// it, and how long after the Wayland target is done such a drop is still
/// answered with what the target did (an X ClientMessage reaches P's
/// window whether P is mapped or not).
pub const X_DROP_WAIT: Millis = 500;
/// With RECORD: how long a drop on a shown window waits for that window's
/// `XdndFinished`.
pub const OWN_FINISH_TIMEOUT: Millis = 10_000;

/// The button held when an X client took `XdndSelection`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Held {
    /// The shown window it went down on.
    pub window: XWindow,
    /// That window's `wl_surface` (its protocol id): the drag's origin.
    pub origin: u32,
    /// The press' serial.
    pub serial: u32,
    /// A touch point's (no drag-and-drop then, as on GNOME's Xwayland).
    pub touch: bool,
    /// A held self-drag of a synced window is going on.
    pub self_drag: bool,
}

/// The X source's XDND session with P.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct XSession {
    source: XWindow,
    version: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Outcome {
    /// `dnd_finished`, with the source's last action.
    Finished(u32),
    /// `cancelled`.
    Cancelled,
}

/// The bridge's own offer, while its drag is over one of its surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Own {
    offer: OfferId,
    /// The shown window whose content it is, `None` for a header or shadow.
    window: Option<XWindow>,
    /// The shown window whose surface it is (content, header or shadow).
    on: Option<XWindow>,
    /// Where the pointer is.
    root: (i16, i16),
    /// That window went away: the compositor's next leave is its surface's
    /// destruction.
    gone: bool,
    /// That window's last `XdndStatus` action, seen through RECORD.
    status: XAction,
    /// The action the bridge sets as the offer's preferred: COPY without
    /// RECORD, the mirrored X target's status with it (frozen while the user
    /// action is not none).
    base: u32,
    /// The compositor's last chosen action for the offer.
    action: u32,
    dropped: bool,
    /// Dropped, with RECORD: given up at this time.
    deadline: Millis,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Drag {
    owner: XWindow,
    /// The shown window the button went down on (the drag's origin).
    origin: XWindow,
    source: SourceId,
    /// The X source's type names.
    names: Vec<String>,
    xs: Option<XSession>,
    /// The compositor showed the drag runs: an event of the source (the
    /// first comes as the drag starts), and so an enter of the own offer.
    confirmed: bool,
    /// The compositor has not read `start_drag` yet ([`Outbound::start_read`]
    /// says when it has): a pointer enter that comes now was sent before it.
    asked: bool,
    /// Such an enter came: once `start_drag` is read, no drag runs unless
    /// the compositor said that one does.
    entered: bool,
    own: Option<Own>,
    /// An own offer kept after its surface went away under the drag, until
    /// the source is destroyed (see the module's last paragraph).
    parked: Option<OfferId>,
    /// The source's last `target` named a type.
    has_target: bool,
    /// The source's last `action`.
    action: u32,
    /// The caller's keys of the conversions it started and that have not
    /// finished yet: the X source is told the drop's end only after them.
    sends: Vec<u64>,
    source_live: bool,
    released: bool,
    /// Dropped: `dnd_drop_performed`, or a drop on one of the bridge's
    /// surfaces.
    dropped: bool,
    /// The drop was on a shown X window: that window answers the X source.
    on_own: bool,
    outcome: Option<Outcome>,
    /// The X source dropped on P after the release, in this session.
    x_dropped: Option<XSession>,
    /// Nothing more is owed to the X source: its `XdndFinished` was sent,
    /// or it will not drop on P.
    x_answered: bool,
    /// A cancel over a shown window releases at this time; after the
    /// release, P is unmapped at this time (the X source did not drop on
    /// it or leave it by then).
    wait: Option<Millis>,
    /// With the Wayland side's outcome and no drop on P yet: a drop on P is
    /// answered until this time, and nothing is owed after it.
    owed_until: Option<Millis>,
    /// `source_cancelled` came: its X commands wait for the dispatch's end.
    cancel_ready: bool,
    /// The cancel came while the pointer was on a shown window.
    cancel_over_own: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Phase {
    Idle,
    Armed {
        owner: XWindow,
        held: Held,
    },
    Probing {
        owner: XWindow,
        held: Held,
        since: Millis,
        /// The type fetch asked for, by its number.
        fetching: Option<u32>,
    },
    /// An X drag with no type a Wayland drag could carry: it stays inside X.
    Declined {
        owner: XWindow,
        origin: XWindow,
    },
    Drag(Box<Drag>),
}

/// The X -> Wayland drag.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Outbound {
    phase: Phase,
    /// RECORD shows the X target's XDND replies to the X source.
    record: bool,
    /// P is mapped.
    mapped: bool,
    next_source: u32,
    next_fetch: u32,
    /// The modifiers the reverse keyboard holds in X (X modifier mask bits),
    /// and whether button 2 is held.
    held: u8,
    button2: bool,
    /// The modifiers the bridge pressed in X to mirror GNOME's action.
    injected: u8,
}

impl Outbound {
    pub fn new(record: bool) -> Outbound {
        Outbound {
            phase: Phase::Idle,
            record,
            mapped: false,
            next_source: 1,
            next_fetch: 1,
            held: 0,
            button2: false,
            injected: 0,
        }
    }

    fn map(&mut self, out: &mut Vec<Cmd>) {
        if !self.mapped {
            self.mapped = true;
            out.push(Cmd::MapProxy);
        }
    }

    fn unmap(&mut self, out: &mut Vec<Cmd>) {
        if self.mapped {
            self.mapped = false;
            out.push(Cmd::UnmapProxy);
        }
    }

    fn drag(&mut self) -> Option<&mut Drag> {
        match &mut self.phase {
            Phase::Drag(d) => Some(d),
            _ => None,
        }
    }

    /// The X buttons are held for the Wayland drag: a `wl_pointer.leave`
    /// must not release them, the drag does when it ends.
    pub fn holds_buttons(&self) -> bool {
        matches!(&self.phase, Phase::Drag(d) if !d.released)
    }

    /// A `wl_pointer.leave` while the probe is out (P is mapped and the X
    /// source has not answered yet) must not release the X buttons either:
    /// the Wayland drag starts from the answer.
    pub fn leave_keeps_buttons(&self) -> bool {
        self.holds_buttons() || matches!(&self.phase, Phase::Probing { .. })
    }

    /// The X pointer is parked on P: the compositor's drag is over another
    /// client's surface.
    pub fn parks_pointer(&self) -> bool {
        matches!(&self.phase, Phase::Drag(d)
            if d.confirmed && !d.released && d.own.and_then(|o| o.window).is_none())
    }

    /// `wl_data_device` events belong to this drag (the bridge's own offer):
    /// it runs (the compositor said so: the source's `target` event comes
    /// before every enter of the own offer) and has not dropped.
    pub fn routes_own(&self) -> bool {
        matches!(&self.phase, Phase::Drag(d)
            if d.confirmed && d.source_live && d.outcome.is_none() && !d.dropped)
    }

    /// The drag has not ended (no outcome, no drop: the X buttons are still
    /// held for it), so the compositor's drag of the source may run.
    fn open(d: &Drag) -> bool {
        d.outcome.is_none() && !d.dropped && !d.released
    }

    /// Destroys the source, once, and an own offer kept for mutter's sake
    /// with it (with the source gone, no compositor state points to it).
    fn end_source(d: &mut Drag, offers: &mut Offers, out: &mut Vec<Cmd>) {
        if d.source_live {
            d.source_live = false;
            out.push(Cmd::DestroySource { source: d.source });
        }
        if let Some(p) = d.parked.take() {
            offers.destroy(p, out);
        }
    }

    /// Proof that no drag of the bridge's source runs (see the module doc):
    /// an open drag ends as if it never started. The source is destroyed
    /// (which also ends a drag the compositor took and then stopped telling
    /// about), P refuses the X source, and `release` releases the X buttons
    /// (false: the caller sends the user's release to X itself).
    pub fn no_drag_runs(&mut self, offers: &mut Offers, release: bool, out: &mut Vec<Cmd>) {
        let Phase::Drag(d) = &mut self.phase else {
            return;
        };
        if !Self::open(d) {
            return;
        }
        Self::end_source(d, offers, out);
        if let Some(own) = d.own.take() {
            offers.destroy(own.offer, out);
        }
        Self::send_status(d, false, XAction::None, out);
        if release {
            out.push(Cmd::ReleaseButtons);
        }
        self.unmap(out);
        self.phase = Phase::Idle;
    }

    /// The bridge's own offer is entered and not dropped.
    pub fn own_entered(&self) -> bool {
        matches!(&self.phase, Phase::Drag(d) if d.own.is_some_and(|o| !o.dropped))
    }

    /// XFixes: `XdndSelection`'s owner is now `owner` (not the bridge's own
    /// window), with `held` the button held on a shown window, if any.
    ///
    /// Every such notify with a held press arms a new drag, whatever the
    /// previous owner was, as mutter starts a new drag at every notify whose
    /// owner is not its own and that has a candidate device
    /// (`meta_xwayland_dnd_handle_xfixes_selection_notify`). A notify of the
    /// same owner during a drag (the X buttons still held for it) is that
    /// drag's own. One after its release is a new drag of the X source's:
    /// toolkits that keep one owner window per application (Qt, Chromium)
    /// take the selection again with the same window. What is left of the
    /// old drag (the Wayland target still reading, the X source's drop not
    /// answered yet) ends then, with nothing more sent to the X source:
    /// `XdndSelection` now holds the new drag's data, so a conversion would
    /// read it and a `DELETE` would delete it, and an `XdndFinished` would
    /// reach the new drag. (Mutter keeps the old source and sends both when
    /// the Wayland target finishes, to the new owner: `dnd->owner` is the
    /// notify's, read by `meta_x11_source_drag_finished`.)
    pub fn owner(
        &mut self,
        offers: &mut Offers,
        owner: Option<XWindow>,
        held: Option<Held>,
        out: &mut Vec<Cmd>,
    ) {
        let ends = match &self.phase {
            Phase::Idle => false,
            Phase::Armed { owner: o, .. }
            | Phase::Probing { owner: o, .. }
            | Phase::Declined { owner: o, .. } => owner != Some(*o),
            Phase::Drag(d) => owner != Some(d.owner) || d.released,
        };
        if ends {
            self.abort(offers, out);
        }
        if matches!(self.phase, Phase::Idle)
            && let (Some(owner), Some(held)) = (owner, held)
            && !held.touch
            && !held.self_drag
        {
            self.phase = Phase::Armed { owner, held };
        }
    }

    /// The pointer left the origin window's geometry (content and header)
    /// with the button still held.
    pub fn left_origin(&mut self, now: Millis, out: &mut Vec<Cmd>) {
        if let Phase::Armed { owner, held } = self.phase {
            self.map(out);
            out.push(Cmd::NudgePointer);
            self.phase = Phase::Probing {
                owner,
                held,
                since: now,
                fetching: None,
            };
        }
    }

    /// `wl_pointer.button` released the last button: whether the release
    /// goes to X now (false: the drag releases the buttons itself).
    pub fn button_released(&mut self, offers: &mut Offers, out: &mut Vec<Cmd>) -> bool {
        match &mut self.phase {
            Phase::Idle => true,
            Phase::Armed { .. } | Phase::Declined { .. } => {
                self.phase = Phase::Idle;
                true
            }
            Phase::Probing { .. } => {
                self.unmap(out);
                self.phase = Phase::Idle;
                true
            }
            // a release the pointer still gets: no drag grab runs (mutter's
            // takes every button event), so start_drag was not taken (a
            // stale serial, a shell grab that took the focus first), and
            // the X source sees the release itself
            Phase::Drag(d) if Self::open(d) => {
                self.no_drag_runs(offers, false, out);
                true
            }
            Phase::Drag(d) => d.released,
        }
    }

    /// `wl_pointer.enter`: no drag grab runs (mutter's sends the pointer no
    /// focus while it does), so an open drag of the bridge's never started
    /// or ended unseen; it ends and the X buttons its leave kept are
    /// released, at the enter as Xwayland releases held buttons.
    ///
    /// Not so an enter that comes before the compositor has read
    /// `start_drag`: it was sent before that, and says nothing about the
    /// drag. Releasing the buttons there ended the X source's drag under
    /// the Wayland one that started a moment later. It counts once
    /// `start_drag` is read ([`Outbound::start_read`]).
    pub fn pointer_entered(&mut self, offers: &mut Offers, out: &mut Vec<Cmd>) {
        if self.start_asked() {
            if let Phase::Drag(d) = &mut self.phase {
                d.entered = true;
            }
            return;
        }
        self.no_drag_runs(offers, true, out);
    }

    /// `start_drag` is on its way: neither an event of the source nor
    /// [`Outbound::start_read`] has come.
    pub fn start_asked(&self) -> bool {
        matches!(&self.phase, Phase::Drag(d) if d.asked && !d.confirmed && Self::open(d))
    }

    /// The compositor has read the `start_drag` of `source` (a
    /// `wl_display.sync` sent right after it came back). A drag it took has
    /// told the source so by now; if it told nothing and the pointer has
    /// entered a window meanwhile, none runs, as at any other enter: true
    /// then.
    pub fn start_read(
        &mut self,
        offers: &mut Offers,
        source: SourceId,
        out: &mut Vec<Cmd>,
    ) -> bool {
        let Some(d) = self.drag().filter(|d| d.source == source) else {
            return false;
        };
        d.asked = false;
        let refused = d.entered && !d.confirmed && Self::open(d);
        if refused {
            self.no_drag_runs(offers, true, out);
        }
        refused
    }

    /// An X client's drag that has not left the window it started in (or
    /// cannot leave X).
    pub fn in_window(&self) -> bool {
        matches!(self.phase, Phase::Armed { .. } | Phase::Declined { .. })
    }

    /// The X source's drag is on its way out of X, or out: the probe is out,
    /// or the compositor was asked for the drag and did not refuse it (one it
    /// took has told the source so by the time it has read `start_drag`).
    pub fn leaves(&self) -> bool {
        match &self.phase {
            Phase::Probing { .. } => true,
            Phase::Drag(d) => Self::open(d) && (d.asked || d.confirmed),
            _ => false,
        }
    }

    /// The compositor runs the bridge's drag: it has said so, and the button
    /// is held.
    pub fn drag_runs(&self) -> bool {
        matches!(&self.phase, Phase::Drag(d) if d.confirmed && Self::open(d))
    }

    /// The owner of `XdndSelection` whose drag goes on: an X client took it
    /// with a button held on a shown window, and the button has not been
    /// let go, whether the drag is still in its window, on its way out, or
    /// a Wayland drag of the bridge's.
    pub fn dragging(&self) -> Option<XWindow> {
        match &self.phase {
            Phase::Idle => None,
            Phase::Armed { owner, .. }
            | Phase::Probing { owner, .. }
            | Phase::Declined { owner, .. } => Some(*owner),
            Phase::Drag(d) => Self::open(d).then_some(d.owner),
        }
    }

    /// `wl_pointer.leave`: whether it may release the X buttons. The leave
    /// a taken `start_drag` causes must not; nor may one that comes while
    /// `start_drag` is still on its way, as there is no telling the two
    /// apart yet (what ends such a drag: [`Outbound::no_drag_runs`]).
    pub fn pointer_left(&mut self, out: &mut Vec<Cmd>) -> bool {
        match &mut self.phase {
            Phase::Drag(d) if !d.released => false,
            Phase::Drag(_) | Phase::Idle => true,
            Phase::Armed { .. } | Phase::Declined { .. } => {
                self.phase = Phase::Idle;
                true
            }
            Phase::Probing { .. } => {
                self.unmap(out);
                self.phase = Phase::Idle;
                true
            }
        }
    }

    fn start(
        &mut self,
        owner: XWindow,
        held: Held,
        names: Vec<String>,
        xs: Option<XSession>,
        out: &mut Vec<Cmd>,
    ) {
        let mimes = source_mimes(&names);
        if mimes.is_empty() {
            self.unmap(out);
            self.phase = Phase::Declined {
                owner,
                origin: held.window,
            };
            return;
        }
        let source = SourceId(self.next_source);
        self.next_source = self.next_source.wrapping_add(1).max(1);
        out.push(Cmd::CreateSource {
            source,
            mimes,
            actions: ALL,
        });
        out.push(Cmd::StartDrag {
            source,
            origin: held.origin,
            serial: held.serial,
        });
        self.phase = Phase::Drag(Box::new(Drag {
            owner,
            origin: held.window,
            source,
            names,
            xs,
            confirmed: false,
            asked: true,
            entered: false,
            own: None,
            parked: None,
            has_target: false,
            action: NONE,
            sends: Vec::new(),
            source_live: true,
            released: false,
            dropped: false,
            on_own: false,
            outcome: None,
            x_dropped: None,
            x_answered: false,
            wait: None,
            owed_until: None,
            cancel_ready: false,
            cancel_over_own: false,
        }));
    }

    /// `XdndEnter` to P from `source`, its types `names` (inline or from
    /// `XdndTypeList`), in `version`.
    pub fn p_enter(
        &mut self,
        source: XWindow,
        version: u8,
        names: Vec<String>,
        out: &mut Vec<Cmd>,
    ) {
        let xs = XSession { source, version };
        match &mut self.phase {
            Phase::Probing { owner, held, .. } if *owner == source => {
                let (owner, held) = (*owner, *held);
                self.start(owner, held, names, Some(xs), out);
            }
            Phase::Drag(d) if d.owner == source => d.xs = Some(xs),
            _ => {}
        }
    }

    /// The fetched types of the probed source (no `XdndEnter` came), the
    /// answer to fetch `fetch`. The answer to an earlier one, asked for by
    /// a probe that ended (its drag released, and the X source's next drag
    /// probed since), is not this drag's.
    pub fn types_fetched(&mut self, fetch: u32, names: Vec<String>, out: &mut Vec<Cmd>) {
        if let Phase::Probing {
            owner,
            held,
            fetching: Some(f),
            ..
        } = self.phase
            && f == fetch
        {
            self.start(owner, held, names, None, out);
        }
    }

    /// What P says to the X source: what the Wayland target says.
    fn status(d: &Drag) -> (bool, XAction) {
        let action = if d.has_target {
            to_x(d.action)
        } else {
            XAction::None
        };
        (action != XAction::None, action)
    }

    fn send_status(d: &Drag, accept: bool, action: XAction, out: &mut Vec<Cmd>) {
        if let Some(xs) = d.xs {
            out.push(Cmd::SendStatus {
                to: xs.source,
                version: xs.version,
                accept,
                action,
            });
        }
    }

    /// Over another client's surface, before the end: P speaks for it.
    fn foreign(d: &Drag) -> bool {
        !d.released && d.outcome.is_none() && d.own.and_then(|o| o.window).is_none()
    }

    /// `XdndPosition` to P from `source`.
    pub fn p_position(&mut self, source: XWindow, now: Millis, out: &mut Vec<Cmd>) {
        match &mut self.phase {
            Phase::Drag(d) if d.xs.is_some_and(|x| x.source == source) => {
                if d.outcome == Some(Outcome::Cancelled) && !d.released {
                    // the cancel over a shown window: the source is on P now
                    Self::send_status(d, false, XAction::None, out);
                    out.push(Cmd::ReleaseButtons);
                    d.released = true;
                    d.wait = None;
                } else if Self::foreign(d) {
                    let (accept, action) = Self::status(d);
                    Self::send_status(d, accept, action, out);
                } else {
                    Self::send_status(d, false, XAction::None, out);
                }
                self.conclude(now, out);
            }
            // no XdndEnter yet: nothing to say
            Phase::Probing { owner, .. } if *owner == source => {}
            Phase::Drag(d) if d.owner == source => {}
            // a source that still talks to P after its drag: P refuses
            _ => out.push(Cmd::SendStatus {
                to: source,
                version: VERSION,
                accept: false,
                action: XAction::None,
            }),
        }
    }

    /// `XdndLeave` to P from `source`.
    pub fn p_leave(&mut self, source: XWindow, now: Millis, out: &mut Vec<Cmd>) {
        if let Phase::Drag(d) = &mut self.phase
            && d.xs.is_some_and(|x| x.source == source)
        {
            d.xs = None;
            if d.released && d.x_dropped.is_none() {
                // it ended without dropping on P: nothing owed
                d.x_answered = true;
            }
            self.conclude(now, out);
        }
    }

    /// `XdndDrop` to P from `source`.
    pub fn p_drop(&mut self, source: XWindow, now: Millis, out: &mut Vec<Cmd>) {
        match &mut self.phase {
            // the drop P is owed an answer for: after the release over
            // another client's surface (over a shown window, that window
            // took the drop), once, before the Wayland target is done or
            // within X_DROP_WAIT after; P is unmapped now (mutter hides its
            // dnd windows at the X source's XdndDrop), and the answer goes
            // when the Wayland target is done
            Phase::Drag(d)
                if d.released
                    && !d.on_own
                    && d.x_dropped.is_none()
                    && !d.x_answered
                    && d.xs.is_some_and(|x| x.source == source) =>
            {
                d.x_dropped = d.xs;
                self.conclude(now, out);
            }
            // a drop P did not ask for: refused at once
            phase => {
                let version = match phase {
                    Phase::Drag(d) => d.xs.filter(|x| x.source == source).map(|x| x.version),
                    _ => None,
                };
                out.push(Cmd::SendFinished {
                    to: source,
                    version: version.unwrap_or(VERSION),
                    accepted: false,
                    action: XAction::None,
                });
            }
        }
    }

    fn live(&mut self, source: SourceId) -> Option<&mut Drag> {
        self.drag().filter(|d| d.source == source && d.source_live)
    }

    /// `wl_data_source.target`.
    pub fn source_target(&mut self, source: SourceId, mime: Option<&str>, out: &mut Vec<Cmd>) {
        if let Some(d) = self.live(source) {
            d.confirmed = true;
            d.has_target = mime.is_some();
            if Self::foreign(d) {
                let (accept, action) = Self::status(d);
                Self::send_status(d, accept, action, out);
            }
        }
    }

    /// `wl_data_source.action`.
    pub fn source_action(&mut self, source: SourceId, action: u32, out: &mut Vec<Cmd>) {
        if let Some(d) = self.live(source) {
            d.confirmed = true;
            d.action = action & ALL;
            if Self::foreign(d) {
                let (accept, action) = Self::status(d);
                Self::send_status(d, accept, action, out);
            }
        }
    }

    /// `wl_data_source.send(mime, fd)`, `send` the caller's key for the fd:
    /// whether a conversion was started (else the fd is closed).
    pub fn source_send(
        &mut self,
        source: SourceId,
        mime: &str,
        send: u64,
        out: &mut Vec<Cmd>,
    ) -> bool {
        let Some(d) = self.live(source) else {
            return false;
        };
        d.sends.push(send);
        out.push(Cmd::Convert {
            target: x_target(&d.names, mime).to_owned(),
            send,
        });
        true
    }

    /// The conversion of the source's `send` is over (its data went into the
    /// fd, or it failed): when it was the last one, what the Wayland target
    /// did is answered to the X source.
    pub fn source_send_done(&mut self, send: u64, now: Millis, out: &mut Vec<Cmd>) {
        let Some(d) = self.drag() else {
            return;
        };
        let Some(pos) = d.sends.iter().position(|s| *s == send) else {
            return;
        };
        d.sends.remove(pos);
        let done = d.sends.is_empty();
        if done {
            self.conclude(now, out);
        }
    }

    /// `wl_data_source.dnd_drop_performed`.
    pub fn source_drop_performed(&mut self, source: SourceId, now: Millis, out: &mut Vec<Cmd>) {
        if let Some(d) = self.live(source) {
            d.confirmed = true;
            d.dropped = true;
            if !d.released {
                out.push(Cmd::ReleaseButtons);
                d.released = true;
            }
            self.conclude(now, out);
        }
    }

    /// `wl_data_source.dnd_finished`.
    pub fn source_finished(
        &mut self,
        offers: &mut Offers,
        source: SourceId,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        let Some(d) = self.live(source) else {
            return;
        };
        d.confirmed = true;
        d.outcome = Some(Outcome::Finished(d.action));
        Self::end_source(d, offers, out);
        if !d.released {
            // a drop the compositor took for the desktop itself
            // (application/x-rootwindow-drop) comes without
            // dnd_drop_performed: the X source drops on P now
            out.push(Cmd::ReleaseButtons);
            d.released = true;
        }
        self.conclude(now, out);
    }

    /// `wl_data_source.cancelled`: the Wayland requests at once, its X
    /// commands at the end of the dispatch ([`Outbound::dispatch_done`]).
    pub fn source_cancelled(
        &mut self,
        offers: &mut Offers,
        source: SourceId,
        _now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        let Some(d) = self.live(source) else {
            return;
        };
        d.outcome = Some(Outcome::Cancelled);
        Self::end_source(d, offers, out);
        let over_own = !d.released && d.own.and_then(|o| o.window).is_some();
        if let Some(own) = d.own.take() {
            offers.destroy(own.offer, out);
        }
        d.cancel_ready = true;
        d.cancel_over_own = over_own;
    }

    /// The end of a dispatch: a cancel's X commands, Escape first when
    /// `escape` came in the same dispatch and the buttons are still held.
    ///
    /// mutter's Escape (drag_grab_key, meta-wayland-data-device.c:665-694)
    /// unsets the DnD selection (the source's `cancelled`), then ends the
    /// grab, whose keyboard enter carries pressed_keys, Escape among them;
    /// both are sent in one go, so they normally arrive in one dispatch. When
    /// they do not (the enter comes in a later dispatch), this dispatch has
    /// `escape` false: the cancel ends the X drag through XDND exactly as
    /// before (the refusing status, the release), the State then applies
    /// the deferred keyboard leave, and the later KEY_ESC enter is a plain
    /// enter: Escape is never pressed after the release.
    pub fn dispatch_done(&mut self, now: Millis, escape: bool, out: &mut Vec<Cmd>) {
        let Some(d) = self.drag() else {
            return;
        };
        if !d.cancel_ready {
            return;
        }
        let over_own = d.cancel_over_own;
        let released = d.released;
        d.cancel_ready = false;
        if escape && !released && self.holds_buttons() {
            // the X source gets the key it would have seen directly on
            // GNOME's Xwayland, before anything releases its buttons
            out.push(Cmd::KeyEscape);
        }
        let Some(d) = self.drag() else {
            return;
        };
        if over_own {
            // the X pointer is on a shown window that may take the drop:
            // over to P first, which refuses the source's next position
            d.wait = Some(now + CANCEL_WAIT);
        } else if !d.released {
            Self::send_status(d, false, XAction::None, out);
            out.push(Cmd::ReleaseButtons);
            d.released = true;
        }
        if over_own {
            self.map(out);
            out.push(Cmd::NudgePointer);
        }
        self.conclude(now, out);
    }

    /// GNOME's drag user action over the modifiers X holds (the user's
    /// physical ones and the bridge's injected ones) and button 2.
    fn user_action(&self) -> u32 {
        user_action_of(self.held | self.injected, self.button2)
    }

    /// Presses (an injected key) or releases one mirrored modifier.
    ///
    /// A key the user still holds is released only when GNOME's action
    /// cannot be explained with it held ([`Outbound::reconcile`]: the fewest
    /// physical releases, which over every state is also among the fewest
    /// changes). So a modifier whose action the offer lacks is not followed
    /// mid-drag (choose_action falls back to the preferred; the bridge's own
    /// source offers copy, move and ask, so over a shown X window none is),
    /// and the user's key stays down in X, as on GNOME's Xwayland, which sees
    /// every key of the drag. The drag-ending enter reconciles what the user
    /// let go meanwhile (`State::release_keys_not_in`).
    fn press(&mut self, which: Modifier, bit: u8, down: bool, out: &mut Vec<Cmd>) {
        if down {
            // the physical key already depresses it: nothing to add
            if self.injected & bit != 0 || self.held & bit != 0 {
                return;
            }
            self.injected |= bit;
        } else {
            let injected = self.injected & bit != 0;
            let physical = self.held & bit != 0;
            if !injected && !physical {
                return;
            }
            // every X key carrying this modifier goes up, physical or
            // injected: mutter swallows the keys of a client drag, so the X
            // target only sees what the bridge sends. The State releases the
            // matching keycodes (its own injected one included)
            self.injected &= !bit;
            self.held &= !bit;
        }
        out.push(Cmd::Modifier { which, down });
    }

    /// The modifiers X holds changed (`mask`: X modifier mask bits, the
    /// bridge's injected keys left out; button 2 separately).
    pub fn held(&mut self, mask: u8, button2: bool, _out: &mut Vec<Cmd>) {
        // the user's X modifiers changed: they matter to the next action
        // GNOME reports, but do not by themselves change its action (mutter
        // swallows the keys of a client drag)
        self.held = mask;
        self.button2 = button2;
    }

    /// The compositor's choice for the bridge's own offer.
    pub fn own_action(&mut self, offers: &Offers, offer: OfferId, action: u32, out: &mut Vec<Cmd>) {
        let Some(d) = self.drag() else {
            return;
        };
        let Some(own) = d.own.as_mut().filter(|o| o.offer == offer && !o.dropped) else {
            return;
        };
        if own.window.is_none() {
            // another client's surface: GNOME's action is the target's
            return;
        }
        own.action = action & ALL;
        self.reconcile(offers, out);
    }

    /// Makes the modifiers X holds explain the compositor's action `A` on the
    /// bridge's own offer over a shown X window. On GNOME's Xwayland X sees
    /// every key of the drag (drag_xgrab_key, meta-xwayland-dnd.c:954) and
    /// mutter's action comes from the same modifiers, so the X target answers
    /// what the X source asks from them; mutter swallows a client drag's keys
    /// (drag_grab_key, meta-wayland-data-device.c:665), so here the bridge
    /// shows X what explains `A`.
    ///
    /// S = P | I: the user's physical modifiers (P, `held`) and the bridge's
    /// injected ones (I); V = the source's actions & the offer's (the last
    /// `set_actions`); pref = the offer's preferred (the last `set_actions`:
    /// COPY or none without RECORD, the frozen status action with it).
    /// U(S) is data_source_update_user_dnd_action's rule (:426) and choose()
    /// is data_offer_choose_action (meta-wayland-data-offer.c:270-297).
    /// Nothing changes while `A` is none or choose(U(S)) == A. Otherwise S
    /// becomes the S' among the subsets of {Shift, Control, Alt} with
    /// choose(U(S')) == A that differs from S in the fewest bits; ties: the
    /// fewest physical bits released, then the most injected bits released,
    /// then the earliest bit left unchanged in the order Shift, Control, Alt
    /// (a tie that remains only arises when the offer has no move). A bit S'
    /// adds is an injected press, never a physical key; the releases go
    /// first. No S' (none can happen with A in V): nothing.
    fn reconcile(&mut self, offers: &Offers, out: &mut Vec<Cmd>) {
        let Some(d) = self.drag() else {
            return;
        };
        let Some(own) = d.own.filter(|o| o.window.is_some() && !o.dropped) else {
            return;
        };
        let a = own.action;
        let Some(o) = offers.get(own.offer) else {
            return;
        };
        let (set, preferred) = o.actions_set();
        let available = o.source_actions & set;
        let physical = self.held & MIRRORED_MASK;
        let injected = self.injected;
        let s = physical | injected;
        let button2 = self.button2;
        let choose = |mods: u8| choose_action(user_action_of(mods, button2), available, preferred);
        if a == NONE || choose(s) == a {
            return;
        }
        let mut best: Option<(Rank, u8)> = None;
        for subset in 0..8u8 {
            let s2 = MIRRORED
                .iter()
                .enumerate()
                .filter(|(i, _)| subset & (1 << i) != 0)
                .fold(0, |m, (_, (_, bit))| m | bit);
            if choose(s2) != a {
                continue;
            }
            let changed = s ^ s2;
            let key = (
                changed.count_ones(),
                (physical & !s2).count_ones(),
                // more injected releases first
                3 - (injected & !s2).count_ones(),
                MIRRORED.map(|(_, bit)| changed & bit != 0),
            );
            if best.is_none_or(|(k, _)| key < k) {
                best = Some((key, s2));
            }
        }
        let Some((_, s2)) = best else {
            return;
        };
        for (which, bit) in MIRRORED {
            if s & bit != 0 && s2 & bit == 0 {
                self.press(which, bit, false, out);
            }
        }
        for (which, bit) in MIRRORED {
            if s & bit == 0 && s2 & bit != 0 {
                self.press(which, bit, true, out);
            }
        }
    }

    /// The drag-ending keyboard enter: the bridge's injected modifiers still
    /// in `keys` (evdev codes) become ordinary held keys, the rest go up.
    /// `injected` carries the evdev code of the X key each injected modifier
    /// was actually pressed on, so a keymap change in between cannot make the
    /// wrong key look held.
    pub fn keyboard_enter(
        &mut self,
        keys: &[u32],
        injected: &[(Modifier, u32)],
        out: &mut Vec<Cmd>,
    ) {
        for (which, bit) in MIRRORED {
            if self.injected & bit == 0 {
                continue;
            }
            let present = injected
                .iter()
                .find(|(w, _)| *w == which)
                .is_some_and(|(_, evdev)| keys.contains(evdev));
            if !present {
                out.push(Cmd::Modifier { which, down: false });
            }
        }
        // the ones still held are ordinary keys now, not the bridge's
        self.injected = 0;
    }

    /// A drag ended without a keyboard enter: every injected modifier goes
    /// up, exactly once.
    pub fn release_injected(&mut self, out: &mut Vec<Cmd>) {
        for (which, bit) in MIRRORED {
            if self.injected & bit != 0 {
                self.injected &= !bit;
                out.push(Cmd::Modifier { which, down: false });
            }
        }
    }

    /// `wl_data_device.enter` `e` with the bridge's own offer; `aware`: the
    /// shown window whose content it is speaks XDND (`XdndAware` 3 or
    /// later).
    pub fn own_enter(&mut self, offers: &mut Offers, e: &Enter, aware: bool, out: &mut Vec<Cmd>) {
        let record = self.record;
        let Some(offer) = e.offer else {
            return;
        };
        let Some(d) = self.drag() else {
            offers.destroy(offer, out);
            return;
        };
        d.confirmed = true;
        if let Some(old) = d.own.take() {
            offers.destroy(old.offer, out);
        }
        if !offers.entered(offer, e.serial) {
            return;
        }
        let window = e.window.filter(|_| e.content && !e.destroyed);
        let root = e.root;
        d.own = Some(Own {
            offer,
            window,
            on: e.window,
            root,
            gone: e.destroyed,
            status: XAction::None,
            base: COPY,
            action: NONE,
            dropped: false,
            deadline: 0,
        });
        match window {
            Some(w) => {
                // without RECORD the X target's answer is not seen: a window
                // that speaks XDND is taken to accept a copy, one that does
                // not takes nothing (as on GNOME's Xwayland, where the X
                // source finds no target there)
                if !record && aware {
                    offers.accept_any(offer, out);
                    let source = offers.get(offer).map_or(NONE, |o| o.source_actions);
                    let preferred = if source & COPY != 0 { COPY } else { NONE };
                    offers.set_actions(offer, source & ALL, preferred, out);
                }
                self.unmap(out);
                out.push(Cmd::RaiseWindow { window: w });
                out.push(Cmd::MovePointer { root });
            }
            None => {
                self.map(out);
                out.push(Cmd::NudgePointer);
            }
        }
    }

    /// `wl_data_device.motion` over one of the bridge's surfaces.
    pub fn own_motion(&mut self, root: (i16, i16), out: &mut Vec<Cmd>) {
        if let Some(d) = self.drag()
            && !d.released
            && let Some(own) = d.own.as_mut().filter(|o| o.window.is_some() && !o.dropped)
        {
            own.root = root;
            out.push(Cmd::MovePointer { root });
        }
    }

    /// `wl_data_device.leave` of the bridge's own offer.
    pub fn own_leave(&mut self, offers: &mut Offers, out: &mut Vec<Cmd>) {
        let Some(d) = self.drag() else {
            return;
        };
        let Some(own) = d.own.filter(|o| !o.dropped) else {
            return;
        };
        d.own = None;
        let park = !d.released && d.outcome.is_none();
        if own.gone && d.source_live {
            // the leave of a surface the bridge destroyed: mutter still
            // points to the offer as the source's current one
            offers.park(own.offer);
            if let Some(old) = d.parked.replace(own.offer) {
                offers.destroy(old, out);
            }
        } else {
            offers.destroy(own.offer, out);
        }
        if park {
            self.map(out);
            out.push(Cmd::NudgePointer);
        }
    }

    /// `wl_data_device.drop` of the bridge's own offer.
    pub fn own_drop(&mut self, offers: &mut Offers, now: Millis, out: &mut Vec<Cmd>) {
        let record = self.record;
        let Some(d) = self.drag() else {
            return;
        };
        let Some(mut own) = d.own.filter(|o| !o.dropped) else {
            return;
        };
        offers.dropped(own.offer);
        own.dropped = true;
        d.dropped = true;
        d.on_own = own.window.is_some();
        if !d.released {
            // the X source drops on the window under the X pointer itself. On
            // another window than the one the button went down on, a motion
            // in place comes first, as on GNOME's Xwayland: mutter ends the
            // implicit grab at the release and enters the surface under the
            // pointer (meta_wayland_pointer_update), and Xwayland makes that
            // enter a motion. It has the modifiers held now, so a key
            // pressed since the last motion decides the drop's action (GTK 4
            // chooses it at motions alone)
            if own.window.is_some_and(|w| w != d.origin) {
                out.push(Cmd::MovePointer { root: own.root });
            }
            out.push(Cmd::ReleaseButtons);
            d.released = true;
        }
        if record && own.window.is_some() {
            own.deadline = now + OWN_FINISH_TIMEOUT;
            d.own = Some(own);
        } else {
            let action = offers.get(own.offer).map_or(NONE, |o| o.action);
            let f = if action == MOVE { MOVE } else { COPY };
            offers.finalize(own.offer, f, out);
            d.own = None;
        }
        self.conclude(now, out);
    }

    /// RECORD: `XdndStatus` from shown window `from` to window `to`.
    pub fn observed_status(
        &mut self,
        offers: &mut Offers,
        from: XWindow,
        to: XWindow,
        accept: bool,
        action: XAction,
        out: &mut Vec<Cmd>,
    ) {
        let record = self.record;
        let u = self.user_action();
        let Some(d) = self.drag() else {
            return;
        };
        let Some(own) = d.own.as_mut() else {
            return;
        };
        if !record || own.dropped || own.window != Some(from) || to != d.owner {
            return;
        }
        own.status = action;
        let offer = own.offer;
        let wl = to_wl(action);
        if accept && wl != NONE {
            offers.accept_any(offer, out);
            let source = offers.get(offer).map_or(NONE, |o| o.source_actions) & ALL;
            // the mirrored target's action is the base (the offer's
            // preferred) only while the user action is none: then it is the
            // target's own choice. Once a modifier is held or mirrored, the
            // target answers that modifier, and the base freezes, or mutter
            // would keep choosing the modifier's action after the user let it
            // go (choose_action falls back to the preferred)
            if u == NONE {
                own.base = if source & wl != 0 { wl } else { NONE };
            }
            let preferred = if source & own.base != 0 {
                own.base
            } else {
                NONE
            };
            offers.set_actions(offer, source, preferred, out);
        } else {
            offers.accept(offer, None, out);
        }
        // no reconcile here: a changed preferred makes mutter choose again
        // at once (data_offer_set_actions :196 -> update_action), and its
        // new `action` is what the modifiers must explain. Checked against
        // the action it chose before, the new preferred would inject a
        // modifier for a moment. With the preferred unchanged nothing
        // changed for the mirror.
    }

    /// RECORD: `XdndFinished` from shown window `from` to window `to`, in
    /// protocol `version` (the lower of the two windows' `XdndAware`).
    #[allow(clippy::too_many_arguments)]
    pub fn observed_finished(
        &mut self,
        offers: &mut Offers,
        from: XWindow,
        to: XWindow,
        accepted: bool,
        action: XAction,
        version: u8,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        let Some(d) = self.drag() else {
            return;
        };
        let Some(own) = d.own.filter(|o| o.dropped && o.window == Some(from)) else {
            return;
        };
        if to != d.owner {
            return;
        }
        d.own = None;
        let succeeded = version < 5 || accepted;
        let performed = if version >= 5 { to_wl(action) } else { NONE };
        let source = offers.get(own.offer).map_or(NONE, |o| o.source_actions);
        match final_action(to_wl(own.status), performed, source).filter(|_| succeeded) {
            Some(f) => {
                offers.finalize(own.offer, f, out);
            }
            None => offers.destroy(own.offer, out),
        }
        self.conclude(now, out);
    }

    /// What is still owed once the X buttons are released, and the end
    /// itself.
    ///
    /// Two things, with a deadline each. The X source's drop on P is owed
    /// what the Wayland target did: it is answered when the Wayland side
    /// has an outcome, however late it came before that (mutter's Wayland
    /// drop is the X source's `XdndDrop`, and `meta_x11_source_drag_finished`
    /// answers it), and up to [`X_DROP_WAIT`] after the outcome; nothing is
    /// owed once the X source left P, or that wait passed with no drop. P
    /// itself is needed only while the X source may still pick it as its
    /// target: it is unmapped at the X source's drop on P, as mutter hides
    /// its dnd windows at the X source's `XdndDrop`
    /// (`meta_xwayland_end_dnd_grab`, called from
    /// `meta_xwayland_dnd_handle_client_message`, ends with
    /// `hide_all_dnd_windows`), at its leave, [`X_DROP_WAIT`] after the
    /// release, or at the release itself when the X source has no XDND
    /// session with P then (mutter's `drag_xgrab_release` ends its grab and
    /// hides them when the drag has no focus). A drop on P that comes after
    /// P is unmapped is delivered to P's window all the same, and answered.
    fn conclude(&mut self, now: Millis, out: &mut Vec<Cmd>) {
        let mapped = self.mapped;
        let Some(d) = self.drag() else {
            return;
        };
        if d.released && !d.x_answered {
            if d.on_own {
                // a shown window took the drop and answers the X source
                // itself
                d.x_answered = true;
            } else if let Some(outcome) = d.outcome {
                if let Some(xs) = d.x_dropped {
                    // the Wayland target's conversions run first: the X
                    // source hears how the drop ended only once they are
                    // all done
                    if d.sends.is_empty() {
                        match outcome {
                            Outcome::Finished(a) => {
                                if a == MOVE {
                                    out.push(Cmd::ConvertDelete);
                                }
                                out.push(Cmd::SendFinished {
                                    to: xs.source,
                                    version: xs.version,
                                    accepted: true,
                                    action: to_x(a),
                                });
                            }
                            Outcome::Cancelled => out.push(Cmd::SendFinished {
                                to: xs.source,
                                version: xs.version,
                                accepted: false,
                                action: XAction::None,
                            }),
                        }
                        d.x_answered = true;
                    }
                } else if d.owed_until.is_none() {
                    d.owed_until = Some(now + X_DROP_WAIT);
                }
            }
        }
        if d.x_answered {
            d.owed_until = None;
        }
        // P has done its part
        let p_done = d.released && (d.x_dropped.is_some() || d.x_answered || d.xs.is_none());
        if d.released {
            if p_done || !mapped {
                d.wait = None;
            } else if d.wait.is_none() {
                d.wait = Some(now + X_DROP_WAIT);
            }
        }
        let idle = !d.source_live && d.released && d.x_answered && d.own.is_none();
        if p_done || idle {
            self.unmap(out);
        }
        if idle {
            self.phase = Phase::Idle;
        }
    }

    /// Timeouts at `now`.
    pub fn tick(&mut self, offers: &mut Offers, now: Millis, out: &mut Vec<Cmd>) {
        match &mut self.phase {
            Phase::Probing {
                owner,
                since,
                fetching,
                ..
            } if fetching.is_none() && now >= *since + PROBE_WAIT => {
                let fetch = self.next_fetch;
                self.next_fetch = fetch.wrapping_add(1).max(1);
                *fetching = Some(fetch);
                out.push(Cmd::FetchTypes {
                    owner: *owner,
                    fetch,
                });
            }
            Phase::Drag(d) => {
                let mut p_over = false;
                if let Some(w) = d.wait
                    && now >= w
                {
                    d.wait = None;
                    if d.outcome == Some(Outcome::Cancelled) && !d.released {
                        out.push(Cmd::ReleaseButtons);
                        d.released = true;
                    } else if d.released {
                        // the X source did not drop on P or leave it in
                        // time: P goes; a drop of its still reaches P's
                        // window and is answered
                        p_over = true;
                    }
                }
                if let Some(w) = d.owed_until
                    && now >= w
                {
                    d.owed_until = None;
                    if d.released && d.x_dropped.is_none() {
                        // the X source did not drop on P: it will not
                        d.x_answered = true;
                    }
                }
                if let Some(own) = d.own.filter(|o| o.dropped && now >= o.deadline) {
                    d.own = None;
                    offers.destroy(own.offer, out);
                }
                if p_over {
                    self.unmap(out);
                }
                self.conclude(now, out);
            }
            _ => {}
        }
    }

    /// The next time [`Outbound::tick`] has something to do.
    pub fn deadline(&self) -> Option<Millis> {
        match &self.phase {
            Phase::Probing {
                since,
                fetching: None,
                ..
            } => Some(since + PROBE_WAIT),
            Phase::Drag(d) => {
                let own = d.own.filter(|o| o.dropped).map(|o| o.deadline);
                d.wait.into_iter().chain(d.owed_until).chain(own).min()
            }
            _ => None,
        }
    }

    /// Ends the drag at once: source destroyed, buttons released, own offer
    /// destroyed, P unmapped. Nothing is owed to an X source that lost its
    /// selection, or took it again for a new drag (see [`Outbound::owner`]).
    pub fn abort(&mut self, offers: &mut Offers, out: &mut Vec<Cmd>) {
        if let Phase::Drag(d) = &mut self.phase {
            Self::end_source(d, offers, out);
            if !d.released {
                d.released = true;
                out.push(Cmd::ReleaseButtons);
            }
            if let Some(own) = d.own.take() {
                offers.destroy(own.offer, out);
            }
        }
        self.unmap(out);
        self.phase = Phase::Idle;
    }

    /// The bridge's window D takes `XdndSelection` for a Wayland drag over a
    /// shown window, so the X source loses it: what is left of its drag (a
    /// drag ends in Wayland before the X source's own end) ends at once, as
    /// mutter cancels an X source's drag when a Wayland drag takes the
    /// selection: the source destroyed, P refusing and the buttons released
    /// if they are still held, a drop on P still waiting for its answer
    /// refused (no conversion can reach the X source's data any more), P
    /// unmapped.
    pub fn yield_selection(&mut self, offers: &mut Offers, out: &mut Vec<Cmd>) {
        if let Phase::Drag(d) = &mut self.phase {
            Self::end_source(d, offers, out);
            if let Some(own) = d.own.take() {
                offers.destroy(own.offer, out);
            }
            if !d.released {
                d.released = true;
                Self::send_status(d, false, XAction::None, out);
                out.push(Cmd::ReleaseButtons);
            }
            if let Some(xs) = d.x_dropped.filter(|_| !d.x_answered) {
                out.push(Cmd::SendFinished {
                    to: xs.source,
                    version: xs.version,
                    accepted: false,
                    action: XAction::None,
                });
            }
        }
        self.unmap(out);
        self.phase = Phase::Idle;
    }

    /// Shown window `window` goes away: called whenever the bridge destroys
    /// the window's surfaces (hiding it at UnmapNotify, DestroyNotify,
    /// ReparentNotify, or removing it), before it does. The origin's: before
    /// the drag starts nothing is started from it; an open drag ends as a
    /// cancel, as mutter ends a drag whose origin goes away
    /// (`destroy_data_device_origin`). A shown window the own offer is on:
    /// its surface's leave comes next, and the offer is kept then (see the
    /// module's last paragraph); one a drop was made on (with RECORD)
    /// answers nothing any more.
    pub fn window_gone(
        &mut self,
        offers: &mut Offers,
        window: XWindow,
        now: Millis,
        out: &mut Vec<Cmd>,
    ) {
        match &mut self.phase {
            Phase::Armed { held, .. } if held.window == window => self.phase = Phase::Idle,
            Phase::Declined { origin, .. } if *origin == window => self.phase = Phase::Idle,
            Phase::Probing { held, .. } if held.window == window => {
                self.unmap(out);
                self.phase = Phase::Idle;
            }
            Phase::Drag(d) => {
                if d.origin == window && Self::open(d) {
                    let source = d.source;
                    self.source_cancelled(offers, source, now, out);
                    // This runs on X events, outside a Wayland dispatch: the
                    // X commands (refusing status, release) must go now, or
                    // the buttons would stay down until the next dispatch
                    // (the poll can sleep up to a second). Only the Wayland
                    // `cancelled` event waits for the dispatch's end.
                    self.dispatch_done(now, false, out);
                    return;
                }
                let Some(own) = d.own.as_mut().filter(|o| o.on == Some(window)) else {
                    return;
                };
                if own.dropped {
                    let offer = own.offer;
                    d.own = None;
                    offers.destroy(offer, out);
                    self.conclude(now, out);
                } else {
                    own.gone = true;
                }
            }
            _ => {}
        }
    }

    /// Nothing is going on.
    pub fn idle(&self) -> bool {
        matches!(self.phase, Phase::Idle) && !self.mapped
    }

    /// An X client's drag is armed: it becomes a Wayland drag if the
    /// pointer leaves its window.
    #[cfg(test)]
    pub fn armed(&self) -> bool {
        matches!(self.phase, Phase::Armed { .. })
    }

    /// The modifiers the bridge pressed in X and has not released.
    #[cfg(test)]
    pub fn injected(&self) -> u8 {
        self.injected
    }
}
