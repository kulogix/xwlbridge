//! A model of the compositor's data-device side, as mutter 50.1 implements
//! it (`meta-wayland-data-device.c`, `meta-wayland-data-offer.c`,
//! `meta-wayland-data-source.c`, `meta-selection-source-wayland.c`), made
//! stricter where wayland.xml forbids more than mutter checks, and of the X
//! peers (an X drop target of a Wayland drag, the X source of an X drag),
//! for the exhaustive exploration in `tests.rs`.
//!
//! The bridge's requests reach the model through a queue, and the model's
//! events reach the bridge through another, so every interleaving of a
//! request made before an event with that event is explored: a request is
//! checked against the model's state when the model processes it, not when
//! the bridge makes it. A request mutter would answer with a protocol error,
//! or one wayland.xml forbids, fails the exploration with the path to it.
//!
//! The unit of interleaving is a flush: the requests one dispatch of the
//! bridge's made (wayland-client sends them in one write, and mutter
//! processes all it reads of a client's before it handles input again), and
//! the events one reaction of the compositor's made (it flushes per main
//! loop iteration, and the bridge dispatches what it read before it handles
//! an X message). Between flushes, anything: the user's input, the X peers'
//! messages, the bridge's timeouts.
//!
//! Beyond the protocol errors, the model fails on what crashes mutter 50.1:
//! destroying an offer that is still the current offer of a running drag
//! (`destroy_data_offer` leaves `source->offer` pointing to it, and the
//! next modifier change reads it). On the X side it fails on what an X app
//! would get wrong; among others, once the X app's next drag took
//! `XdndSelection`, anything of its previous drag (a conversion, a
//! `DELETE`, an XDND message) reaching it, the bridge's proxy window left
//! mapped over the X screen after the release with nothing to end it, and
//! the X source's drop on that window, after a drop on another client,
//! answered with anything but what that client did (a `DELETE` and
//! `XdndFinished(1)` for a move it finished, `XdndFinished(0)` for one it
//! gave up), when the drop came before the client was done or within
//! [`X_DROP_WAIT`] after.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};

use super::codec::XAction;
use super::outbound::X_DROP_WAIT;
use super::tables::{source_mimes, to_x};
use super::{
    ALL, ASK, COPY, Cmd, Dnd, Enter, Held, MOVE, Millis, NONE, OfferId, SourceId, XTarget, XWindow,
};

/// Shown window 1, `XdndAware` 5.
pub const W1: XWindow = 0x100;
/// Shown window 2, `XdndAware` 4, with an `XdndProxy`.
pub const W2: XWindow = 0x200;
pub const W2_PROXY: XWindow = 0x201;
/// The bridge's XDND source window.
pub const D: XWindow = 0x900;
/// The X source of an X drag.
pub const XS: XWindow = 0x500;
/// The origin window's surface, and the press' serial.
pub const ORIGIN: u32 = 10;
pub const SERIAL: u32 = 77;

/// What is under the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Surf {
    /// A shown window's content surface.
    Content(XWindow),
    /// A shown window's header surface.
    Header(XWindow),
    /// Another client's surface.
    Foreign,
    /// No surface.
    Nothing,
}

impl Surf {
    fn ours(self) -> bool {
        matches!(self, Surf::Content(_) | Surf::Header(_))
    }
}

/// An event from the compositor to the bridge.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ev {
    DataOffer(u32),
    Mime(u32, String),
    SourceActions(u32, u32),
    Action(u32, u32),
    Enter {
        serial: u32,
        offer: u32,
        surf: Surf,
    },
    Motion,
    Leave,
    Drop,
    Selection(u32),
    Target(SourceId, Option<String>),
    SAction(SourceId, u32),
    Send(SourceId, String),
    /// `dnd_drop_performed`, and whether the drop was on another client's
    /// surface (for the model's checks only).
    DropPerformed(SourceId, bool),
    /// `dnd_finished`, and the source's action then, the last one the
    /// bridge was told (for the model's checks only).
    Finished(SourceId, u32),
    Cancelled(SourceId),
    /// A `wl_keyboard.enter` at the end of a drag grab, with the evdev keys
    /// the seat holds then (Escape is among them for a cancelling drag).
    KeyboardEnter(Vec<u32>),
    PointerLeave,
    /// `wl_pointer.enter` on one of the bridge's surfaces.
    PointerEnter(Surf),
    /// `wl_pointer.button` pressed, with its serial (the bridge presses the
    /// X button).
    ButtonPress(u32),
    ButtonRelease,
    /// The `wl_display.sync` sent with a `start_drag` came back: the
    /// compositor has read it.
    StartRead(SourceId),
}

/// A drag's data source in the compositor (`MetaWaylandDataSource`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Src {
    /// The bridge's source, or a foreign client's (`None`).
    ours: Option<SourceId>,
    mimes: Vec<String>,
    actions: u32,
    user: u32,
    current: u32,
    has_target: bool,
    in_ask: bool,
    drop_performed: bool,
    current_offer: Option<u32>,
    /// Its resource is alive (the bridge did not destroy it).
    alive: bool,
    /// start_drag took it (its seat is set: set_actions is refused after).
    started: bool,
}

/// A `wl_data_offer` (`MetaWaylandDataOffer`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct COffer {
    /// Its source (a weak pointer: `None` once the source is gone).
    src: Option<usize>,
    mimes: Vec<String>,
    dnd: bool,
    /// The bridge's (else the foreign client's).
    ours: bool,
    dnd_actions: u32,
    preferred: u32,
    accepted: bool,
    action_sent: bool,
    finished: bool,
    dropped: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Grab {
    src: usize,
    focus: Surf,
    focus_offer: Option<u32>,
}

/// The compositor.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Comp {
    srcs: Vec<Src>,
    offers: BTreeMap<u32, COffer>,
    next_offer: u32,
    next_serial: u32,
    /// `data_device.dnd_data_source`.
    dnd_source: Option<usize>,
    /// The DND selection's source.
    dnd_selection: Option<usize>,
    grab: Option<Grab>,
    pub under: Surf,
    /// The bridge's surface that has the `wl_pointer` focus, if one has: the
    /// origin while the button is held (the implicit grab), none during a
    /// drag (mutter's drag grab gives the pointer no focus) or a shell grab.
    pub pfocus: Option<Surf>,
    /// A shell grab (the lock screen, the overview) holds the pointer.
    pub modal: bool,
    /// The shown windows destroyed (their surfaces with them).
    gone: Vec<XWindow>,
    /// The user's presses on W1 (each a drag of the X app's, at most the
    /// budget's `x_drags`), and the serial of the last one.
    presses: u8,
    press_serial: u32,
    /// The user holds the button (on the origin, before a drag).
    pub button: bool,
    /// The modifiers' user action.
    pub modifier: u32,
    /// The bridge's sources: index into `srcs`, destroyed, start asked.
    ours: BTreeMap<SourceId, (usize, bool, bool)>,
    pub out: VecDeque<Ev>,
}

fn lowest(a: u32) -> u32 {
    a & a.wrapping_neg()
}

impl Comp {
    pub fn new() -> Comp {
        Comp {
            srcs: Vec::new(),
            offers: BTreeMap::new(),
            next_offer: 0xff00_0000,
            next_serial: 1000,
            dnd_source: None,
            dnd_selection: None,
            grab: None,
            under: Surf::Nothing,
            pfocus: None,
            modal: false,
            gone: Vec::new(),
            presses: 0,
            press_serial: SERIAL,
            button: false,
            modifier: NONE,
            ours: BTreeMap::new(),
            out: VecDeque::new(),
        }
    }

    pub fn dragging(&self) -> bool {
        self.grab.is_some()
    }

    /// The drag of the bridge's `source` runs.
    fn runs(&self, source: SourceId) -> bool {
        self.grab
            .as_ref()
            .is_some_and(|g| self.srcs[g.src].ours == Some(source))
    }

    /// The surface exists (its shown window was not destroyed).
    pub fn alive(&self, s: Surf) -> bool {
        match s {
            Surf::Content(w) | Surf::Header(w) => !self.gone.contains(&w),
            Surf::Foreign | Surf::Nothing => true,
        }
    }

    /// The pointer focus follows the pointer (no grab holds it): a leave of
    /// the bridge's surface it had, an enter of the one under the pointer.
    fn repick(&mut self) {
        let s = Some(self.under).filter(|s| s.ours() && self.alive(*s));
        if self.pfocus == s {
            return;
        }
        if self.pfocus.is_some() {
            self.out.push_back(Ev::PointerLeave);
        }
        if let Some(s) = s {
            self.out.push_back(Ev::PointerEnter(s));
        }
        self.pfocus = s;
    }

    fn cancel(&mut self, si: usize) {
        if let Some(id) = self.srcs[si].ours
            && self.srcs[si].alive
        {
            self.out.push_back(Ev::Cancelled(id));
        }
    }

    fn src_target(&mut self, si: usize, mime: Option<String>) {
        if let Some(id) = self.srcs[si].ours
            && self.srcs[si].alive
        {
            self.out.push_back(Ev::Target(id, mime));
        }
    }

    /// `meta_wayland_data_source_set_current_action`.
    fn set_current(&mut self, si: usize, a: u32) {
        if self.srcs[si].current == a {
            return;
        }
        self.srcs[si].current = a;
        if !self.srcs[si].in_ask
            && let Some(id) = self.srcs[si].ours
            && self.srcs[si].alive
        {
            self.out.push_back(Ev::SAction(id, a));
        }
    }

    /// `data_offer_choose_action`.
    fn choose(&self, o: &COffer, si: usize) -> u32 {
        let s = &self.srcs[si];
        let available = s.actions & o.dnd_actions;
        if available == NONE {
            return NONE;
        }
        let user = if s.started { s.user } else { NONE };
        if user & available != 0 && !(user == ASK && s.drop_performed) {
            return user;
        }
        if o.preferred & available != 0 {
            return o.preferred;
        }
        lowest(available)
    }

    /// `meta_wayland_data_offer_update_action`.
    fn update_action(&mut self, id: u32) {
        let Some(o) = self.offers.get(&id) else {
            return;
        };
        let Some(si) = o.src else {
            return;
        };
        let current = self.srcs[si].current;
        let action = self.choose(o, si);
        if o.action_sent && current == action {
            return;
        }
        self.set_current(si, action);
        if !self.srcs[si].in_ask {
            let o = self.offers.get_mut(&id).unwrap();
            if o.ours {
                self.out.push_back(Ev::Action(id, action));
            }
            o.action_sent = true;
        }
    }

    /// `meta_wayland_data_source_notify_finish` of a source.
    fn notify_finish(&mut self, si: usize) {
        if self.srcs[si].in_ask {
            let current = self.srcs[si].current;
            if let Some(id) = self.srcs[si].ours
                && self.srcs[si].alive
            {
                self.out.push_back(Ev::SAction(id, current));
            }
        }
        if let Some(id) = self.srcs[si].ours
            && self.srcs[si].alive
        {
            self.out.push_back(Ev::Finished(id, self.srcs[si].current));
        }
    }

    /// `meta_wayland_drag_grab_set_focus`.
    fn set_focus(&mut self, surf: Surf, initial: bool, with_source: bool) {
        let Some(g) = self.grab.clone() else {
            return;
        };
        if !initial && g.focus == surf {
            return;
        }
        if g.focus != Surf::Nothing {
            if g.focus.ours() {
                self.out.push_back(Ev::Leave);
            }
            // a foreign client destroys an offer it was left with, unless it
            // took a drop with it (by then it is no source's current offer)
            if g.focus == Surf::Foreign
                && let Some(fo) = g.focus_offer
                && self.offers.get(&fo).is_some_and(|o| !o.dropped)
            {
                self.offers.remove(&fo);
            }
            let g = self.grab.as_mut().unwrap();
            g.focus = Surf::Nothing;
            g.focus_offer = None;
        }
        let si = g.src;
        if with_source {
            self.srcs[si].current_offer = None;
            self.src_target(si, None);
        }
        if surf == Surf::Nothing || !with_source {
            return;
        }
        let id = self.next_offer;
        self.next_offer += 1;
        let ours = surf.ours();
        self.offers.insert(
            id,
            COffer {
                src: Some(si),
                mimes: self.srcs[si].mimes.clone(),
                dnd: true,
                ours,
                dnd_actions: NONE,
                preferred: NONE,
                accepted: false,
                action_sent: false,
                finished: false,
                dropped: false,
            },
        );
        if ours {
            self.out.push_back(Ev::DataOffer(id));
            for m in self.srcs[si].mimes.clone() {
                self.out.push_back(Ev::Mime(id, m));
            }
        }
        self.update_action(id);
        self.srcs[si].current_offer = Some(id);
        if ours {
            self.out
                .push_back(Ev::SourceActions(id, self.srcs[si].actions));
            self.next_serial += 1;
            self.out.push_back(Ev::Enter {
                serial: self.next_serial,
                offer: id,
                surf,
            });
        }
        let g = self.grab.as_mut().unwrap();
        g.focus = surf;
        g.focus_offer = Some(id);
    }

    /// `data_device_end_drag_grab`: the source is detached first, so the
    /// focus change touches neither its current offer nor its target.
    fn end_grab(&mut self, keys: Vec<u32>) {
        self.set_focus(Surf::Nothing, false, false);
        self.grab = None;
        // detaching the drag's event handler gives the pointer its focus
        // back (meta_wayland_input_detach_event_handler), and the keyboard
        // enter that follows carries the keys the seat still holds
        self.out.push_back(Ev::KeyboardEnter(keys));
        if !self.modal {
            self.repick();
        }
    }

    /// A foreign client starts a drag from its own surface.
    pub fn foreign_drag(&mut self, mimes: Vec<String>, actions: u32) {
        let si = self.srcs.len();
        self.srcs.push(Src {
            ours: None,
            mimes,
            actions,
            user: self.modifier,
            current: NONE,
            has_target: false,
            in_ask: false,
            drop_performed: false,
            current_offer: None,
            alive: true,
            started: true,
        });
        self.begin(si);
    }

    fn begin(&mut self, si: usize) {
        if let Some(prev) = self.dnd_selection.replace(si)
            && prev != si
        {
            self.cancel(prev);
        }
        self.dnd_source = Some(si);
        self.grab = Some(Grab {
            src: si,
            focus: Surf::Nothing,
            focus_offer: None,
        });
        let under = self.under;
        self.set_focus(under, true, true);
    }

    /// The pointer moves to `surf`.
    pub fn pointer_to(&mut self, surf: Surf) {
        self.under = surf;
        if self.grab.is_some() {
            self.set_focus(surf, false, true);
        } else if !self.modal && !self.button {
            self.repick();
        }
    }

    /// The user presses on W1's content (from wherever the pointer was),
    /// with a new serial.
    pub fn press(&mut self) {
        self.presses += 1;
        self.press_serial = SERIAL + u32::from(self.presses) - 1;
        self.under = Surf::Content(W1);
        self.repick();
        self.button = true;
        self.out.push_back(Ev::ButtonPress(self.press_serial));
    }

    /// A foreign client's drag starts from its own surface.
    pub fn foreign_drag_from_foreign(&mut self, mimes: Vec<String>, actions: u32) {
        self.under = Surf::Foreign;
        self.repick();
        self.foreign_drag(mimes, actions);
    }

    /// A shell grab takes the pointer while the button is held: the focus
    /// goes, with a leave (mutter's pointer then refuses start_drag: its
    /// focus is no longer the origin).
    pub fn modal_grab(&mut self) {
        self.modal = true;
        if self.pfocus.take().is_some() {
            self.out.push_back(Ev::PointerLeave);
        }
    }

    /// The shell grab ends (the button was let go during it, which the
    /// shell got).
    pub fn modal_end(&mut self) {
        self.modal = false;
        self.repick();
    }

    /// Shown window `w`'s surfaces are destroyed (the bridge did it after
    /// its window_gone).
    pub fn surfaces_gone(&mut self, w: XWindow) {
        self.gone.push(w);
        let of_w = |s: Surf| matches!(s, Surf::Content(x) | Surf::Header(x) if x == w);
        if of_w(self.under) {
            self.under = Surf::Nothing;
        }
        if self.pfocus.is_some_and(of_w) {
            // no leave for a destroyed surface; the bridge's destroy path
            // forgets it
            self.pfocus = None;
        }
        let Some(g) = self.grab.clone() else {
            return;
        };
        let si = g.src;
        if w == W1 && self.srcs[si].ours.is_some() {
            // destroy_data_device_origin: the drag's origin is W1's content
            self.dnd_source = None;
            if self.dnd_selection == Some(si) {
                self.dnd_selection = None;
                self.cancel(si);
            }
            self.srcs[si].current_offer = None;
            self.end_grab(Vec::new());
        } else if of_w(g.focus) {
            // on_drag_focus_destroyed: a leave, and the source keeps its
            // current offer
            self.out.push_back(Ev::Leave);
            let g = self.grab.as_mut().unwrap();
            g.focus = Surf::Nothing;
            g.focus_offer = None;
        }
    }

    /// The pointer of a held button goes onto a popup of W1's and back:
    /// mutter keeps a held button's focus from other windows only, not from
    /// surfaces of the same one
    /// (`meta_wayland_pointer_get_implicit_grab_surface`), so the bridge gets
    /// a leave and an enter each way. The leaves say nothing to its drag (the
    /// buttons stay down in the probe and for the drag, `State`); the enter
    /// back on W1 is what is modelled.
    pub fn over_a_popup(&mut self) {
        self.out.push_back(Ev::PointerEnter(Surf::Content(W1)));
    }

    /// Pointer motion within the focus.
    pub fn motion(&mut self) {
        if let Some(g) = &self.grab
            && g.focus.ours()
        {
            self.out.push_back(Ev::Motion);
        }
    }

    /// The modifiers change (`data_source_update_user_dnd_action`).
    pub fn modifiers(&mut self, user: u32) {
        self.modifier = user;
        let Some(g) = &self.grab else {
            return;
        };
        let si = g.src;
        if self.srcs[si].user == user {
            return;
        }
        self.srcs[si].user = user;
        if let Some(o) = self.srcs[si].current_offer {
            self.update_action(o);
        }
    }

    /// The user lets the button go (`drag_grab_release`), or, with no
    /// drag, the bridge's pointer gets the release.
    pub fn release(&mut self) {
        self.button = false;
        let Some(g) = self.grab.clone() else {
            // to the pointer's focus; during a shell grab, to the shell
            if !self.modal && self.pfocus.is_some() {
                self.out.push_back(Ev::ButtonRelease);
            }
            return;
        };
        let si = g.src;
        let s = &self.srcs[si];
        if g.focus != Surf::Nothing && s.alive && s.has_target && s.current != NONE {
            if let Some(id) = g.focus_offer
                && let Some(o) = self.offers.get_mut(&id)
            {
                o.dropped = true;
            }
            if g.focus.ours() {
                self.out.push_back(Ev::Drop);
            }
            if !self.srcs[si].drop_performed {
                self.srcs[si].drop_performed = true;
                if let Some(id) = self.srcs[si].ours
                    && self.srcs[si].alive
                {
                    self.out
                        .push_back(Ev::DropPerformed(id, g.focus == Surf::Foreign));
                }
            }
            self.srcs[si].in_ask = self.srcs[si].current == ASK;
        } else {
            self.srcs[si].current_offer = None;
            self.dnd_source = None;
            if self.dnd_selection == Some(si) {
                self.dnd_selection = None;
                self.cancel(si);
            }
        }
        self.end_grab(Vec::new());
    }

    /// Escape (`drag_grab_key`).
    pub fn escape(&mut self) {
        let Some(g) = self.grab.clone() else {
            return;
        };
        let si = g.src;
        self.dnd_source = None;
        if self.dnd_selection == Some(si) {
            self.dnd_selection = None;
            self.cancel(si);
        }
        self.srcs[si].current_offer = None;
        // the cancelling Escape is among the keys the drag-ending enter
        // carries (meta-wayland-seat updates pressed_keys before the handlers)
        self.end_grab(vec![1]);
    }

    /// `wl_data_device.selection` with a new offer (another client copied).
    pub fn selection_offer(&mut self) {
        let id = self.next_offer;
        self.next_offer += 1;
        self.offers.insert(
            id,
            COffer {
                src: None,
                mimes: vec!["text/plain".into()],
                dnd: false,
                ours: true,
                dnd_actions: NONE,
                preferred: NONE,
                accepted: false,
                action_sent: false,
                finished: false,
                dropped: false,
            },
        );
        self.out.push_back(Ev::DataOffer(id));
        self.out.push_back(Ev::Mime(id, "text/plain".into()));
        self.out.push_back(Ev::Selection(id));
    }

    /// The foreign client's offer under the pointer, if any, of the
    /// bridge's drag.
    fn foreign_offer(&self) -> Option<u32> {
        self.grab
            .as_ref()
            .filter(|g| g.focus == Surf::Foreign && self.srcs[g.src].ours.is_some())
            .and_then(|g| g.focus_offer)
    }

    /// The bridge's drag is over a foreign client's surface.
    pub fn over_foreign(&self) -> bool {
        self.foreign_offer().is_some()
    }

    /// The foreign target accepts `mime` (or none).
    pub fn foreign_accept(&mut self, accept: bool) -> bool {
        let Some(id) = self.foreign_offer() else {
            return false;
        };
        let o = &self.offers[&id];
        let mime = accept.then(|| o.mimes.first().cloned()).flatten();
        if let Some(si) = o.src {
            self.src_target(si, mime.clone());
            self.srcs[si].has_target = mime.is_some();
        }
        self.offers.get_mut(&id).unwrap().accepted = mime.is_some();
        true
    }

    /// The foreign target sets its actions (valid ones).
    pub fn foreign_actions(&mut self, actions: u32, preferred: u32) -> bool {
        let Some(id) = self.foreign_offer() else {
            return false;
        };
        let o = self.offers.get_mut(&id).unwrap();
        o.dnd_actions = actions;
        o.preferred = preferred;
        self.update_action(id);
        true
    }

    /// After a drop on it, the foreign target reads and finishes, or gives
    /// up; whether it had a dropped offer.
    pub fn foreign_end(&mut self, finish: bool) -> bool {
        let Some(id) = self
            .offers
            .iter()
            .find(|(_, o)| !o.ours && o.dropped && !o.finished)
            .map(|(id, _)| *id)
        else {
            return false;
        };
        let o = self.offers[&id].clone();
        if let Some(si) = o.src
            && let Some(sid) = self.srcs[si].ours
            && self.srcs[si].alive
            && let Some(m) = o.mimes.first()
        {
            self.out.push_back(Ev::Send(sid, m.clone()));
        }
        let valid = o.src.is_some_and(|si| {
            let s = &self.srcs[si];
            s.current_offer == Some(id)
                && o.accepted
                && o.action_sent
                && s.current != NONE
                && s.current != ASK
        });
        if finish && valid {
            self.offers.get_mut(&id).unwrap().finished = true;
            self.notify_finish(o.src.unwrap());
        }
        self.destroy_offer(id);
        true
    }

    /// `destroy_data_offer`.
    fn destroy_offer(&mut self, id: u32) {
        let Some(o) = self.offers.remove(&id) else {
            return;
        };
        if let Some(si) = o.src
            && self.srcs[si].current_offer == Some(id)
        {
            if self.dnd_source == Some(si) {
                if self.srcs[si].drop_performed {
                    self.cancel(si);
                }
            } else {
                self.srcs[si].current_offer = None;
                self.srcs[si].has_target = false;
            }
        }
    }

    fn ours_offer(&mut self, id: OfferId, what: &str) -> Result<&mut COffer, String> {
        match self.offers.get_mut(&id.0) {
            Some(o) if o.ours => {
                if o.finished {
                    Err(format!("{what} on offer {:#x} after finish", id.0))
                } else {
                    Ok(o)
                }
            }
            _ => Err(format!("{what} on offer {:#x}, which is not live", id.0)),
        }
    }

    /// The compositor processes one of the bridge's requests.
    pub fn process(&mut self, c: &Cmd) -> Result<(), String> {
        match c {
            Cmd::Accept {
                offer,
                serial: _,
                mime,
            } => {
                let o = self.ours_offer(*offer, "accept")?;
                if let Some(m) = mime
                    && !o.mimes.contains(m)
                {
                    return Err(format!("accept of {m}, not offered"));
                }
                o.accepted = mime.is_some();
                if let Some(si) = o.src {
                    self.src_target(si, mime.clone());
                    self.srcs[si].has_target = mime.is_some();
                }
            }
            Cmd::SetActions {
                offer,
                actions,
                preferred,
            } => {
                let o = self.ours_offer(*offer, "set_actions")?;
                if !o.dnd {
                    return Err("set_actions on a selection offer".into());
                }
                if actions & !ALL != 0 {
                    return Err(format!("invalid_action_mask {actions:#x}"));
                }
                if *preferred != NONE && (preferred & actions == 0 || preferred.count_ones() > 1) {
                    return Err(format!("invalid_action {preferred:#x} for {actions:#x}"));
                }
                let src = o.src;
                o.dnd_actions = *actions;
                o.preferred = *preferred;
                if let Some(si) = src
                    && *preferred != NONE
                    && self.srcs[si].actions & preferred == 0
                {
                    return Err(format!(
                        "preferred {preferred:#x} not in source_actions {:#x}",
                        self.srcs[si].actions
                    ));
                }
                self.update_action(offer.0);
            }
            Cmd::Receive { offer, mime, .. } => {
                let o = self.ours_offer(*offer, "receive")?;
                if !o.dnd {
                    return Err("receive on a selection offer (not done by the bridge)".into());
                }
                if !o.mimes.contains(mime) {
                    return Err(format!("receive of {mime}, not offered"));
                }
                if let Some(si) = o.src
                    && let Some(id) = self.srcs[si].ours
                    && self.srcs[si].alive
                {
                    self.out.push_back(Ev::Send(id, mime.clone()));
                }
            }
            Cmd::Finish { offer } => {
                let o = self.ours_offer(*offer, "finish")?;
                if !o.dnd {
                    return Err("invalid_finish: finish on a selection offer".into());
                }
                if !o.dropped {
                    return Err("finish before the drop".into());
                }
                o.finished = true;
                let (src, accepted, action_sent) = (o.src, o.accepted, o.action_sent);
                let Some(si) = src.filter(|&si| self.srcs[si].current_offer == Some(offer.0))
                else {
                    return Ok(()); // mutter ignores it
                };
                if !accepted || !action_sent {
                    return Err("invalid_finish: premature finish request".into());
                }
                let current = self.srcs[si].current;
                if current == NONE || current == ASK {
                    return Err(format!("invalid_offer: finished with action {current}"));
                }
                self.notify_finish(si);
            }
            Cmd::DestroyOffer { offer } => {
                let src = match self.offers.get(&offer.0) {
                    Some(o) if o.ours => o.src,
                    _ => return Err(format!("destroy of offer {:#x}, not live", offer.0)),
                };
                if let Some(si) = src
                    && self.srcs[si].current_offer == Some(offer.0)
                    && self.grab.as_ref().is_some_and(|g| g.src == si)
                {
                    return Err(format!(
                        "destroy of offer {:#x} while it is the current offer of a running \
                         drag (mutter 50.1 keeps pointing to it: the next modifier change \
                         reads freed memory)",
                        offer.0
                    ));
                }
                self.destroy_offer(offer.0);
            }
            Cmd::CreateSource {
                source,
                mimes,
                actions,
            } => {
                if self.ours.contains_key(source) {
                    return Err(format!("source {source:?} made twice"));
                }
                if actions & !ALL != 0 {
                    return Err("source invalid_action_mask".into());
                }
                if mimes.is_empty() || mimes.iter().any(|m| !super::tables::type_ok(m)) {
                    return Err(format!("source types {mimes:?}"));
                }
                let si = self.srcs.len();
                self.srcs.push(Src {
                    ours: Some(*source),
                    mimes: mimes.clone(),
                    actions: *actions,
                    user: NONE,
                    current: NONE,
                    has_target: false,
                    in_ask: false,
                    drop_performed: false,
                    current_offer: None,
                    alive: true,
                    started: false,
                });
                self.ours.insert(*source, (si, false, false));
            }
            Cmd::StartDrag {
                source,
                origin,
                serial,
            } => {
                let Some(&(si, destroyed, asked)) = self.ours.get(source) else {
                    return Err(format!("start_drag of unknown source {source:?}"));
                };
                if destroyed {
                    return Err("start_drag of a destroyed source".into());
                }
                if asked {
                    return Err("used_source: start_drag twice".into());
                }
                self.ours.insert(*source, (si, false, true));
                self.start_drag(si, *origin, *serial)?;
                self.out.push_back(Ev::StartRead(*source));
            }
            Cmd::DestroySource { source } => {
                let Some(&(si, destroyed, asked)) = self.ours.get(source) else {
                    return Err(format!("destroy of unknown source {source:?}"));
                };
                if destroyed {
                    return Err("source destroyed twice".into());
                }
                self.ours.insert(*source, (si, true, asked));
                self.srcs[si].alive = false;
                for o in self.offers.values_mut() {
                    if o.src == Some(si) {
                        o.src = None;
                    }
                }
                if self.dnd_source == Some(si) {
                    self.dnd_source = None;
                }
                if self.dnd_selection == Some(si) {
                    self.dnd_selection = None;
                }
                if self.grab.as_ref().is_some_and(|g| g.src == si) {
                    self.end_grab(Vec::new());
                }
            }
            other => return Err(format!("not a Wayland request: {other:?}")),
        }
        Ok(())
    }

    /// `data_device_start_drag` of the bridge's source `si`.
    fn start_drag(&mut self, si: usize, origin: u32, serial: u32) -> Result<(), String> {
        if origin == ORIGIN && !self.alive(Surf::Content(W1)) {
            return Err("start_drag from a destroyed surface".into());
        }
        // meta_wayland_seat_get_grab_info: the press still held, with the
        // pointer's focus on the origin (pointer_can_grab_surface); else the
        // request is ignored
        if !self.button
            || self.pfocus != Some(Surf::Content(W1))
            || origin != ORIGIN
            || serial != self.press_serial
            || self.grab.is_some()
        {
            return Ok(());
        }
        self.srcs[si].started = true;
        self.srcs[si].user = self.modifier;
        // the drag grab gives the pointer no focus
        self.pfocus = None;
        self.out.push_back(Ev::PointerLeave);
        self.begin(si);
        Ok(())
    }

    /// What is left at the end: the bridge's live offers (but `kept`) and
    /// sources.
    pub fn leftovers(&self, kept: &[OfferId]) -> Vec<String> {
        let mut v: Vec<String> = self
            .offers
            .iter()
            .filter(|(id, o)| o.ours && !kept.contains(&OfferId(**id)))
            .map(|(id, _)| format!("offer {id:#x} never destroyed"))
            .collect();
        for (id, (_, destroyed, _)) in &self.ours {
            if !destroyed {
                v.push(format!("source {id:?} never destroyed"));
            }
        }
        v
    }
}

fn is_wayland(c: &Cmd) -> bool {
    matches!(
        c,
        Cmd::Accept { .. }
            | Cmd::SetActions { .. }
            | Cmd::Receive { .. }
            | Cmd::Finish { .. }
            | Cmd::DestroyOffer { .. }
            | Cmd::CreateSource { .. }
            | Cmd::StartDrag { .. }
            | Cmd::DestroySource { .. }
    )
}

/// One step of the world.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    /// The compositor processes the bridge's next request.
    Process,
    /// The bridge gets the compositor's next event.
    Deliver,
    /// The bridge's clock reaches its next deadline.
    Tick,
    // the compositor's side
    ForeignDrag,
    /// The user presses on W1 (the combined world).
    Press,
    PointerTo(Surf),
    Motion,
    Modifiers(u32),
    Release,
    Escape,
    /// A shell grab takes the pointer while the button is held.
    ModalGrab,
    ModalEnd,
    /// With the button held on W1: onto a popup of W1's and back.
    Popup,
    SelectionOffer,
    ForeignAccept(bool),
    ForeignActions(u32, u32),
    ForeignEnd(bool),
    // an X drop target of a Wayland drag
    XStatus(XWindow, bool, XAction),
    XFinished(XWindow, bool, XAction),
    /// A shown window is destroyed, its surfaces with it.
    WindowGone(XWindow),
    XRequest(&'static str, bool),
    TransferDone,
    // the X source of an X drag
    XOwner,
    OwnerLost,
    PEnter,
    PPosition,
    PLeave,
    PDrop,
    TypesFetched,
    ObsStatus(bool, XAction),
    ObsFinished(bool, XAction),
}

/// How often each kind of external step may happen on one path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Budget {
    pub pointer: u8,
    pub motion: u8,
    pub modifiers: u8,
    pub x_status: u8,
    pub x_finished: u8,
    pub x_gone: u8,
    pub x_request: u8,
    pub selection: u8,
    pub foreign: u8,
    pub p_msgs: u8,
    pub observed: u8,
    pub owner_lost: u8,
    pub ticks: u8,
    pub modal: u8,
    /// Wayland apps' drags, one after the other.
    pub drags: u8,
    /// The X app's drags (the user's presses on W1), one after the other.
    pub x_drags: u8,
    /// The held button's pointer onto a popup of W1's and back.
    pub popups: u8,
}

/// Which scenario the world plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scenario {
    /// A Wayland app's drag over the shown windows.
    Inbound { actions: u32 },
    /// An X app's drag out of shown window W1.
    Outbound,
    /// Both, in one world, in either order: a Wayland app's drag (from a
    /// foreign surface) and the user's press on W1 and an X app's drag.
    Combined { actions: u32 },
}

impl Scenario {
    fn inbound(self) -> bool {
        matches!(self, Scenario::Inbound { .. } | Scenario::Combined { .. })
    }

    fn outbound(self) -> bool {
        matches!(self, Scenario::Outbound | Scenario::Combined { .. })
    }
}

/// Who owns `XdndSelection` on the X server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Sel {
    #[default]
    Nobody,
    /// The bridge's window D.
    D,
    /// The X source of an X drag.
    Xs,
}

/// The X side as the bridge left it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct XSide {
    /// `XdndSelection`'s owner.
    sel: Sel,
    /// The shown windows destroyed.
    gone: Vec<XWindow>,
    /// The shown window the bridge's pointer is on (its last enter).
    pointer_on: Option<XWindow>,
    /// The target the bridge's XDND session is with.
    entered: Option<XWindow>,
    /// Drops sent to targets and not finished by them.
    dropped_on: Vec<XWindow>,
    /// Conversions running (offer).
    transfers: Vec<OfferId>,
    /// Outbound conversions running (the machine's send keys).
    send_keys: Vec<u64>,
    /// Drop times sent.
    drop_times: Vec<u32>,
    // the X drag
    /// The X buttons are down.
    held: bool,
    /// The serial of the last press the bridge got (and sent to X).
    press_serial: u32,
    /// The X source's drag goes on (it took XdndSelection, and has not
    /// given it up).
    xs_active: bool,
    /// The X source's session with P (entered, not left).
    p_session: bool,
    /// P is mapped.
    mapped: bool,
    /// XdndDrop messages to P not answered yet.
    p_drops: u8,
    /// The FetchTypes not answered yet, oldest first (the answers come in
    /// that order), with the X source's drag each was asked in.
    fetches: Vec<(u32, u8)>,
    /// The X source entered P once.
    p_entered: bool,
    /// How often the X source took XdndSelection (one drag each).
    owned: u8,
    /// The X source saw the X buttons go up since it last took it (its
    /// drag is over for it: it may start the next one).
    moved_on: bool,
    /// The bridge's sources, with the X source's drag (`owned` then) each
    /// was made for.
    src_drag: Vec<(SourceId, u8)>,
    /// The bridge asked to destroy the source of the X source's current
    /// drag.
    src_ended: bool,
    /// The X source's current drag was dropped on another client's surface
    /// with the bridge's source still alive: the X source's drop on P is
    /// owed what that client does.
    w_drop: bool,
    /// What that client did, as the bridge was told, and when: finished
    /// with this action, or (`None`) gave up.
    w_end: Option<(Option<u32>, Millis)>,
    /// The X source's drop on P not answered yet is owed that.
    p_owed: bool,
    /// `DELETE` was converted in the X source's current drag.
    deleted: bool,
    /// The bridge pressed Escape in X for a cancel (the drag-ending enter
    /// carried KEY_ESC).
    escape: bool,
    /// The X keys the bridge pressed and has not released (a bit per
    /// modifier), plus Escape when the bridge pressed it.
    keys_down: u8,
}

/// The world: the bridge, the compositor, the X peers, and what is in
/// flight between them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct World {
    pub dnd: Dnd,
    pub comp: Comp,
    /// The bridge's requests in flight, one batch per flush (a client
    /// flushes what one dispatch made at once, and mutter processes what
    /// it reads of a client's in one go).
    c2s: VecDeque<Batch>,
    /// The compositor's events in flight, one batch per flush (the bridge
    /// dispatches what it read before it handles an X message).
    s2c: VecDeque<Vec<Ev>>,
    /// The requests of the step being taken.
    pending: Vec<Cmd>,
    /// The shown window whose surfaces the step destroyed, after its
    /// requests.
    pending_gone: Option<XWindow>,
    x: XSide,
    pub now: Millis,
    budget: Budget,
    scenario: Scenario,
    record: bool,
    next_key: u64,
    x_time: u32,
    /// The Escape step's keyboard enter belongs to the batch being delivered.
    escape: bool,
    /// A pointer enter was in the batch being delivered.
    of_enter: bool,
}

const MIMES: [&str; 2] = ["text/uri-list", "text/plain;charset=utf-8"];

/// The X source's types in its drag number `n`, as its `XdndEnter` names
/// them (`enter`) or as a fetch reads them; the second drag's differ, so a
/// source made with another drag's types shows.
fn x_types(n: u8, enter: bool) -> Vec<String> {
    let mut v = vec!["text/uri-list".to_owned()];
    if enter {
        v.insert(0, "UTF8_STRING".to_owned());
    }
    if n > 1 {
        v.push("text/x-moz-url".to_owned());
    }
    v
}

/// One flush of the bridge's: its requests, then the surfaces of a window
/// it destroyed after them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Batch {
    cmds: Vec<Cmd>,
    gone: Option<XWindow>,
    /// The bridge made it of a pointer enter.
    of_enter: bool,
}

impl World {
    pub fn new(scenario: Scenario, record: bool, budget: Budget) -> World {
        let mut comp = Comp::new();
        let pressed = scenario == Scenario::Outbound;
        if pressed {
            // the button went down on W1's content
            comp.button = true;
            comp.presses = 1;
            comp.under = Surf::Content(W1);
            comp.pfocus = Some(Surf::Content(W1));
        }
        World {
            dnd: Dnd::new(D, record),
            comp,
            c2s: VecDeque::new(),
            s2c: VecDeque::new(),
            pending: Vec::new(),
            pending_gone: None,
            x: XSide {
                held: pressed,
                pointer_on: pressed.then_some(W1),
                press_serial: SERIAL,
                ..XSide::default()
            },
            now: 0,
            budget,
            scenario,
            record,
            next_key: 1,
            x_time: 5000,
            escape: false,
            of_enter: false,
        }
    }

    pub fn fingerprint(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }

    fn target_of(w: XWindow) -> Option<XTarget> {
        match w {
            W1 => Some(XTarget {
                window: W1,
                dest: W1,
                version: 5,
            }),
            W2 => Some(XTarget {
                window: W2,
                dest: W2_PROXY,
                version: 4,
            }),
            _ => None,
        }
    }

    /// The X buttons go up: the X source sees its drag's release.
    fn x_up(&mut self) {
        self.x.held = false;
        self.x.moved_on = true;
    }

    /// The X source's drag the bridge's source `s` was made for.
    fn drag_of(&self, s: SourceId) -> u8 {
        self.x
            .src_drag
            .iter()
            .find(|(id, _)| *id == s)
            .map_or(0, |(_, n)| *n)
    }

    /// Carries out the bridge's commands.
    fn exec(&mut self, cmds: Vec<Cmd>) -> Result<(), String> {
        // D takes XdndSelection in the same reaction: no conversion can
        // reach the X source's data any more, so a drop on P is refused
        let yields = cmds.contains(&Cmd::OwnSelection);
        for c in cmds {
            if is_wayland(&c) {
                if let Cmd::CreateSource { source, mimes, .. } = &c {
                    let n = self.x.owned;
                    if *mimes != source_mimes(&x_types(n, true))
                        && *mimes != source_mimes(&x_types(n, false))
                    {
                        return Err(format!(
                            "{source:?} made with {mimes:?}, not the types of the X source's drag {n}"
                        ));
                    }
                    self.x.src_drag.push((*source, n));
                }
                if let Cmd::DestroySource { source } = &c
                    && self.drag_of(*source) == self.x.owned
                {
                    self.x.src_ended = true;
                }
                self.pending.push(c);
                continue;
            }
            match c {
                Cmd::OwnSelection => {
                    if self.x.sel == Sel::D {
                        return Err("XdndSelection taken twice".into());
                    }
                    // an X source that had it loses it
                    self.x.sel = Sel::D;
                }
                Cmd::SendEnter { to, types } => {
                    if self.x.sel != Sel::D {
                        return Err("XdndEnter while D does not own XdndSelection".into());
                    }
                    if let Some(w) = self.x.entered {
                        return Err(format!("XdndEnter while in a session with {w:#x}"));
                    }
                    if types.is_empty() || Self::target_of(to.window) != Some(to) {
                        return Err(format!("XdndEnter {to:?} {types:?}"));
                    }
                    if self.x.mapped {
                        // P over the whole screen hides the target from a
                        // target that hit-tests the point
                        return Err("XdndEnter while P is mapped".into());
                    }
                    self.x.entered = Some(to.window);
                }
                Cmd::SendPosition { to, .. } => {
                    if self.x.mapped {
                        return Err("XdndPosition while P is mapped".into());
                    }
                    if self.x.entered != Some(to.window) {
                        return Err(format!(
                            "XdndPosition to {:#x} outside a session",
                            to.window
                        ));
                    }
                }
                Cmd::SendLeave { to } => {
                    if self.x.entered != Some(to.window) {
                        return Err(format!("XdndLeave to {:#x} outside a session", to.window));
                    }
                    self.x.entered = None;
                }
                Cmd::SendDrop { to, time } => {
                    if self.x.entered != Some(to.window) {
                        return Err(format!("XdndDrop to {:#x} outside a session", to.window));
                    }
                    self.x.entered = None;
                    self.x.dropped_on.push(to.window);
                    self.x.drop_times.push(time);
                }
                Cmd::Receive { .. } => unreachable!(),
                Cmd::MapProxy => {
                    if self.x.mapped {
                        return Err("P mapped twice".into());
                    }
                    if let Some(w) = self.x.entered {
                        return Err(format!("P mapped during an XDND session with {w:#x}"));
                    }
                    self.x.mapped = true;
                }
                Cmd::UnmapProxy => {
                    if !self.x.mapped {
                        return Err("P unmapped while unmapped".into());
                    }
                    self.x.mapped = false;
                }
                Cmd::SendStatus { to, .. } => {
                    if to != XS {
                        return Err(format!("XdndStatus to {to:#x}"));
                    }
                }
                Cmd::SendFinished {
                    to,
                    accepted,
                    action,
                    ..
                } => {
                    if to != XS || self.x.p_drops == 0 {
                        return Err("XdndFinished for no drop on P".into());
                    }
                    self.x.p_drops -= 1;
                    if std::mem::take(&mut self.x.p_owed) && !yields {
                        let Some((end, _)) = self.x.w_end else {
                            return Err("the X source's drop on P answered before the Wayland \
                                 target was done"
                                .into());
                        };
                        let want = end.map_or((false, XAction::None), |a| (true, to_x(a)));
                        if (accepted, action) != want || self.x.deleted != (end == Some(MOVE)) {
                            return Err(format!(
                                "the X source's drop on P answered with {accepted} {action:?} \
                                 (DELETE: {}), but the Wayland target's end was {end:?}",
                                self.x.deleted
                            ));
                        }
                    }
                }
                Cmd::FetchTypes { owner, fetch } => {
                    if owner != XS || self.x.fetches.iter().any(|(f, _)| *f == fetch) {
                        return Err(format!("FetchTypes of {owner:#x}, number {fetch}"));
                    }
                    self.x.fetches.push((fetch, self.x.owned));
                }
                Cmd::Convert { .. } | Cmd::ConvertDelete => {
                    if self.x.sel != Sel::Xs {
                        return Err(format!(
                            "conversion of XdndSelection while its owner is {:?}, not the X source",
                            self.x.sel
                        ));
                    }
                    if c == Cmd::ConvertDelete {
                        self.x.deleted = true;
                    }
                }
                Cmd::RaiseWindow { .. } | Cmd::MovePointer { .. } | Cmd::NudgePointer => {}
                Cmd::Modifier { which, down } => {
                    // the model presses and releases exactly like the State:
                    // every key the bridge injects is released once, and no
                    // release is sent for a key that is not down
                    let bit = match which {
                        super::Modifier::Shift => 1,
                        super::Modifier::Control => 4,
                        super::Modifier::Alt => 8,
                    };
                    if down {
                        if self.x.keys_down & bit != 0 {
                            return Err(format!("modifier {which:?} pressed twice"));
                        }
                        self.x.keys_down |= bit;
                    } else {
                        if self.x.keys_down & bit == 0 {
                            return Err(format!("modifier {which:?} released when not down"));
                        }
                        self.x.keys_down &= !bit;
                    }
                }
                Cmd::KeyEscape => {
                    if !self.escape {
                        return Err("KeyEscape outside a batch whose enter carried it".into());
                    }
                    if !self.x.held {
                        return Err("KeyEscape after the X buttons went up".into());
                    }
                    self.x.escape = true;
                    // the X source cancels itself: it leaves the XDND target
                    // it was talking to, and no XdndDrop or new position of
                    // this drag follows (its session with P is over)
                    self.x.xs_active = false;
                    self.x.p_session = false;
                }
                Cmd::ReleaseButtons => {
                    if !self.x.held {
                        return Err("ReleaseButtons with no button held".into());
                    }
                    self.x_up();
                }
                c => return Err(format!("unexpected {c:?}")),
            }
        }
        Ok(())
    }

    /// The bridge gets one event.
    fn deliver(&mut self, ev: Ev) -> Result<(), String> {
        let now = self.now;
        let stale = match &ev {
            Ev::Target(s, _)
            | Ev::SAction(s, _)
            | Ev::Send(s, _)
            | Ev::DropPerformed(s, _)
            | Ev::Finished(s, _)
            | Ev::Cancelled(s) => Some(*s).filter(|s| self.drag_of(*s) < self.x.owned),
            _ => None,
        };
        // what the X source's drop on P is owed: the Wayland target's end
        // of a drop on another client the bridge took
        let current = match &ev {
            Ev::DropPerformed(s, _) | Ev::Finished(s, _) | Ev::Cancelled(s) => {
                self.drag_of(*s) == self.x.owned && !self.x.src_ended
            }
            _ => false,
        };
        let ends = current && self.x.w_drop && self.x.w_end.is_none();
        match &ev {
            Ev::DropPerformed(_, true) if current => self.x.w_drop = true,
            Ev::Finished(_, a) if ends => self.x.w_end = Some((Some(*a), now)),
            Ev::Cancelled(_) if ends => self.x.w_end = Some((None, now)),
            _ => {}
        }
        let cmds = match ev {
            Ev::DataOffer(id) => {
                self.dnd.data_offer(OfferId(id));
                Vec::new()
            }
            Ev::Mime(id, m) => {
                self.dnd.offer_mime(OfferId(id), m);
                Vec::new()
            }
            Ev::SourceActions(id, a) => {
                self.dnd.offer_source_actions(OfferId(id), a);
                Vec::new()
            }
            Ev::Action(id, a) => self.dnd.offer_action(OfferId(id), a, now),
            Ev::Enter {
                serial,
                offer,
                surf,
            } => {
                let window = match surf {
                    Surf::Content(w) | Surf::Header(w) => Some(w),
                    _ => None,
                };
                self.dnd.enter(
                    Enter {
                        serial,
                        offer: Some(OfferId(offer)),
                        window,
                        content: matches!(surf, Surf::Content(_)),
                        destroyed: window.is_some_and(|w| self.x.gone.contains(&w)),
                        root: (10, 10),
                        time: 1,
                    },
                    now,
                    Self::target_of,
                )
            }
            Ev::Motion => self.dnd.motion((11, 12), 2, now),
            Ev::Leave => self.dnd.leave(),
            Ev::Drop => {
                self.x_time += 1;
                self.dnd.drop(self.x_time, now)
            }
            Ev::Selection(id) => self.dnd.selection(Some(OfferId(id))),
            Ev::Target(s, m) => self.dnd.source_target(s, m.as_deref()),
            Ev::SAction(s, a) => self.dnd.source_action(s, a),
            Ev::Send(s, m) => {
                self.next_key += 1;
                let key = self.next_key;
                let (started, cmds) = self.dnd.source_send(s, &m, key);
                if started {
                    self.x.send_keys.push(key);
                }
                cmds
            }
            Ev::DropPerformed(s, _) => self.dnd.source_drop_performed(s, now),
            Ev::Finished(s, _) => self.dnd.source_finished(s, now),
            Ev::Cancelled(s) => self.dnd.source_cancelled(s, now),
            Ev::KeyboardEnter(keys) => {
                // a cancelling Escape is among the keys the enter carries;
                // it belongs to this batch (World::deliver sets the flag)
                if keys.contains(&1) {
                    self.escape = true;
                }
                let injected: Vec<(super::Modifier, u32)> = [
                    (super::Modifier::Shift, 42u32),
                    (super::Modifier::Control, 29),
                    (super::Modifier::Alt, 56),
                ]
                .into_iter()
                .filter(|_| self.dnd.injected() != 0)
                .collect();
                self.dnd.keyboard_enter(&keys, &injected)
            }
            Ev::PointerLeave => {
                self.x.pointer_on = None;
                let (release, cmds) = self.dnd.pointer_left();
                if release {
                    // today's leave handler releases every held button
                    self.x_up();
                }
                cmds
            }
            Ev::PointerEnter(surf) => {
                // a surface the bridge destroyed already is no window of its
                self.x.pointer_on = match surf {
                    Surf::Content(w) | Surf::Header(w) if !self.x.gone.contains(&w) => Some(w),
                    _ => None,
                };
                self.of_enter = true;
                self.dnd.pointer_entered()
            }
            Ev::StartRead(s) => self.dnd.start_read(s).1,
            Ev::ButtonPress(serial) => {
                // the bridge presses the X button on the window it knows
                // the pointer is on
                if self.x.pointer_on.is_some() {
                    self.x.held = true;
                    self.x.press_serial = serial;
                }
                Vec::new()
            }
            Ev::ButtonRelease => {
                let (forward, cmds) = self.dnd.button_released();
                if forward {
                    self.x_up();
                }
                cmds
            }
        };
        if let Some(s) = stale
            && cmds.iter().any(|c| !is_wayland(c))
        {
            // XdndSelection holds the X source's new drag's data, and its
            // XDND is the new drag's
            return Err(format!(
                "an event of {s:?}, of an X drag the X source has moved on from, \
                 reached the X side: {cmds:?}"
            ));
        }
        self.exec(cmds)
    }

    /// The steps possible now.
    pub fn steps(&self) -> Vec<Step> {
        let mut v = Vec::new();
        if !self.c2s.is_empty() {
            v.push(Step::Process);
        }
        if !self.s2c.is_empty() {
            v.push(Step::Deliver);
        }
        let b = &self.budget;
        if b.ticks > 0 && self.dnd.deadline().is_some() {
            v.push(Step::Tick);
        }
        let sc = self.scenario;
        let dragging = self.comp.dragging();
        if b.pointer > 0 && (dragging || sc.outbound()) {
            for s in [
                Surf::Content(W1),
                Surf::Content(W2),
                Surf::Header(W1),
                Surf::Foreign,
                Surf::Nothing,
            ] {
                if s != self.comp.under && self.comp.alive(s) {
                    v.push(Step::PointerTo(s));
                }
            }
        }
        if b.motion > 0 && dragging {
            v.push(Step::Motion);
        }
        if b.modifiers > 0 && dragging {
            for u in [NONE, COPY, MOVE, ASK] {
                if u != self.comp.modifier {
                    v.push(Step::Modifiers(u));
                }
            }
        }
        if b.selection > 0 {
            v.push(Step::SelectionOffer);
        }
        if dragging || (sc.outbound() && self.comp.button) {
            v.push(Step::Release);
        }
        if dragging {
            v.push(Step::Escape);
        }
        if b.x_gone > 0 {
            for w in [W1, W2] {
                if !self.x.gone.contains(&w) {
                    v.push(Step::WindowGone(w));
                }
            }
        }
        if sc.inbound() {
            if b.drags > 0 && !dragging && !self.comp.button && !self.comp.modal {
                v.push(Step::ForeignDrag);
            }
            // what an X target says, from the target the bridge's session
            // is with (a message from another window is dropped by the
            // machines' first check, which the unit tests cover)
            if b.x_status > 0
                && let Some(w) = self.x.entered
            {
                for (a, act) in [
                    (true, XAction::Copy),
                    (true, XAction::Move),
                    (true, XAction::Ask),
                    (true, XAction::Link),
                    (false, XAction::None),
                ] {
                    v.push(Step::XStatus(w, a, act));
                }
            }
            if b.x_finished > 0 {
                let mut ws = self.x.dropped_on.clone();
                ws.extend(self.x.entered);
                ws.dedup();
                for w in ws {
                    for (a, act) in [
                        (true, XAction::Copy),
                        (true, XAction::Move),
                        (false, XAction::None),
                    ] {
                        v.push(Step::XFinished(w, a, act));
                    }
                }
            }
            if b.x_request > 0 && self.x.sel == Sel::D {
                v.push(Step::XRequest("UTF8_STRING", true));
                v.push(Step::XRequest("UTF8_STRING", false));
                v.push(Step::XRequest("image/png", false));
            }
            if !self.x.transfers.is_empty() {
                v.push(Step::TransferDone);
            }
        }
        if sc.outbound() {
            if self.comp.presses < b.x_drags
                && !dragging
                && !self.comp.button
                && !self.comp.modal
                && self.comp.alive(Surf::Content(W1))
            {
                v.push(Step::Press);
            }
            // the X source takes XdndSelection once it has the press (the
            // first drag's notify may also come late, after a release), a
            // next drag once its last one's release reached it
            let late = sc == Scenario::Outbound && self.x.owned == 0;
            let next = self.x.owned < self.comp.presses
                && self.x.held
                && self.comp.button
                && (self.x.owned == 0 || self.x.moved_on);
            if late || next {
                v.push(Step::XOwner);
            }
            if self.x.sel == Sel::Xs && b.owner_lost > 0 {
                v.push(Step::OwnerLost);
            }
            if b.modal > 0
                && self.comp.button
                && !dragging
                && !self.comp.modal
                && self.comp.pfocus.is_some()
            {
                v.push(Step::ModalGrab);
            }
            if self.comp.modal && !self.comp.button {
                v.push(Step::ModalEnd);
            }
            if b.popups > 0
                && self.comp.button
                && !dragging
                && self.comp.pfocus == Some(Surf::Content(W1))
            {
                v.push(Step::Popup);
            }
            if b.p_msgs > 0 {
                if self.x.xs_active && self.x.mapped && !self.x.p_session {
                    v.push(Step::PEnter);
                }
                if self.x.p_session {
                    v.push(Step::PPosition);
                    v.push(Step::PLeave);
                    if !self.x.held {
                        v.push(Step::PDrop);
                    }
                }
            }
            if !self.x.fetches.is_empty() {
                v.push(Step::TypesFetched);
            }
            if b.foreign > 0 && self.comp.over_foreign() {
                v.push(Step::ForeignAccept(true));
                v.push(Step::ForeignAccept(false));
                v.push(Step::ForeignActions(COPY | MOVE, MOVE));
                v.push(Step::ForeignActions(ALL, ASK));
                v.push(Step::ForeignActions(NONE, NONE));
            }
            if b.foreign > 0 && !dragging {
                v.push(Step::ForeignEnd(true));
                v.push(Step::ForeignEnd(false));
            }
            // RECORD: the shown window under the pointer answers the X
            // source while the drag is on it, and finishes after a drop
            if self.record && b.observed > 0 {
                for (a, act) in [
                    (true, XAction::Copy),
                    (true, XAction::Move),
                    (false, XAction::None),
                ] {
                    if dragging && matches!(self.comp.under, Surf::Content(_)) {
                        v.push(Step::ObsStatus(a, act));
                    }
                    if !dragging && self.x.xs_active {
                        v.push(Step::ObsFinished(a, act));
                    }
                }
            }
            if !self.x.send_keys.is_empty() {
                v.push(Step::TransferDone);
            }
        }
        v
    }

    fn held(&self) -> Option<Held> {
        (self.comp.button && self.x.held).then_some(Held {
            window: W1,
            origin: ORIGIN,
            serial: self.x.press_serial,
            touch: false,
            self_drag: false,
        })
    }

    /// What one step made goes on the wire, a batch each way.
    fn flush(&mut self) {
        if !self.pending.is_empty() || self.pending_gone.is_some() {
            self.c2s.push_back(Batch {
                cmds: std::mem::take(&mut self.pending),
                gone: self.pending_gone.take(),
                of_enter: std::mem::take(&mut self.of_enter),
            });
        }
        self.of_enter = false;
        if !self.comp.out.is_empty() {
            self.s2c.push_back(self.comp.out.drain(..).collect());
        }
    }

    /// Takes one step.
    pub fn apply(&mut self, s: &Step) -> Result<(), String> {
        let r = self.step(s);
        self.flush();
        r?;
        // a drag that ended without a keyboard enter lets its injected
        // modifiers go, exactly once
        if self.dnd.injected() != 0 && !self.dnd.holds_buttons() {
            let cmds = self.dnd.release_injected();
            self.exec(cmds)?;
            self.flush();
        }
        if self.x.mapped && !self.x.held && self.dnd.outbound_deadline().is_none() {
            // P is InputOnly over the whole X screen: every X hit test
            // finds it
            return Err("P mapped after the X buttons went up, with nothing to end it".into());
        }
        Ok(())
    }

    /// The X source dropped on P or left it after its release: P has done
    /// its part (mutter hides its dnd windows at the X source's XdndDrop).
    fn p_gone_after_release(&self, what: &str) -> Result<(), String> {
        if !self.x.held && self.x.mapped {
            return Err(format!(
                "P still mapped after the X source's {what} at its release"
            ));
        }
        Ok(())
    }

    /// The end of a dispatch: a deferred cancel's X commands (with Escape
    /// first when the batch's keyboard enter carried it), and injected
    /// modifiers let go when the drag ended without an enter.
    fn finish_dispatch(&mut self, escape: bool) -> Result<(), String> {
        let now = self.now;
        let cmds = self.dnd.dispatch_done(now, escape);
        self.exec(cmds)?;
        if !self.dnd.holds_buttons() {
            let cmds = self.dnd.release_injected();
            self.exec(cmds)?;
        }
        Ok(())
    }

    fn step(&mut self, s: &Step) -> Result<(), String> {
        let now = self.now;
        match s {
            Step::Process => {
                let b = self.c2s.pop_front().unwrap();
                for c in &b.cmds {
                    // a drag the compositor runs with the button held ends by
                    // the user, a window or the X source, never because the
                    // pointer entered a window before it began: the X source
                    // would see its button let go, and its drag is lost
                    if let Cmd::DestroySource { source } = c
                        && b.of_enter
                        && self.comp.runs(*source)
                    {
                        return Err(format!(
                            "a pointer enter sent before start_drag was read ended the drag of {source:?}, which runs"
                        ));
                    }
                    self.comp.process(c)?;
                }
                if let Some(w) = b.gone {
                    self.comp.surfaces_gone(w);
                }
            }
            Step::Deliver => {
                // the escape flag belongs to the batch being delivered
                self.escape = false;
                for ev in self.s2c.pop_front().unwrap() {
                    self.deliver(ev)?;
                }
                let escape = self.escape;
                self.finish_dispatch(escape)?;
                self.escape = false;
            }
            Step::Tick => {
                self.budget.ticks -= 1;
                self.now = self.dnd.deadline().unwrap().max(self.now);
                let cmds = self.dnd.tick(self.now);
                self.exec(cmds)?;
            }
            Step::ForeignDrag => {
                self.budget.drags -= 1;
                let mimes = MIMES.iter().map(|m| (*m).to_owned()).collect();
                match self.scenario {
                    Scenario::Inbound { actions } => self.comp.foreign_drag(mimes, actions),
                    Scenario::Combined { actions } => {
                        self.comp.foreign_drag_from_foreign(mimes, actions)
                    }
                    Scenario::Outbound => unreachable!(),
                }
            }
            Step::Press => self.comp.press(),
            Step::PointerTo(surf) => {
                self.budget.pointer -= 1;
                let implicit = self.comp.button
                    && !self.comp.dragging()
                    && self.comp.pfocus == Some(Surf::Content(W1));
                self.comp.pointer_to(*surf);
                if self.scenario.outbound() && implicit && self.x.held {
                    // the implicit grab: the bridge sees the pointer leave
                    // the origin window's geometry
                    if *surf != Surf::Content(W1) && *surf != Surf::Header(W1) {
                        let cmds = self.dnd.left_origin(now);
                        self.exec(cmds)?;
                    }
                }
            }
            Step::ModalGrab => {
                self.budget.modal -= 1;
                self.comp.modal_grab();
            }
            Step::ModalEnd => self.comp.modal_end(),
            Step::Popup => {
                self.budget.popups -= 1;
                self.comp.over_a_popup();
            }
            Step::Motion => {
                self.budget.motion -= 1;
                self.comp.motion();
            }
            Step::Modifiers(u) => {
                self.budget.modifiers -= 1;
                self.comp.modifiers(*u);
            }
            Step::Release => self.comp.release(),
            Step::Escape => self.comp.escape(),
            Step::SelectionOffer => {
                self.budget.selection -= 1;
                self.comp.selection_offer();
            }
            Step::ForeignAccept(a) => {
                self.budget.foreign -= 1;
                self.comp.foreign_accept(*a);
            }
            Step::ForeignActions(a, p) => {
                self.budget.foreign -= 1;
                self.comp.foreign_actions(*a, *p);
            }
            Step::ForeignEnd(f) => {
                self.budget.foreign -= 1;
                self.comp.foreign_end(*f);
            }
            Step::XStatus(w, a, act) => {
                self.budget.x_status -= 1;
                let cmds = self.dnd.status(*w, *a, *act, now);
                self.exec(cmds)?;
            }
            Step::XFinished(w, a, act) => {
                self.budget.x_finished -= 1;
                if let Some(i) = self.x.dropped_on.iter().position(|d| d == w) {
                    self.x.dropped_on.remove(i);
                }
                let cmds = self.dnd.finished(*w, *a, *act);
                self.exec(cmds)?;
            }
            Step::WindowGone(w) => {
                self.budget.x_gone -= 1;
                self.x.gone.push(*w);
                if self.x.entered == Some(*w) {
                    // a destroyed window's session is over
                    self.x.entered = None;
                }
                self.x.dropped_on.retain(|d| d != w);
                let cmds = self.dnd.window_gone(*w, now);
                self.exec(cmds)?;
                // the bridge's destroy path: the pointer's window gone, its
                // held buttons are released unless a drag holds them
                if self.x.pointer_on == Some(*w) {
                    self.x.pointer_on = None;
                    if !self.dnd.holds_buttons() {
                        self.x_up();
                    }
                }
                // then the window's surfaces are destroyed
                self.pending_gone = Some(*w);
            }
            Step::XRequest(name, at_drop) => {
                self.budget.x_request -= 1;
                let time = if *at_drop {
                    self.x.drop_times.last().copied().unwrap_or(1)
                } else {
                    7
                };
                self.next_key += 1;
                let (serve, cmds) = self.dnd.request(time, name, self.next_key);
                for c in &cmds {
                    if let Cmd::Receive { offer, .. } = c {
                        self.x.transfers.push(*offer);
                    }
                }
                if matches!(serve, super::Serve::Receive(_))
                    != cmds.iter().any(|c| matches!(c, Cmd::Receive { .. }))
                {
                    return Err(format!("serve {serve:?} with {cmds:?}"));
                }
                self.pending.extend(cmds);
            }
            Step::TransferDone => {
                if !self.x.transfers.is_empty() {
                    let offer = self.x.transfers.remove(0);
                    let cmds = self.dnd.transfer_done(offer, now);
                    self.exec(cmds)?;
                } else if !self.x.send_keys.is_empty() {
                    let send = self.x.send_keys.remove(0);
                    let cmds = self.dnd.source_send_done(send, now);
                    self.exec(cmds)?;
                }
            }
            Step::XOwner => {
                if self.x.owned > 0 {
                    // a new drag: the X source's last one is over for it,
                    // and nothing of it is owed any more (an XdndFinished
                    // for it would reach the new drag)
                    self.x.p_session = false;
                    self.x.p_drops = 0;
                    self.x.p_owed = false;
                    self.x.send_keys.clear();
                }
                self.x.src_ended = false;
                self.x.escape = false;
                self.x.w_drop = false;
                self.x.w_end = None;
                self.x.deleted = false;
                self.x.sel = Sel::Xs;
                self.x.xs_active = true;
                self.x.owned += 1;
                self.x.moved_on = false;
                let held = self.held();
                let cmds = self.dnd.selection_owner(Some(XS), held);
                self.exec(cmds)?;
                if held.is_some() && !self.dnd.armed() {
                    // mutter starts a drag at every such notify
                    return Err("an X drag with a press held on a shown window not armed".into());
                }
            }
            Step::OwnerLost => {
                self.budget.owner_lost -= 1;
                self.x.sel = Sel::Nobody;
                self.x.xs_active = false;
                self.x.p_session = false;
                // nothing is owed to a source that gave its selection up
                self.x.p_drops = 0;
                self.x.p_owed = false;
                self.x.send_keys.clear();
                let cmds = self.dnd.selection_owner(None, self.held());
                self.exec(cmds)?;
            }
            Step::PEnter => {
                self.budget.p_msgs -= 1;
                self.x.p_session = true;
                self.x.p_entered = true;
                let cmds = self.dnd.p_enter(XS, 5, x_types(self.x.owned, true));
                self.exec(cmds)?;
            }
            Step::PPosition => {
                self.budget.p_msgs -= 1;
                let cmds = self.dnd.p_position(XS, now);
                self.exec(cmds)?;
            }
            Step::PLeave => {
                self.budget.p_msgs -= 1;
                self.x.p_session = false;
                let cmds = self.dnd.p_leave(XS, now);
                self.exec(cmds)?;
                self.p_gone_after_release("leave")?;
            }
            Step::PDrop => {
                self.budget.p_msgs -= 1;
                if self.x.escape {
                    return Err("XdndDrop on P after KeyEscape".into());
                }
                self.x.p_session = false;
                // owed the Wayland target's end: it came before the end, or
                // within X_DROP_WAIT after
                self.x.p_owed = self.x.p_drops == 0
                    && self.x.sel == Sel::Xs
                    && self.x.w_drop
                    && self.x.w_end.is_none_or(|(_, at)| now < at + X_DROP_WAIT);
                self.x.p_drops += 1;
                let cmds = self.dnd.p_drop(XS, now);
                self.exec(cmds)?;
                self.p_gone_after_release("drop")?;
            }
            Step::TypesFetched => {
                let (fetch, n) = self.x.fetches.remove(0);
                let cmds = self.dnd.types_fetched(fetch, x_types(n, false));
                self.exec(cmds)?;
            }
            Step::ObsStatus(a, act) => {
                self.budget.observed -= 1;
                let b = match self.comp.under {
                    Surf::Content(w) => w,
                    _ => W2,
                };
                let cmds = self.dnd.observed_status(b, XS, *a, *act);
                self.exec(cmds)?;
            }
            Step::ObsFinished(a, act) => {
                self.budget.observed -= 1;
                let b = match self.comp.under {
                    Surf::Content(w) => w,
                    _ => W2,
                };
                let cmds = self.dnd.observed_finished(b, XS, *a, *act, 5, now);
                self.exec(cmds)?;
            }
        }
        Ok(())
    }

    /// Lets everything settle with no more input from outside: requests
    /// processed, events delivered, the user's button let go, a foreign
    /// target that took a drop ending it, and the bridge's timeouts.
    pub fn settle(&mut self) -> Result<(), String> {
        for _ in 0..2000 {
            if !self.c2s.is_empty() {
                self.apply(&Step::Process)?;
            } else if !self.s2c.is_empty() {
                self.apply(&Step::Deliver)?;
            } else if self.comp.modal {
                // the user lets go during the shell grab, which ends
                self.comp.button = false;
                self.comp.modal_end();
                self.flush();
            } else if self.comp.dragging() || self.comp.button {
                self.comp.release();
                self.flush();
            } else if self.comp.foreign_end(true) {
                self.flush();
            } else if !self.x.fetches.is_empty() {
                self.apply(&Step::TypesFetched)?;
            } else if !self.x.transfers.is_empty() || !self.x.send_keys.is_empty() {
                self.apply(&Step::TransferDone)?;
            } else if let Some(t) = self.dnd.deadline() {
                self.now = t.max(self.now);
                let cmds = self.dnd.tick(self.now);
                self.exec(cmds)?;
                if self.dnd.injected() != 0 && !self.dnd.holds_buttons() {
                    let cmds = self.dnd.release_injected();
                    self.exec(cmds)?;
                }
                self.flush();
            } else if self.dnd.holds_buttons() && self.comp.pfocus.is_none() {
                // the user comes back to a shown window: the pointer enters
                // it (until then an X drag whose start the compositor never
                // took keeps the X buttons down: nothing tells the bridge)
                let Some(s) = [Surf::Content(W2), Surf::Content(W1)]
                    .into_iter()
                    .find(|s| self.comp.alive(*s))
                else {
                    return Ok(());
                };
                self.comp.pointer_to(s);
                self.flush();
            } else {
                return Ok(());
            }
        }
        Err("no rest after 2000 steps".into())
    }

    /// The bridge pressed Escape in X for a cancel.
    pub fn escape_pressed(&self) -> bool {
        self.x.escape
    }

    /// What must hold once everything settled.
    pub fn check_rest(&self) -> Result<(), String> {
        // an offer kept for the compositor's sake goes at the next enter
        let left = self.comp.leftovers(&self.dnd.parked_offers());
        if !left.is_empty() {
            return Err(left.join("; "));
        }
        if !self.dnd.idle() {
            return Err(format!("the bridge is not idle: {:?}", self.dnd));
        }
        if self.dnd.owns_selection() != (self.x.sel == Sel::D) {
            return Err(format!(
                "the bridge thinks D owns XdndSelection: {}, but its owner is {:?}",
                self.dnd.owns_selection(),
                self.x.sel
            ));
        }
        if let Some(w) = self.x.entered {
            return Err(format!("XDND session with {w:#x} never ended"));
        }
        if self.x.held {
            return Err("X buttons left down".into());
        }
        if self.dnd.injected() != 0 {
            return Err(format!(
                "the bridge left modifiers injected in X: {:#x}",
                self.dnd.injected()
            ));
        }
        if self.x.keys_down != 0 {
            return Err(format!(
                "the bridge left X keys down: {:#x}",
                self.x.keys_down
            ));
        }
        if self.x.mapped {
            return Err("P left mapped".into());
        }
        if self.x.p_drops != 0 {
            return Err("a drop on P never answered".into());
        }
        Ok(())
    }
}

/// Which side of the world a step touches. Steps of the bridge's side
/// (it reads an event or an X message, or its clock moves) and steps of the
/// compositor's side (it processes a request, or the user acts on it) touch
/// disjoint state and only append to the queues the other side pops from,
/// so a bridge step and a compositor step commute, and enabling one never
/// disables the other: the two orders reach the same state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Bridge,
    Comp,
    Both,
}

impl World {
    fn side(&self, s: &Step) -> Side {
        match s {
            Step::Process
            | Step::ForeignDrag
            | Step::Press
            | Step::Motion
            | Step::Modifiers(_)
            | Step::Release
            | Step::Escape
            | Step::ModalGrab
            | Step::ModalEnd
            | Step::Popup
            | Step::SelectionOffer
            | Step::ForeignAccept(_)
            | Step::ForeignActions(..)
            | Step::ForeignEnd(_) => Side::Comp,
            // before the drag the bridge sees the pointer leave the origin
            Step::PointerTo(_) if self.scenario.outbound() => Side::Both,
            Step::PointerTo(_) => Side::Comp,
            // these read the compositor's button and pointer
            Step::XOwner | Step::OwnerLost | Step::ObsStatus(..) | Step::ObsFinished(..) => {
                Side::Both
            }
            Step::Deliver
            | Step::Tick
            | Step::XStatus(..)
            | Step::XFinished(..)
            | Step::WindowGone(_)
            | Step::XRequest(..)
            | Step::TransferDone
            | Step::PEnter
            | Step::PPosition
            | Step::PLeave
            | Step::PDrop
            | Step::TypesFetched => Side::Bridge,
        }
    }

    fn independent(&self, a: &Step, b: &Step) -> bool {
        matches!(
            (self.side(a), self.side(b)),
            (Side::Bridge, Side::Comp) | (Side::Comp, Side::Bridge)
        )
    }
}

/// Explores every order of `start`'s steps, depth first with sleep sets
/// (Godefroid's partial-order reduction: of two orders of commuting steps
/// only one is followed, which keeps every reachable state) and each state
/// once per sleep set, checking every request when the compositor processes
/// it and, from every state, the state the world settles in. Returns the
/// number of states seen, or the first failure and the steps that led to
/// it.
pub fn explore(start: World, limit: usize) -> Result<usize, String> {
    // a state, and the sleep set it was explored with
    let mut seen: HashMap<u64, Vec<Step>> = HashMap::new();
    let mut settled: HashSet<u64> = HashSet::new();
    let mut stack: Vec<(World, Vec<Step>, Vec<Step>)> = vec![(start, Vec::new(), Vec::new())];
    while let Some((w, path, mut sleep)) = stack.pop() {
        let key = w.fingerprint();
        match seen.get_mut(&key) {
            Some(old) => {
                if old.iter().all(|s| sleep.contains(s)) {
                    continue;
                }
                // explored before with steps asleep that are awake now
                old.retain(|s| sleep.contains(s));
                sleep.clone_from(old);
            }
            None => {
                seen.insert(key, sleep.clone());
            }
        }
        if seen.len() > limit {
            return Err(format!(
                "more than {limit} states: raise the limit or lower the budget"
            ));
        }
        if settled.insert(key) {
            let mut rest = w.clone();
            if let Err(e) = rest.settle().and_then(|()| rest.check_rest()) {
                return Err(format!("{e}\n  after {path:?}, then settling"));
            }
        }
        let steps: Vec<Step> = w
            .steps()
            .into_iter()
            .filter(|s| !sleep.contains(s))
            .collect();
        let mut done: Vec<Step> = sleep.clone();
        let mut children = Vec::new();
        for s in steps {
            let mut next = w.clone();
            let mut p = path.clone();
            p.push(s.clone());
            if let Err(e) = next.apply(&s) {
                return Err(format!("{e}\n  after {p:?}"));
            }
            let child_sleep: Vec<Step> = done
                .iter()
                .filter(|u| w.independent(u, &s))
                .cloned()
                .collect();
            children.push((next, p, child_sleep));
            done.push(s);
        }
        // the first step is explored first
        stack.extend(children.into_iter().rev());
    }
    Ok(seen.len())
}

/// `walks` random paths of `start`, up to `len` steps each, chosen with a
/// fixed seed (xorshift): deeper and with larger budgets than [`explore`]
/// can afford, each request checked when processed and every path's
/// settled state checked. Returns the steps taken.
pub fn random_walks(start: &World, seed: u64, walks: usize, len: usize) -> Result<usize, String> {
    let mut x = seed | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut total = 0;
    for _ in 0..walks {
        let mut w = start.clone();
        let mut path = Vec::new();
        for _ in 0..len {
            let steps = w.steps();
            if steps.is_empty() {
                break;
            }
            let s = steps[(next() % steps.len() as u64) as usize].clone();
            path.push(s.clone());
            w.apply(&s).map_err(|e| format!("{e}\n  after {path:?}"))?;
            total += 1;
        }
        w.settle()
            .and_then(|()| w.check_rest())
            .map_err(|e| format!("{e}\n  after {path:?}, then settling"))?;
    }
    Ok(total)
}
