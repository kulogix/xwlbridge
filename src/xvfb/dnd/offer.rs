//! Every `wl_data_offer` the compositor gives the bridge, and the only way
//! the bridge makes requests on one.
//!
//! The compositor answers a wrong request on an offer with a protocol error,
//! which closes the connection, and under `-showwindows` one connection
//! carries every shown window. So each request is checked here against
//! wayland.xml and against what mutter 50.1 checks
//! (`meta-wayland-data-offer.c`), whichever is stricter, before it becomes a
//! [`Cmd`]:
//!
//! - `accept(serial, mime)`: a drag-and-drop offer that is neither dropped
//!   nor finished; `mime` one of its types that the request can carry, or
//!   none; the serial of its `enter`.
//! - `set_actions(actions, preferred)`: a drag-and-drop offer that is not
//!   finished (wayland.xml: "only on drag-and-drop offers"); `actions` only
//!   copy, move and ask (`invalid_action_mask`); `preferred` none or one of
//!   them (`invalid_action`), and one the source offers ("If the preferred
//!   action is not in the wl_data_offer.source_actions mask, an error will be
//!   raised"). After the drop only the last one before `finish` (below).
//! - `receive(mime, fd)`: a drag-and-drop offer that is not finished, one of
//!   its types, short enough for the request.
//! - `finish()`: only through [`Offers::finalize`]: a drag-and-drop offer
//!   (`invalid_finish` for a selection), dropped, whose last `accept` named a
//!   type ("premature finish request" otherwise: mutter's `offer->accepted`
//!   is the last accept), and whose last `set_actions` is `(a, a)` with `a`
//!   copy or move and offered by the source. With the mask `a` alone and `a`
//!   preferred, the compositor's action is `a` whatever the user's modifiers
//!   (`data_offer_choose_action`: the available actions are `a` only, and a
//!   user action of "ask" after the drop is skipped), so "offer finished with
//!   an invalid action" (none or ask) cannot happen, also when a request the
//!   bridge made before the drop reaches the compositor only after it. The
//!   offer is destroyed right after (wayland.xml: no other request after
//!   `finish`).
//! - `destroy()`: once, and never while the compositor may still read the
//!   offer: mutter 50.1 keeps a plain pointer to a drag's current offer
//!   (`meta_wayland_data_source_set_current_offer`), clears it when the drag
//!   moves on (`meta_wayland_drag_grab_set_focus`) but not when the surface
//!   under the drag is destroyed (`on_drag_focus_destroyed` only sends
//!   leave), and `destroy_data_offer` clears it only for a source that is no
//!   longer the drag's; the next modifier change then reads the freed offer
//!   (`meta_wayland_data_source_set_user_action`). So an offer whose leave
//!   came from the bridge destroying the surface under it is kept
//!   ([`Offers::park`]) until the compositor let go of it: the next enter
//!   (the focus change that made it cleared the pointer first), or its
//!   source destroyed.
//!
//! A selection offer is destroyed at once: while `-clipboard`'s relay runs,
//! the clipboard is mutter's and Xwayland's business, not the reverse
//! connection's.

use std::collections::BTreeMap;

use super::tables::{accept_mime, type_ok};
use super::{ALL, COPY, Cmd, MOVE, NONE, OfferId};
use crate::util::wire;

/// What an offer is for, which its `data_offer` event does not say: the
/// `enter` or `selection` event that names it next does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Introduced, not named by an enter or a selection yet.
    New,
    /// The offer of a drag over one of the bridge's surfaces, entered with
    /// this serial.
    Dnd { serial: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Offer {
    /// Its mime types, from its `offer` events.
    pub mimes: Vec<String>,
    /// The source's actions (`source_actions`).
    pub source_actions: u32,
    /// The compositor's last chosen action (`action`).
    pub action: u32,
    pub kind: Kind,
    /// The last `accept` made: the type, or `None` for none (or none made).
    accepted: Option<String>,
    /// The last `set_actions` made.
    actions: Option<(u32, u32)>,
    /// `wl_data_device.drop` came for it.
    dropped: bool,
    /// Kept for the compositor's sake, nothing requested on it any more
    /// ([`Offers::park`]).
    parked: bool,
}

impl Offer {
    /// The last `set_actions` made, (dnd_actions, preferred); (none, none)
    /// before any, as mutter's offer starts (nothing is available then).
    pub fn actions_set(&self) -> (u32, u32) {
        self.actions.unwrap_or((NONE, NONE))
    }
}

/// The live offers: introduced and not destroyed yet.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Offers {
    live: BTreeMap<OfferId, Offer>,
}

/// A mask holds only the three actions, and a preferred action is none or
/// one of them, in the mask.
fn actions_valid(actions: u32, preferred: u32) -> bool {
    actions & !ALL == 0
        && (preferred == NONE || (preferred.count_ones() == 1 && preferred & actions == preferred))
}

impl Offers {
    pub fn get(&self, id: OfferId) -> Option<&Offer> {
        self.live.get(&id)
    }

    /// No offer is held (offers kept for the compositor's sake aside).
    pub fn is_empty(&self) -> bool {
        self.live.values().all(|o| o.parked)
    }

    /// `wl_data_device.data_offer`: a new offer. An id still live is the
    /// compositor reusing it after the bridge's destroy, which it does only
    /// once the bridge's destroy reached it; the old entry is gone by then.
    pub fn introduce(&mut self, id: OfferId) {
        self.live.insert(
            id,
            Offer {
                mimes: Vec::new(),
                source_actions: NONE,
                action: NONE,
                kind: Kind::New,
                accepted: None,
                actions: None,
                dropped: false,
                parked: false,
            },
        );
    }

    /// `wl_data_offer.offer`: one of its types. The compositor sends them
    /// right after `data_offer` only; a name that cannot travel is kept out
    /// (it is never accepted or received).
    pub fn mime(&mut self, id: OfferId, mime: String) {
        if let Some(o) = self.live.get_mut(&id)
            && type_ok(&mime)
            && !o.mimes.contains(&mime)
            && o.mimes.len() < super::tables::MAX_TYPES
        {
            o.mimes.push(mime);
        }
    }

    /// `wl_data_offer.source_actions`.
    pub fn source_actions(&mut self, id: OfferId, actions: u32) {
        if let Some(o) = self.live.get_mut(&id) {
            o.source_actions = actions & ALL;
        }
    }

    /// `wl_data_offer.action`.
    pub fn action(&mut self, id: OfferId, action: u32) {
        if let Some(o) = self.live.get_mut(&id) {
            o.action = action & ALL;
        }
    }

    /// The offer named by `wl_data_device.enter`; false for an unknown one.
    pub fn entered(&mut self, id: OfferId, serial: u32) -> bool {
        match self.live.get_mut(&id) {
            Some(o) if o.kind == Kind::New => {
                o.kind = Kind::Dnd { serial };
                true
            }
            _ => false,
        }
    }

    /// `wl_data_device.drop` for the offer.
    pub fn dropped(&mut self, id: OfferId) {
        if let Some(o) = self.live.get_mut(&id)
            && matches!(o.kind, Kind::Dnd { .. })
        {
            o.dropped = true;
        }
    }

    /// Whether the last accept named a type.
    pub fn accepted(&self, id: OfferId) -> bool {
        self.live.get(&id).is_some_and(|o| o.accepted.is_some())
    }

    /// `accept`: `mime` (one of the offer's types, or none). Nothing when it
    /// is what the last accept said already, or when the offer cannot take
    /// it (see the module's rules).
    pub fn accept(&mut self, id: OfferId, mime: Option<&str>, out: &mut Vec<Cmd>) {
        let Some(o) = self.live.get_mut(&id) else {
            return;
        };
        let Kind::Dnd { serial } = o.kind else {
            return;
        };
        if o.dropped || o.parked || o.accepted.as_deref() == mime {
            return;
        }
        if let Some(m) = mime
            && !(o.mimes.iter().any(|t| t == m) && wire::ident(m, wire::ACCEPT).is_some())
        {
            return;
        }
        o.accepted = mime.map(str::to_owned);
        out.push(Cmd::Accept {
            offer: id,
            serial,
            mime: o.accepted.clone(),
        });
    }

    /// `accept` with the offer's first type that can be accepted, or none.
    pub fn accept_any(&mut self, id: OfferId, out: &mut Vec<Cmd>) {
        let mime = self
            .live
            .get(&id)
            .and_then(|o| accept_mime(&o.mimes))
            .map(str::to_owned);
        self.accept(id, mime.as_deref(), out);
    }

    /// `set_actions` before the drop. Nothing when it is what the last one
    /// said, or when it would not be valid.
    pub fn set_actions(&mut self, id: OfferId, actions: u32, preferred: u32, out: &mut Vec<Cmd>) {
        let Some(o) = self.live.get_mut(&id) else {
            return;
        };
        if !matches!(o.kind, Kind::Dnd { .. }) || o.dropped || o.parked {
            return;
        }
        Self::set(id, o, actions, preferred, out);
    }

    fn set(id: OfferId, o: &mut Offer, actions: u32, preferred: u32, out: &mut Vec<Cmd>) -> bool {
        if !actions_valid(actions, preferred)
            || (preferred != NONE && o.source_actions & preferred == 0)
        {
            return false;
        }
        if o.actions != Some((actions, preferred)) {
            o.actions = Some((actions, preferred));
            out.push(Cmd::SetActions {
                offer: id,
                actions,
                preferred,
            });
        }
        true
    }

    /// `receive(mime, fd)` for request `request` (the bridge's key for the
    /// pipe); false when the offer cannot serve it.
    pub fn receive(&mut self, id: OfferId, mime: &str, request: u64, out: &mut Vec<Cmd>) -> bool {
        let Some(o) = self.live.get(&id) else {
            return false;
        };
        if !matches!(o.kind, Kind::Dnd { .. })
            || o.parked
            || !o.mimes.iter().any(|t| t == mime)
            || wire::ident(mime, wire::RECEIVE).is_none()
        {
            return false;
        }
        out.push(Cmd::Receive {
            offer: id,
            mime: mime.to_owned(),
            request,
        });
        true
    }

    /// Ends a dropped offer with action `action`: `set_actions(action,
    /// action)` (unless that is the last one made), `finish` and `destroy`,
    /// when that is valid; else `destroy` alone, which tells the source the
    /// drop did not happen (`cancelled`). Whether it finished.
    pub fn finalize(&mut self, id: OfferId, action: u32, out: &mut Vec<Cmd>) -> bool {
        let Some(o) = self.live.get_mut(&id) else {
            return false;
        };
        let ok = matches!(o.kind, Kind::Dnd { .. })
            && o.dropped
            && o.accepted.is_some()
            && (action == COPY || action == MOVE)
            && Self::set(id, o, action, action, out);
        if ok {
            out.push(Cmd::Finish { offer: id });
        }
        self.destroy(id, out);
        ok
    }

    /// `destroy`, once.
    pub fn destroy(&mut self, id: OfferId, out: &mut Vec<Cmd>) {
        if self.live.remove(&id).is_some() {
            out.push(Cmd::DestroyOffer { offer: id });
        }
    }

    /// Destroys every offer that is still only introduced, except `keep`:
    /// an offer that no enter or selection named.
    pub fn destroy_new(&mut self, keep: Option<OfferId>, out: &mut Vec<Cmd>) {
        let stale: Vec<OfferId> = self
            .live
            .iter()
            .filter(|(id, o)| o.kind == Kind::New && Some(**id) != keep)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.destroy(id, out);
        }
    }

    /// Keeps `id` (still live) without making any request on it: its leave
    /// came because the bridge destroyed the surface under the drag, and the
    /// compositor still points to it as the drag's current offer (see the
    /// module's `destroy` rule). [`Offers::release_parked`] destroys it.
    pub fn park(&mut self, id: OfferId) {
        if let Some(o) = self.live.get_mut(&id) {
            o.parked = true;
        }
    }

    /// Destroys the kept offers: the compositor let go of them (it entered
    /// a surface since, which clears its pointer first).
    pub fn release_parked(&mut self, out: &mut Vec<Cmd>) {
        let ids: Vec<OfferId> = self
            .live
            .iter()
            .filter(|(_, o)| o.parked)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.destroy(id, out);
        }
    }

    /// The offers kept for the compositor's sake.
    #[cfg(test)]
    pub fn parked(&self) -> Vec<OfferId> {
        self.live
            .iter()
            .filter(|(_, o)| o.parked)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Destroys every live offer that is no longer the compositor's current
    /// one for sure: not `keep` (the one under the pointer), not kept, and
    /// named by an enter or a selection (one only introduced may be the
    /// offer of an enter still to come).
    pub fn destroy_settled(&mut self, keep: Option<OfferId>, out: &mut Vec<Cmd>) {
        let ids: Vec<OfferId> = self
            .live
            .iter()
            .filter(|(id, o)| Some(**id) != keep && !o.parked && o.kind != Kind::New)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.destroy(id, out);
        }
    }
}

/// The action a dropped offer ends with, from what its X drop target said:
/// its last `XdndStatus` action when that was copy or move (what mutter's own
/// bridge makes the source's action, `meta_xwayland_dnd_handle_client_message`);
/// for "ask" (the target asked its user after the drop) the action its
/// `XdndFinished` reports performed (version 5), else copy, which deletes
/// nothing. `None` when the result is not one the source offers: the drop is
/// then cancelled rather than reported as an action the source did not
/// allow.
pub fn final_action(status: u32, performed: u32, source_actions: u32) -> Option<u32> {
    let f = match status {
        COPY | MOVE => status,
        _ if performed == COPY || performed == MOVE => performed,
        _ => COPY,
    };
    (source_actions & f != 0).then_some(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xvfb::dnd::ASK;

    fn offer(offers: &mut Offers, id: u32, mimes: &[&str], source: u32) -> OfferId {
        let id = OfferId(id);
        offers.introduce(id);
        for m in mimes {
            offers.mime(id, (*m).to_owned());
        }
        offers.source_actions(id, source);
        id
    }

    #[test]
    fn nothing_is_requested_on_an_offer_no_enter_named() {
        let mut o = Offers::default();
        let id = offer(&mut o, 1, &["a/b"], ALL);
        let mut out = Vec::new();
        o.accept(id, Some("a/b"), &mut out);
        o.set_actions(id, ALL, COPY, &mut out);
        assert!(!o.receive(id, "a/b", 1, &mut out));
        assert!(!o.finalize(id, COPY, &mut out));
        assert_eq!(out, vec![Cmd::DestroyOffer { offer: id }]);
        assert!(o.is_empty());
    }

    #[test]
    fn accept_names_an_offered_type_and_is_not_repeated() {
        let mut o = Offers::default();
        let id = offer(&mut o, 1, &["a/b", "c/d"], ALL);
        assert!(o.entered(id, 77));
        let mut out = Vec::new();
        o.accept(id, Some("x/y"), &mut out);
        o.accept(id, None, &mut out); // none is what it is already
        o.accept(id, Some("c/d"), &mut out);
        o.accept(id, Some("c/d"), &mut out);
        o.accept_any(id, &mut out);
        o.accept(id, None, &mut out);
        assert_eq!(
            out,
            vec![
                Cmd::Accept {
                    offer: id,
                    serial: 77,
                    mime: Some("c/d".into())
                },
                Cmd::Accept {
                    offer: id,
                    serial: 77,
                    mime: Some("a/b".into())
                },
                Cmd::Accept {
                    offer: id,
                    serial: 77,
                    mime: None
                },
            ]
        );
    }

    #[test]
    fn set_actions_takes_only_valid_masks_and_offered_preferences() {
        let mut o = Offers::default();
        let id = offer(&mut o, 1, &["a/b"], COPY | MOVE);
        o.entered(id, 1);
        let mut out = Vec::new();
        o.set_actions(id, 8, 0, &mut out); // invalid_action_mask
        o.set_actions(id, COPY, MOVE, &mut out); // not in the mask
        o.set_actions(id, ALL, COPY | MOVE, &mut out); // two actions
        o.set_actions(id, ALL, ASK, &mut out); // not the source's
        assert!(out.is_empty());
        o.set_actions(id, ALL, MOVE, &mut out);
        o.set_actions(id, ALL, MOVE, &mut out);
        o.set_actions(id, COPY | MOVE, 0, &mut out);
        assert_eq!(
            out,
            vec![
                Cmd::SetActions {
                    offer: id,
                    actions: ALL,
                    preferred: MOVE
                },
                Cmd::SetActions {
                    offer: id,
                    actions: COPY | MOVE,
                    preferred: 0
                },
            ]
        );
    }

    #[test]
    fn finish_needs_the_drop_an_accepted_type_and_a_final_action_of_the_source() {
        for (dropped, accepted, action, source, want) in [
            (false, true, COPY, ALL, false),
            (true, false, COPY, ALL, false),
            (true, true, ASK, ALL, false),
            (true, true, NONE, ALL, false),
            (true, true, MOVE, COPY, false),
            (true, true, COPY, ALL, true),
            (true, true, MOVE, MOVE, true),
        ] {
            let mut o = Offers::default();
            let id = offer(&mut o, 1, &["a/b"], source);
            o.entered(id, 1);
            let mut out = Vec::new();
            if accepted {
                o.accept(id, Some("a/b"), &mut out);
            }
            if dropped {
                o.dropped(id);
            }
            out.clear();
            let done = o.finalize(id, action, &mut out);
            assert_eq!(done, want, "{dropped} {accepted} {action} {source}");
            let mut expect = Vec::new();
            if want {
                expect.push(Cmd::SetActions {
                    offer: id,
                    actions: action,
                    preferred: action,
                });
                expect.push(Cmd::Finish { offer: id });
            }
            expect.push(Cmd::DestroyOffer { offer: id });
            assert_eq!(out, expect);
            // and nothing after that
            out.clear();
            o.accept(id, None, &mut out);
            o.destroy(id, &mut out);
            assert!(out.is_empty());
        }
    }

    #[test]
    fn after_the_drop_no_accept_and_no_set_actions_but_the_last() {
        let mut o = Offers::default();
        let id = offer(&mut o, 1, &["a/b"], ALL);
        o.entered(id, 1);
        let mut out = Vec::new();
        o.accept(id, Some("a/b"), &mut out);
        o.set_actions(id, COPY, COPY, &mut out);
        o.dropped(id);
        out.clear();
        o.accept(id, None, &mut out);
        o.set_actions(id, ALL, 0, &mut out);
        assert!(out.is_empty());
        // the last set_actions is (copy, copy) already: not made again
        assert!(o.finalize(id, COPY, &mut out));
        assert_eq!(
            out,
            vec![Cmd::Finish { offer: id }, Cmd::DestroyOffer { offer: id }]
        );
    }

    #[test]
    fn types_that_cannot_travel_are_never_named() {
        let mut o = Offers::default();
        let id = OfferId(1);
        o.introduce(id);
        let fits_offer = "o".repeat(wire::ACCEPT + 1);
        o.mime(id, fits_offer.clone());
        o.mime(id, "x\u{1}y".into());
        o.entered(id, 1);
        let mut out = Vec::new();
        o.accept(id, Some(&fits_offer), &mut out);
        o.accept_any(id, &mut out);
        assert!(out.is_empty(), "too long for accept");
        assert!(
            o.receive(id, &fits_offer, 1, &mut out),
            "receive carries it"
        );
        assert!(!o.receive(id, "x\u{1}y", 2, &mut out));
    }

    #[test]
    fn the_final_action_is_the_targets_or_what_it_performed_after_asking() {
        assert_eq!(
            final_action(COPY, MOVE, ALL),
            Some(COPY),
            "the status decides"
        );
        assert_eq!(final_action(MOVE, NONE, ALL), Some(MOVE));
        assert_eq!(final_action(ASK, MOVE, ALL), Some(MOVE));
        assert_eq!(final_action(ASK, NONE, ALL), Some(COPY));
        assert_eq!(final_action(ASK, ASK, ALL), Some(COPY));
        assert_eq!(final_action(NONE, NONE, ALL), Some(COPY));
        assert_eq!(final_action(MOVE, NONE, COPY), None, "not the source's");
        assert_eq!(final_action(COPY, NONE, MOVE | ASK), None);
    }
}
