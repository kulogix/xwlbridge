//! `-showwindows` drag and drop between shown X windows and the desktop: the
//! decisions, pure and unit-tested, for what mutter's
//! `meta-xwayland-dnd.c` does for GNOME's own Xwayland, done by the bridge
//! as an ordinary Wayland client of the compositor and an ordinary X client
//! of the engine display:
//!
//! - [`codec`]: the XDND messages and properties (versions 3 to 5);
//! - [`tables`]: XDND actions and types as `wl_data_device_manager` actions
//!   and mime types, both ways, and which names can travel at all;
//! - [`offer`]: every `wl_data_offer`, and the only way requests on one are
//!   made (the protocol's and mutter's rules, checked per request);
//! - [`inbound`]: a Wayland app's drag over a shown X window, the bridge
//!   being the XDND source (its window D);
//! - [`outbound`]: an X app's drag leaving its shown window, the bridge
//!   being the Wayland drag's source and the XDND target (its proxy window
//!   P) that speaks for the Wayland client under the pointer;
//! - [`Dnd`]: both, and which one an event of the bridge's
//!   `wl_data_device` belongs to.
//!
//! Inputs are X facts (XFixes `XdndSelection` owners, XDND ClientMessages to
//! D and P, RECORD-observed ones between engine clients) and Wayland events;
//! the output is [`Cmd`]s, in order. Time is the caller's monotonic
//! milliseconds, so the machines are deterministic and model-checked
//! (`tests.rs`: every order of events within bounds, and long random ones,
//! against a model of mutter 50.1's data device in `model.rs`): no explored
//! sequence of events makes them send a request the compositor answers with
//! a protocol error, which under `-showwindows` would end every shown window
//! at once.
//!
//! What the caller has to keep:
//! - commands in the order given, and the X ones reaching the X server in
//!   that order also across its connections (an `XdndStatus` sent before a
//!   `ReleaseButtons` must be seen by the X source before the release; a
//!   round trip between connections does it);
//! - the model's unit of interleaving: the Wayland requests of one dispatch
//!   flushed together, and X messages handled between dispatches of
//!   Wayland events, not inside one (the reverse loop's poll-dispatch-drain
//!   order does both);
//! - XFixes notifies of `XdndSelection` and the XDND messages to D and P in
//!   the X server's order (read on one connection): a new drag's notify
//!   comes before its XDND, and an old drag's `XdndDrop` before the notify
//!   of the X source's next drag (out of that order, the old drop reaches
//!   the new drag's machine and is refused with `XdndFinished(0)`: the X
//!   source sees its old drop fail, and the new drag goes on);
//! - [`Dnd::window_gone`] whenever the bridge destroys a shown window's
//!   surfaces, before it does, and the pointer's events
//!   ([`Dnd::pointer_left`], [`Dnd::pointer_entered`],
//!   [`Dnd::button_released`]) as they come: they are what shows that a
//!   drag of the bridge's is not running.
//!
//! What the proofs cover (`tests.rs`), within the budgets they list: one
//! Wayland app's drag over the shown windows, or two one after the other
//! (a second drag while the first drop still finishes); one X app's drag
//! out of a shown window, or two one after the other from the same X
//! window (the second one starting in the first one's tail, while the
//! Wayland target reads or the X source's drop waits for its answer); one
//! of each in one world, in either order (a drag's tail while the other
//! starts, `XdndSelection` changing hands); a shell grab taking the pointer
//! while `start_drag` is on its way; shown windows destroyed, with their
//! surfaces, under a drag, the origin among them.

pub mod codec;
pub mod inbound;
pub mod offer;
pub mod outbound;
pub mod tables;

#[cfg(test)]
mod model;
#[cfg(test)]
mod tests;

use codec::XAction;
pub use outbound::Held;
pub use tables::Serve;

/// The caller's monotonic clock, in milliseconds.
pub type Millis = u64;
/// An X window id.
pub type XWindow = u32;
/// An X atom.
pub type Atom = u32;

/// `wl_data_device_manager.dnd_action`: none.
pub const NONE: u32 = 0;
/// `wl_data_device_manager.dnd_action`: copy.
pub const COPY: u32 = 1;
/// `wl_data_device_manager.dnd_action`: move.
pub const MOVE: u32 = 2;
/// `wl_data_device_manager.dnd_action`: ask.
pub const ASK: u32 = 4;
/// Every action.
pub const ALL: u32 = COPY | MOVE | ASK;

/// A `wl_data_offer`, by its protocol id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OfferId(pub u32);

/// One of the bridge's `wl_data_source`s, by a number of the machine's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceId(pub u32);

/// An X drop target for a Wayland drag: the shown window, where its
/// messages go (its valid `XdndProxy`, else itself: [`codec::send_to`]) and
/// the version both speak ([`codec::negotiate`] of the `XdndAware` of the
/// window the messages go to: [`XTarget::read`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct XTarget {
    pub window: XWindow,
    pub dest: XWindow,
    pub version: u8,
}

impl XTarget {
    /// The target shown window `window` is, from its properties: `proxy`
    /// its `XdndProxy` ([`codec::window_prop`]), `proxy_of_proxy` that
    /// window's own `XdndProxy`, and `aware_of(w)` the `XdndAware` version
    /// of window `w` ([`codec::aware`]), asked of the window the messages go
    /// to: the proxy when it is valid (XDND: the proxy "should be checked
    /// for XdndAware and ... receive all the client messages", as GTK's
    /// `xdnd_check_dest` does), else `window`. `None`: not XDND-aware, or
    /// older than version 3.
    pub fn read(
        window: XWindow,
        proxy: Option<XWindow>,
        proxy_of_proxy: Option<XWindow>,
        aware_of: impl FnOnce(XWindow) -> Option<u32>,
    ) -> Option<XTarget> {
        let dest = codec::send_to(window, proxy, proxy_of_proxy);
        let version = codec::negotiate(aware_of(dest))?;
        Some(XTarget {
            window,
            dest,
            version,
        })
    }
}

/// A modifier key the bridge presses in X to mirror GNOME's drag action
/// ([`Cmd::Modifier`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Modifier {
    Shift,
    Control,
    Alt,
}

/// What the machines ask for, in order.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Cmd {
    // wl_data_offer
    /// `accept(serial, mime)`.
    Accept {
        offer: OfferId,
        serial: u32,
        mime: Option<String>,
    },
    /// `set_actions(actions, preferred)`.
    SetActions {
        offer: OfferId,
        actions: u32,
        preferred: u32,
    },
    /// `receive(mime, fd)`, with a new pipe whose read end answers
    /// conversion `request`.
    Receive {
        offer: OfferId,
        mime: String,
        request: u64,
    },
    /// `finish()`.
    Finish { offer: OfferId },
    /// `destroy()`.
    DestroyOffer { offer: OfferId },

    // wl_data_source
    /// `create_data_source`, an `offer` per type, then `set_actions`, once
    /// and in that order (a source's actions are set once, before
    /// `start_drag`).
    CreateSource {
        source: SourceId,
        mimes: Vec<String>,
        actions: u32,
    },
    /// `wl_data_device.start_drag(source, origin, icon, serial)`, the icon a
    /// surface of the caller's, then a `wl_display.sync` whose answer goes to
    /// [`Dnd::start_read`].
    StartDrag {
        source: SourceId,
        origin: u32,
        serial: u32,
    },
    /// `destroy()`.
    DestroySource { source: SourceId },

    // XDND with the bridge as the source, from its window D
    /// D takes `XdndSelection` (mutter takes it with `CurrentTime`; a
    /// TIMESTAMP conversion answers the time it was taken at). It is never
    /// given up, as mutter never gives its own up: an X client takes it
    /// (XFixes tells [`Dnd::selection_owner`]), and a disown could only clear
    /// the ownership of a client that took it since.
    OwnSelection,
    /// `XdndEnter` (D's `XdndTypeList` first when there are more than three
    /// types).
    SendEnter { to: XTarget, types: Vec<String> },
    /// `XdndPosition`.
    SendPosition {
        to: XTarget,
        root: (i16, i16),
        time: u32,
        action: XAction,
    },
    /// `XdndLeave`.
    SendLeave { to: XTarget },
    /// `XdndDrop`.
    SendDrop { to: XTarget, time: u32 },

    // XDND with the bridge as the target, its proxy window P
    /// P mapped and raised over the whole X screen.
    MapProxy,
    /// P unmapped.
    UnmapProxy,
    /// `XdndStatus` from P to the X source `to`, with the "send positions"
    /// bit and an empty rectangle (positions on every motion), as mutter's
    /// `xdnd_send_status`.
    SendStatus {
        to: XWindow,
        version: u8,
        accept: bool,
        action: XAction,
    },
    /// `XdndFinished` from P to the X source `to`.
    SendFinished {
        to: XWindow,
        version: u8,
        accepted: bool,
        action: XAction,
    },
    /// Read the X source `owner`'s types: its `XdndTypeList`, else a TARGETS
    /// conversion of `XdndSelection`; the answer goes to
    /// [`Dnd::types_fetched`] with `fetch`.
    FetchTypes { owner: XWindow, fetch: u32 },
    /// Convert `XdndSelection` to X target `target` (with the time it was
    /// taken at) into the fd of the source's `send`.
    Convert { target: String, send: u64 },
    /// Convert `XdndSelection` to `DELETE` (the end of a move).
    ConvertDelete,

    // the X pointer and stacking
    /// Raise `window` in X (with the pointer path's stack bookkeeping).
    RaiseWindow { window: XWindow },
    /// XTest motion to `root`.
    MovePointer { root: (i16, i16) },
    /// XTest motion by one pixel and back, so the X source picks the window
    /// under the pointer again.
    NudgePointer,
    /// XTest press or release of `which`, so an X target sees the modifiers
    /// GNOME's drag action comes from (`meta_x11_source_set_user_action`).
    Modifier { which: Modifier, down: bool },
    /// XTest press of Escape, so the X source cancels its own drag as on
    /// GNOME's Xwayland (`Cmd::ReleaseButtons` still follows).
    KeyEscape,
    /// XTest release of the held buttons.
    ReleaseButtons,
}

/// An `enter` of the bridge's `wl_data_device`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Enter {
    pub serial: u32,
    pub offer: Option<OfferId>,
    /// The shown window whose surface it is (its content, header or
    /// shadow); `None` for a surface that is no shown window's.
    pub window: Option<XWindow>,
    /// The surface is that window's content (a drop target), not its header
    /// or shadow.
    pub content: bool,
    /// The bridge destroyed that surface already ([`Dnd::window_gone`]
    /// came, and the compositor's enter crossed the destroy request): no
    /// drop target, and the leave that follows is the destruction's.
    pub destroyed: bool,
    /// The pointer in root coordinates (`to_desk` and `root_position`).
    pub root: (i16, i16),
    /// The compositor's time of the last pointer event, ms.
    pub time: u32,
}

/// Every drag of the bridge's: the offers it holds, the Wayland -> X ones
/// and the X -> Wayland one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Dnd {
    /// D: the window that owns `XdndSelection` for Wayland drags.
    d: XWindow,
    offers: offer::Offers,
    inbound: inbound::Inbound,
    outbound: outbound::Outbound,
}

impl Dnd {
    /// `d` is the bridge's XDND source window; `record`: RECORD shows XDND
    /// between engine clients.
    pub fn new(d: XWindow, record: bool) -> Dnd {
        Dnd {
            d,
            offers: offer::Offers::default(),
            inbound: inbound::Inbound::default(),
            outbound: outbound::Outbound::new(record),
        }
    }

    /// `wl_data_device.data_offer`.
    pub fn data_offer(&mut self, offer: OfferId) {
        self.offers.introduce(offer);
    }

    /// `wl_data_offer.offer`.
    pub fn offer_mime(&mut self, offer: OfferId, mime: String) {
        self.offers.mime(offer, mime);
    }

    /// `wl_data_offer.source_actions`.
    pub fn offer_source_actions(&mut self, offer: OfferId, actions: u32) {
        self.offers.source_actions(offer, actions);
    }

    /// `wl_data_offer.action`: a changed choice of the compositor's (the
    /// user's modifiers) is sent to the X target at once. The bridge's own
    /// offer over a shown X window is mirrored into X instead (the target
    /// answers the X source itself).
    pub fn offer_action(&mut self, offer: OfferId, action: u32, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.offers.action(offer, action);
        if self.outbound.routes_own() {
            self.outbound
                .own_action(&self.offers, offer, action, &mut out);
        } else {
            self.inbound
                .action_changed(&self.offers, offer, now, &mut out);
        }
        out
    }

    /// `wl_data_device.enter`. `target_of` finds a shown window's XDND
    /// target ([`XTarget::read`]), `None` for a window that does not speak
    /// XDND.
    pub fn enter(
        &mut self,
        e: Enter,
        now: Millis,
        target_of: impl FnOnce(XWindow) -> Option<XTarget>,
    ) -> Vec<Cmd> {
        let mut out = Vec::new();
        // the compositor let go of its previous offer before it made this
        // one (meta_wayland_drag_grab_set_focus): offers kept for its sake go
        self.offers.release_parked(&mut out);
        self.offers.destroy_new(e.offer, &mut out);
        let content = e.window.filter(|_| e.content && !e.destroyed);
        if self.outbound.routes_own() {
            let aware = content.and_then(target_of).is_some();
            self.outbound
                .own_enter(&mut self.offers, &e, aware, &mut out);
            return out;
        }
        // another drag's enter: one of the bridge's does not run (one drag
        // at a time, and an enter of the own offer comes after the source's
        // target event, which routes_own needs)
        self.outbound.no_drag_runs(&mut self.offers, true, &mut out);
        if e.offer.is_none() {
            self.inbound.leave(&mut self.offers, &mut out);
            return out;
        }
        let to = content.and_then(target_of);
        let mut cmds = Vec::new();
        self.inbound.enter(&mut self.offers, &e, to, now, &mut cmds);
        if cmds.contains(&Cmd::OwnSelection) {
            // D takes XdndSelection from the X source of a drag that has
            // ended on the Wayland side: what is left of that drag ends first
            self.outbound.yield_selection(&mut self.offers, &mut out);
        }
        out.extend(cmds);
        out
    }

    /// `wl_data_device.motion`, at root position `root`.
    pub fn motion(&mut self, root: (i16, i16), time: u32, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        if self.outbound.own_entered() {
            self.outbound.own_motion(root, &mut out);
        } else {
            self.inbound.motion(&self.offers, root, time, now, &mut out);
        }
        out
    }

    /// `wl_data_device.leave`.
    pub fn leave(&mut self) -> Vec<Cmd> {
        let mut out = Vec::new();
        if self.outbound.own_entered() {
            self.outbound.own_leave(&mut self.offers, &mut out);
        } else {
            self.inbound.leave(&mut self.offers, &mut out);
        }
        out
    }

    /// `wl_data_device.drop`, `x_time` the engine's X server time now.
    pub fn drop(&mut self, x_time: u32, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        if self.outbound.own_entered() {
            self.outbound.own_drop(&mut self.offers, now, &mut out);
        } else {
            self.inbound.drop(&mut self.offers, x_time, now, &mut out);
        }
        out
    }

    /// `wl_data_device.selection`: the offer is destroyed at once (the
    /// clipboard is the relay's).
    pub fn selection(&mut self, offer: Option<OfferId>) -> Vec<Cmd> {
        let mut out = Vec::new();
        if let Some(o) = offer {
            self.offers.destroy(o, &mut out);
        }
        self.offers.destroy_new(None, &mut out);
        out
    }

    /// `XdndStatus` to D.
    pub fn status(
        &mut self,
        from: XWindow,
        accept: bool,
        action: XAction,
        now: Millis,
    ) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.inbound
            .status(&mut self.offers, from, accept, action, now, &mut out);
        out
    }

    /// `XdndFinished` to D.
    pub fn finished(&mut self, from: XWindow, accepted: bool, action: XAction) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.inbound
            .finished(&mut self.offers, from, accepted, action, &mut out);
        out
    }

    /// A SelectionRequest on D's `XdndSelection`.
    pub fn request(&mut self, time: u32, name: &str, request: u64) -> (Serve, Vec<Cmd>) {
        let mut out = Vec::new();
        let s = self
            .inbound
            .request(&mut self.offers, time, name, request, &mut out);
        (s, out)
    }

    /// A conversion (`Cmd::Receive`) of `offer` ended.
    pub fn transfer_done(&mut self, offer: OfferId, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.inbound
            .transfer_done(&mut self.offers, offer, now, &mut out);
        out
    }

    /// Shown window `window` goes away: called whenever the bridge destroys
    /// the window's surfaces (hiding it at UnmapNotify, DestroyNotify,
    /// ReparentNotify, or removing it), before it does (the compositor's
    /// leave of a surface under a drag that follows must not destroy the
    /// offer: see [`offer`]'s `destroy` rule; a caller that calls it only at
    /// DestroyNotify reopens a gnome-shell use after free).
    pub fn window_gone(&mut self, window: XWindow, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.inbound.target_gone(&mut self.offers, window, &mut out);
        self.outbound
            .window_gone(&mut self.offers, window, now, &mut out);
        out
    }

    /// XFixes: `XdndSelection`'s owner is `owner`, with `held` the button
    /// held on a shown window, if one is.
    pub fn selection_owner(&mut self, owner: Option<XWindow>, held: Option<Held>) -> Vec<Cmd> {
        let mut out = Vec::new();
        if owner != Some(self.d) {
            self.inbound.lost_selection(&mut self.offers, &mut out);
            self.outbound.owner(&mut self.offers, owner, held, &mut out);
        }
        out
    }

    /// D owns `XdndSelection`, as the machine was told.
    pub fn owns_selection(&self) -> bool {
        self.inbound.owns_selection()
    }

    /// The pointer left the window its button went down on.
    pub fn left_origin(&mut self, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.left_origin(now, &mut out);
        out
    }

    /// `wl_pointer.button` released the last button: whether to send the
    /// release to X now (after the commands).
    pub fn button_released(&mut self) -> (bool, Vec<Cmd>) {
        let mut out = Vec::new();
        let forward = self.outbound.button_released(&mut self.offers, &mut out);
        (forward, out)
    }

    /// `wl_pointer.enter`.
    pub fn pointer_entered(&mut self) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.pointer_entered(&mut self.offers, &mut out);
        out
    }

    /// The compositor has read the `start_drag` of `source`: whether an enter
    /// that came before it now counts ([`outbound::Outbound::start_read`]).
    pub fn start_read(&mut self, source: SourceId) -> (bool, Vec<Cmd>) {
        let mut out = Vec::new();
        let refused = self.outbound.start_read(&mut self.offers, source, &mut out);
        (refused, out)
    }

    /// See [`outbound::Outbound::start_asked`].
    pub fn start_asked(&self) -> bool {
        self.outbound.start_asked()
    }

    /// See [`outbound::Outbound::in_window`].
    pub fn in_window(&self) -> bool {
        self.outbound.in_window()
    }

    /// See [`outbound::Outbound::leaves`].
    pub fn leaves(&self) -> bool {
        self.outbound.leaves()
    }

    /// See [`outbound::Outbound::drag_runs`].
    pub fn drag_runs(&self) -> bool {
        self.outbound.drag_runs()
    }

    /// See [`outbound::Outbound::dragging`].
    pub fn dragging(&self) -> Option<XWindow> {
        self.outbound.dragging()
    }

    /// `wl_pointer.leave`: whether it may release the X buttons.
    pub fn pointer_left(&mut self) -> (bool, Vec<Cmd>) {
        let mut out = Vec::new();
        let release = self.outbound.pointer_left(&mut out);
        (release, out)
    }

    /// `XdndEnter` to P, with its types' names.
    pub fn p_enter(&mut self, source: XWindow, version: u8, names: Vec<String>) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.p_enter(source, version, names, &mut out);
        out
    }

    /// `XdndPosition` to P.
    pub fn p_position(&mut self, source: XWindow, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.p_position(source, now, &mut out);
        out
    }

    /// `XdndLeave` to P.
    pub fn p_leave(&mut self, source: XWindow, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.p_leave(source, now, &mut out);
        out
    }

    /// `XdndDrop` to P.
    pub fn p_drop(&mut self, source: XWindow, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.p_drop(source, now, &mut out);
        out
    }

    /// The answer to `Cmd::FetchTypes` number `fetch`.
    pub fn types_fetched(&mut self, fetch: u32, names: Vec<String>) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.types_fetched(fetch, names, &mut out);
        out
    }

    /// `wl_data_source.target`.
    pub fn source_target(&mut self, source: SourceId, mime: Option<&str>) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.source_target(source, mime, &mut out);
        out
    }

    /// `wl_data_source.action`.
    pub fn source_action(&mut self, source: SourceId, action: u32) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.source_action(source, action, &mut out);
        out
    }

    /// `wl_data_source.send`: whether a conversion started (else close the
    /// fd).
    pub fn source_send(&mut self, source: SourceId, mime: &str, send: u64) -> (bool, Vec<Cmd>) {
        let mut out = Vec::new();
        let started = self.outbound.source_send(source, mime, send, &mut out);
        (started, out)
    }

    /// The conversion of the source's `send` ended (the outbound counterpart
    /// of [`Dnd::transfer_done`]).
    pub fn source_send_done(&mut self, send: u64, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.source_send_done(send, now, &mut out);
        out
    }

    /// `wl_data_source.dnd_drop_performed`.
    pub fn source_drop_performed(&mut self, source: SourceId, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.source_drop_performed(source, now, &mut out);
        out
    }

    /// `wl_data_source.dnd_finished`.
    pub fn source_finished(&mut self, source: SourceId, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound
            .source_finished(&mut self.offers, source, now, &mut out);
        out
    }

    /// `wl_data_source.cancelled`.
    pub fn source_cancelled(&mut self, source: SourceId, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound
            .source_cancelled(&mut self.offers, source, now, &mut out);
        out
    }

    /// RECORD: an `XdndStatus` from `from` to `to` between engine clients.
    pub fn observed_status(
        &mut self,
        from: XWindow,
        to: XWindow,
        accept: bool,
        action: XAction,
    ) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound
            .observed_status(&mut self.offers, from, to, accept, action, &mut out);
        out
    }

    /// RECORD: an `XdndFinished` from `from` to `to` between engine clients,
    /// in protocol `version`.
    pub fn observed_finished(
        &mut self,
        from: XWindow,
        to: XWindow,
        accepted: bool,
        action: XAction,
        version: u8,
        now: Millis,
    ) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.observed_finished(
            &mut self.offers,
            from,
            to,
            accepted,
            action,
            version,
            now,
            &mut out,
        );
        out
    }

    /// Timeouts at `now`.
    pub fn tick(&mut self, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.inbound.tick(&mut self.offers, now, &mut out);
        self.outbound.tick(&mut self.offers, now, &mut out);
        out
    }

    /// When [`Dnd::tick`] has something to do next.
    pub fn deadline(&self) -> Option<Millis> {
        self.inbound
            .deadline()
            .into_iter()
            .chain(self.outbound.deadline())
            .min()
    }

    /// Ends every drag (the agent goes away): the X side as
    /// [`inbound::Inbound::reset`] and [`outbound::Outbound::abort`] end it,
    /// every offer the compositor no longer reads destroyed. An offer it may
    /// still read is kept until its event comes (the leave or drop of the
    /// drag under the pointer, the next enter for one kept already): the
    /// machine is idle then. When the Wayland connection itself goes away
    /// the machine is simply dropped.
    pub fn reset(&mut self) -> Vec<Cmd> {
        let mut out = Vec::new();
        let keep = self.inbound.reset(&mut self.offers, &mut out);
        self.outbound.abort(&mut self.offers, &mut out);
        self.offers.destroy_settled(keep, &mut out);
        out
    }

    /// The offers kept for the compositor's sake ([`offer::Offers::park`]).
    #[cfg(test)]
    pub fn parked_offers(&self) -> Vec<OfferId> {
        self.offers.parked()
    }

    /// See [`outbound::Outbound::armed`].
    #[cfg(test)]
    pub fn armed(&self) -> bool {
        self.outbound.armed()
    }

    /// [`outbound::Outbound::deadline`]: the X drag's alone.
    #[cfg(test)]
    pub fn outbound_deadline(&self) -> Option<Millis> {
        self.outbound.deadline()
    }

    /// See [`outbound::Outbound::injected`].
    #[cfg(test)]
    pub fn injected(&self) -> u8 {
        self.outbound.injected()
    }

    /// See [`outbound::Outbound::holds_buttons`].
    pub fn holds_buttons(&self) -> bool {
        self.outbound.holds_buttons()
    }

    /// The modifiers the reverse keyboard holds in X (X modifier mask bits)
    /// and whether button 2 is held: the user action GNOME's drag would have
    /// ([`outbound::Outbound::held`]).
    pub fn held(&mut self, mask: u8, button2: bool) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.held(mask, button2, &mut out);
        out
    }

    /// The drag-ending `wl_keyboard.enter`, with its evdev keycodes:
    /// `injected` carries the evdev code of the X key each injected modifier
    /// was pressed on. The ones still held become ordinary keys, the rest go
    /// up ([`outbound::Outbound::keyboard_enter`]).
    pub fn keyboard_enter(&mut self, keys: &[u32], injected: &[(Modifier, u32)]) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.keyboard_enter(keys, injected, &mut out);
        out
    }

    /// A drag ended without a `wl_keyboard.enter`: every injected modifier
    /// goes up, exactly once ([`outbound::Outbound::release_injected`]).
    pub fn release_injected(&mut self) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.release_injected(&mut out);
        out
    }

    /// The end of a dispatch: the X commands of a cancel deferred by
    /// [`Dnd::source_cancelled`], with Escape first when `escape` (a keyboard
    /// enter on a shown window carrying KEY_ESC came in the same dispatch).
    pub fn dispatch_done(&mut self, now: Millis, escape: bool) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.dispatch_done(now, escape, &mut out);
        out
    }

    /// See [`outbound::Outbound::leave_keeps_buttons`].
    pub fn leave_keeps_buttons(&self) -> bool {
        self.outbound.leave_keeps_buttons()
    }

    /// See [`outbound::Outbound::parks_pointer`].
    pub fn parks_pointer(&self) -> bool {
        self.outbound.parks_pointer()
    }

    /// Nothing is held: no offer (but one kept for the compositor's sake),
    /// no drag either way.
    pub fn idle(&self) -> bool {
        self.offers.is_empty() && !self.inbound.busy() && self.outbound.idle()
    }
}
