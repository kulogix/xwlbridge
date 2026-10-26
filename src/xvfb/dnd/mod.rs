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
//!   order does both).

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
/// the version both speak ([`codec::negotiate`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct XTarget {
    pub window: XWindow,
    pub dest: XWindow,
    pub version: u8,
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
    /// `wl_data_device.start_drag(source, origin, no icon, serial)`.
    StartDrag {
        source: SourceId,
        origin: u32,
        serial: u32,
    },
    /// `destroy()`.
    DestroySource { source: SourceId },

    // XDND with the bridge as the source, from its window D
    /// D takes `XdndSelection`.
    OwnSelection,
    /// D gives `XdndSelection` up.
    DisownSelection,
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
    /// [`Dnd::types_fetched`].
    FetchTypes { owner: XWindow },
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
    /// XTest release of the held buttons.
    ReleaseButtons,
}

/// An `enter` of the bridge's `wl_data_device`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Enter {
    pub serial: u32,
    pub offer: Option<OfferId>,
    /// The shown window whose content surface it is; `None` for a header,
    /// a shadow, or a surface that is no shown window's.
    pub window: Option<XWindow>,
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

    /// `wl_data_offer.action`.
    pub fn offer_action(&mut self, offer: OfferId, action: u32) {
        self.offers.action(offer, action);
    }

    /// `wl_data_device.enter`. `target_of` finds a shown window's XDND
    /// target (its `XdndAware` and `XdndProxy`), `None` for a window that
    /// does not speak XDND.
    pub fn enter(
        &mut self,
        e: Enter,
        now: Millis,
        target_of: impl FnOnce(XWindow) -> Option<XTarget>,
    ) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.offers.destroy_new(e.offer, &mut out);
        if self.outbound.routes_own() {
            if let Some(offer) = e.offer {
                let aware = e.window.and_then(target_of).is_some();
                self.outbound.own_enter(
                    &mut self.offers,
                    offer,
                    e.serial,
                    e.window,
                    aware,
                    e.root,
                    &mut out,
                );
            }
        } else if let Some(offer) = e.offer {
            let to = e.window.and_then(target_of);
            self.inbound.enter(
                &mut self.offers,
                offer,
                e.serial,
                to,
                e.root,
                e.time,
                now,
                &mut out,
            );
        } else {
            self.inbound.leave(&mut self.offers, &mut out);
        }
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
    pub fn transfer_done(&mut self, offer: OfferId, now: Millis) {
        self.inbound.transfer_done(offer, now);
    }

    /// X window `window` was destroyed.
    pub fn window_gone(&mut self, window: XWindow) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.inbound.target_gone(&mut self.offers, window, &mut out);
        out
    }

    /// XFixes: `XdndSelection`'s owner is `owner`, with `held` the button
    /// held on a shown window, if one is.
    pub fn selection_owner(&mut self, owner: Option<XWindow>, held: Option<Held>) -> Vec<Cmd> {
        let mut out = Vec::new();
        if owner != Some(self.d) {
            self.outbound.owner(&mut self.offers, owner, held, &mut out);
        }
        out
    }

    /// The pointer left the window its button went down on.
    pub fn left_origin(&mut self, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.left_origin(now, &mut out);
        out
    }

    /// `wl_pointer.button` released the last button: whether to send the
    /// release to X now.
    pub fn button_released(&mut self) -> (bool, Vec<Cmd>) {
        let mut out = Vec::new();
        let forward = self.outbound.button_released(&mut out);
        (forward, out)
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

    /// The answer to `Cmd::FetchTypes`.
    pub fn types_fetched(&mut self, names: Vec<String>) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.types_fetched(names, &mut out);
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

    /// `wl_data_source.dnd_drop_performed`.
    pub fn source_drop_performed(&mut self, source: SourceId) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.source_drop_performed(source, &mut out);
        out
    }

    /// `wl_data_source.dnd_finished`.
    pub fn source_finished(&mut self, source: SourceId, now: Millis) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.outbound.source_finished(source, now, &mut out);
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

    /// Ends everything (the connection or the agent goes away).
    pub fn reset(&mut self) -> Vec<Cmd> {
        let mut out = Vec::new();
        self.inbound.reset(&mut self.offers, &mut out);
        self.outbound.abort(&mut self.offers, &mut out);
        self.offers.destroy_all(&mut out);
        out
    }

    /// See [`outbound::Outbound::holds_buttons`].
    pub fn holds_buttons(&self) -> bool {
        self.outbound.holds_buttons()
    }

    /// See [`outbound::Outbound::parks_pointer`].
    pub fn parks_pointer(&self) -> bool {
        self.outbound.parks_pointer()
    }

    /// Nothing is held: no offer, no drag either way.
    pub fn idle(&self) -> bool {
        self.offers.is_empty() && !self.inbound.busy() && self.outbound.idle()
    }
}
