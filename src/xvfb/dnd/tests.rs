//! The machines' behaviour, step by step against what mutter's own bridge
//! does (`meta-xwayland-dnd.c`), and the exhaustive exploration of every
//! event order against the compositor model (`model.rs`).

use super::codec::XAction;
use super::inbound::{FINISH_TIMEOUT, MAX_FINISHING, STATUS_WAIT};
use super::model::{self, Budget, D, Scenario, W1, W2, W2_PROXY, World, XS};
use super::outbound::{CANCEL_WAIT, PROBE_WAIT, X_DROP_WAIT};
use super::*;

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

fn w1() -> XTarget {
    XTarget {
        window: W1,
        dest: W1,
        version: 5,
    }
}

fn w2() -> XTarget {
    XTarget {
        window: W2,
        dest: W2_PROXY,
        version: 4,
    }
}

fn target_of(w: XWindow) -> Option<XTarget> {
    match w {
        W1 => Some(w1()),
        W2 => Some(w2()),
        _ => None,
    }
}

const OFFER: OfferId = OfferId(0xff00_0001);

/// An offer as mutter makes it for a drag entering a surface:
/// `data_offer`, its types, `action` (none yet), `source_actions`.
fn offered(dnd: &mut Dnd, id: OfferId, mimes: &[&str], source: u32) {
    dnd.data_offer(id);
    for m in mimes {
        dnd.offer_mime(id, (*m).to_owned());
    }
    dnd.offer_action(id, NONE, 0);
    dnd.offer_source_actions(id, source);
}

/// An enter of a shown window's content (`None`: a surface that is no
/// shown window's).
fn enter(dnd: &mut Dnd, id: OfferId, window: Option<XWindow>, now: Millis) -> Vec<Cmd> {
    enter_on(dnd, id, window, true, now)
}

/// An enter of a shown window's content or (`content` false) its header.
fn enter_on(
    dnd: &mut Dnd,
    id: OfferId,
    window: Option<XWindow>,
    content: bool,
    now: Millis,
) -> Vec<Cmd> {
    dnd.enter(
        Enter {
            serial: 42,
            offer: Some(id),
            window,
            content,
            destroyed: false,
            root: (100, 50),
            time: 1000,
        },
        now,
        target_of,
    )
}

fn accept(mime: &str) -> Cmd {
    Cmd::Accept {
        offer: OFFER,
        serial: 42,
        mime: Some(mime.to_owned()),
    }
}

fn set(actions: u32, preferred: u32) -> Cmd {
    Cmd::SetActions {
        offer: OFFER,
        actions,
        preferred,
    }
}

const URIS: &str = "text/uri-list";
const UTF8: &str = "text/plain;charset=utf-8";

/// Nautilus' file over a GTK 3 window: the window raised in X, XdndEnter
/// with the types verbatim, positions one at a time asking for the
/// compositor's choice, the target's status as accept, the drop, and finish
/// with the target's action once the target says it is done. D keeps
/// XdndSelection, as mutter keeps its own.
#[test]
fn a_wayland_drag_over_a_shown_window_speaks_xdnd_as_mutter_does() {
    let mut dnd = Dnd::new(D, false);
    let mimes = [URIS, UTF8, "text/plain", "text/x-moz-url"];
    offered(&mut dnd, OFFER, &mimes, COPY | MOVE);
    assert_eq!(
        enter(&mut dnd, OFFER, Some(W1), 0),
        vec![
            Cmd::OwnSelection,
            Cmd::RaiseWindow { window: W1 },
            Cmd::SendEnter {
                to: w1(),
                types: strings(&mimes)
            },
            set(COPY | MOVE, NONE),
            Cmd::SendPosition {
                to: w1(),
                root: (100, 50),
                time: 1000,
                action: XAction::Copy
            },
        ]
    );
    // the compositor's choice arrives (what was asked already); a motion
    // waits for the status
    assert!(dnd.offer_action(OFFER, COPY, 1).is_empty());
    assert!(dnd.motion((101, 51), 1010, 5).is_empty());
    assert!(dnd.motion((102, 52), 1020, 6).is_empty());
    assert_eq!(
        dnd.status(W1, true, XAction::Copy, 7),
        vec![
            accept(URIS),
            set(COPY | MOVE, COPY),
            Cmd::SendPosition {
                to: w1(),
                root: (102, 52),
                time: 1020,
                action: XAction::Copy
            },
        ]
    );
    // the same answer again changes nothing on the Wayland side
    assert!(dnd.status(W1, true, XAction::Copy, 8).is_empty());
    assert_eq!(
        dnd.drop(777, 9),
        vec![Cmd::SendDrop {
            to: w1(),
            time: 777
        }]
    );
    // mutter sends leave after the drop: the dropped offer stays
    assert!(dnd.leave().is_empty());
    // the target converts with the drop time
    let (serve, cmds) = dnd.request(777, "UTF8_STRING", 1);
    assert_eq!(serve, Serve::Receive(UTF8.into()));
    assert_eq!(
        cmds,
        vec![Cmd::Receive {
            offer: OFFER,
            mime: UTF8.into(),
            request: 1
        }]
    );
    assert!(dnd.transfer_done(OFFER, 20).is_empty());
    assert_eq!(
        dnd.finished(W1, true, XAction::Copy),
        vec![
            set(COPY, COPY),
            Cmd::Finish { offer: OFFER },
            Cmd::DestroyOffer { offer: OFFER },
        ]
    );
    assert!(dnd.idle());
    assert!(dnd.owns_selection());
    // the next drag over a shown window does not take it again
    let second = OfferId(0xff00_0002);
    offered(&mut dnd, second, &[URIS], COPY);
    let cmds = enter(&mut dnd, second, Some(W2), 30);
    assert_eq!(cmds[0], Cmd::RaiseWindow { window: W2 }, "{cmds:?}");
    assert!(!cmds.contains(&Cmd::OwnSelection));
}

#[test]
fn a_target_with_a_proxy_and_version_4_is_spoken_to_through_it() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], COPY);
    let cmds = enter(&mut dnd, OFFER, Some(W2), 0);
    assert!(cmds.contains(&Cmd::SendEnter {
        to: w2(),
        types: strings(&[URIS])
    }));
    dnd.status(W2, true, XAction::Copy, 1);
    dnd.drop(5, 2);
    // below version 5 a finished message is a success whatever its bit
    let cmds = dnd.finished(W2, false, XAction::None);
    assert!(cmds.contains(&Cmd::Finish { offer: OFFER }), "{cmds:?}");
}

#[test]
fn a_refusing_target_gets_a_leave_and_the_drop_is_cancelled() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    assert!(
        dnd.status(W1, false, XAction::None, 1).is_empty(),
        "nothing accepted yet"
    );
    dnd.status(W1, true, XAction::Copy, 2);
    assert_eq!(
        dnd.status(W1, true, XAction::Link, 3),
        vec![Cmd::Accept {
            offer: OFFER,
            serial: 42,
            mime: None
        }],
        "link is no action (mutter's atom_to_action)"
    );
    assert_eq!(
        dnd.drop(5, 4),
        vec![
            Cmd::SendLeave { to: w1() },
            Cmd::DestroyOffer { offer: OFFER },
        ]
    );
    assert!(dnd.idle());
}

#[test]
fn leaving_before_the_drop_ends_the_xdnd_session() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    assert_eq!(
        dnd.leave(),
        vec![
            Cmd::SendLeave { to: w1() },
            Cmd::DestroyOffer { offer: OFFER },
        ]
    );
    // a late status of that session changes nothing
    assert!(dnd.status(W1, true, XAction::Copy, 1).is_empty());
    assert!(dnd.idle());
}

#[test]
fn a_header_or_a_window_without_xdnd_is_no_drop_target() {
    for (window, content) in [(Some(W1), false), (None, false), (Some(0x777), true)] {
        let mut dnd = Dnd::new(D, false);
        offered(&mut dnd, OFFER, &[URIS], ALL);
        assert!(
            enter_on(&mut dnd, OFFER, window, content, 0).is_empty(),
            "{window:?}"
        );
        assert!(dnd.motion((1, 1), 1, 1).is_empty());
        assert_eq!(dnd.drop(5, 2), vec![Cmd::DestroyOffer { offer: OFFER }]);
        assert!(dnd.idle());
    }
    // an offer with no type that can travel either
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &["a\u{1}b"], ALL);
    assert!(enter(&mut dnd, OFFER, Some(W1), 0).is_empty());
}

/// Alt held (the compositor's user action is ask): the target asks its own
/// user after the drop and reports what it did; the offer ends with that
/// action, preferred and alone in the mask, so finish is valid.
#[test]
fn an_ask_drop_ends_with_the_action_the_target_performed() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    // Alt: the compositor's choice is ask, asked for once the first
    // position's status is in
    assert!(dnd.offer_action(OFFER, ASK, 1).is_empty());
    assert_eq!(
        dnd.status(W1, true, XAction::Copy, 1),
        vec![
            accept(URIS),
            set(ALL, COPY),
            Cmd::SendPosition {
                to: w1(),
                root: (100, 50),
                time: 1000,
                action: XAction::Ask
            }
        ]
    );
    assert_eq!(dnd.status(W1, true, XAction::Ask, 2), vec![set(ALL, ASK)]);
    dnd.drop(9, 3);
    assert_eq!(
        dnd.finished(W1, true, XAction::Move),
        vec![
            set(MOVE, MOVE),
            Cmd::Finish { offer: OFFER },
            Cmd::DestroyOffer { offer: OFFER },
        ]
    );
}

#[test]
fn a_target_that_reports_failure_cancels_the_drop() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    dnd.status(W1, true, XAction::Move, 1);
    dnd.drop(9, 2);
    assert_eq!(
        dnd.finished(W1, false, XAction::None),
        vec![Cmd::DestroyOffer { offer: OFFER }]
    );
}

#[test]
fn a_target_that_never_finishes_is_given_up_once_no_conversion_runs() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    dnd.status(W1, true, XAction::Copy, 1);
    dnd.drop(9, 100);
    assert_eq!(dnd.deadline(), Some(100 + FINISH_TIMEOUT));
    let (_, cmds) = dnd.request(9, URIS, 1);
    assert_eq!(cmds.len(), 1);
    assert_eq!(dnd.deadline(), None, "a conversion runs");
    assert!(dnd.tick(100 + FINISH_TIMEOUT).is_empty());
    assert!(dnd.transfer_done(OFFER, 20_000).is_empty());
    assert_eq!(dnd.deadline(), Some(20_000 + FINISH_TIMEOUT));
    assert_eq!(
        dnd.tick(20_000 + FINISH_TIMEOUT),
        vec![Cmd::DestroyOffer { offer: OFFER }]
    );
    assert!(dnd.idle());
}

#[test]
fn a_target_that_does_not_answer_a_position_does_not_freeze_the_drag() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    assert!(dnd.motion((7, 7), 5, 10).is_empty());
    assert_eq!(dnd.deadline(), Some(STATUS_WAIT));
    assert_eq!(
        dnd.tick(STATUS_WAIT),
        vec![Cmd::SendPosition {
            to: w1(),
            root: (7, 7),
            time: 5,
            action: XAction::Copy
        }]
    );
}

#[test]
fn conversions_go_to_the_drop_they_name_and_serve_mutters_targets() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[UTF8], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    dnd.status(W1, true, XAction::Copy, 1);
    dnd.drop(500, 2);
    // a second drag enters W2 while W1 still reads
    let second = OfferId(0xff00_0002);
    offered(&mut dnd, second, &["image/png"], COPY);
    enter(&mut dnd, second, Some(W2), 3);
    let (s, cmds) = dnd.request(500, "UTF8_STRING", 7);
    assert_eq!(s, Serve::Receive(UTF8.into()));
    assert!(matches!(cmds[..], [Cmd::Receive { offer: OFFER, .. }]));
    let (s, cmds) = dnd.request(123, "image/png", 8);
    assert_eq!(s, Serve::Receive("image/png".into()));
    assert!(matches!(cmds[..], [Cmd::Receive { offer, .. }] if offer == second));
    let (s, _) = dnd.request(123, "TARGETS", 9);
    assert_eq!(
        s,
        Serve::Targets(strings(&["image/png", "TARGETS", "TIMESTAMP"]))
    );
    let (s, cmds) = dnd.request(500, "MULTIPLE", 10);
    assert_eq!((s, cmds), (Serve::Refuse, Vec::new()));
}

#[test]
fn at_most_a_few_drops_wait_for_their_targets() {
    let mut dnd = Dnd::new(D, false);
    for i in 0..=MAX_FINISHING as u32 {
        let id = OfferId(0xff00_0010 + i);
        offered(&mut dnd, id, &[URIS], COPY);
        enter(&mut dnd, id, Some(W1), 0);
        dnd.status(W1, true, XAction::Copy, 1);
        let cmds = dnd.drop(i, 2);
        if i as usize == MAX_FINISHING {
            assert!(
                cmds.contains(&Cmd::DestroyOffer {
                    offer: OfferId(0xff00_0010)
                }),
                "{cmds:?}"
            );
        }
    }
}

#[test]
fn selection_offers_and_offers_nobody_named_are_destroyed() {
    let mut dnd = Dnd::new(D, false);
    dnd.data_offer(OfferId(5));
    dnd.offer_mime(OfferId(5), "text/plain".into());
    assert_eq!(
        dnd.selection(Some(OfferId(5))),
        vec![Cmd::DestroyOffer { offer: OfferId(5) }]
    );
    dnd.data_offer(OfferId(6));
    offered(&mut dnd, OFFER, &[URIS], ALL);
    let cmds = enter(&mut dnd, OFFER, None, 0);
    assert_eq!(cmds, vec![Cmd::DestroyOffer { offer: OfferId(6) }]);
    dnd.leave();
    assert!(dnd.idle());
}

// X -> Wayland

fn held() -> Held {
    Held {
        window: W1,
        origin: model::ORIGIN,
        serial: model::SERIAL,
        touch: false,
        self_drag: false,
    }
}

const SRC: SourceId = SourceId(1);

/// Up to the Wayland drag: armed, probed, started.
fn started(dnd: &mut Dnd) {
    assert!(dnd.selection_owner(Some(XS), Some(held())).is_empty());
    assert_eq!(dnd.left_origin(0), vec![Cmd::MapProxy, Cmd::NudgePointer]);
    assert_eq!(
        dnd.p_enter(XS, 5, strings(&["UTF8_STRING", URIS])),
        vec![
            Cmd::CreateSource {
                source: SRC,
                mimes: strings(&[UTF8, "UTF8_STRING", URIS]),
                actions: ALL
            },
            Cmd::StartDrag {
                source: SRC,
                origin: model::ORIGIN,
                serial: model::SERIAL
            },
        ]
    );
    assert!(dnd.holds_buttons());
    assert_eq!(
        dnd.pointer_left(),
        (false, Vec::new()),
        "the leave keeps the buttons"
    );
    assert!(!dnd.parks_pointer(), "a leave is no proof of a drag");
    // mutter's drag grab takes its first focus: target(NULL)
    assert_eq!(
        dnd.source_target(SRC, None),
        vec![status(false, XAction::None)]
    );
}

fn status(accept: bool, action: XAction) -> Cmd {
    Cmd::SendStatus {
        to: XS,
        version: 5,
        accept,
        action,
    }
}

/// A GTK 3 drag to Nautilus: P answers for Nautilus, unsolicited when
/// Nautilus changes its mind, the drop is the X source's own on P, the data
/// is converted as mutter converts it, and XdndFinished follows the
/// Wayland target's finish.
#[test]
fn an_x_drag_to_another_client_is_carried_through_the_proxy() {
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    assert!(dnd.parks_pointer());
    assert_eq!(
        dnd.source_target(SRC, None),
        vec![status(false, XAction::None)]
    );
    assert_eq!(
        dnd.source_target(SRC, Some(URIS)),
        vec![status(false, XAction::None)]
    );
    assert_eq!(
        dnd.source_action(SRC, COPY),
        vec![status(true, XAction::Copy)]
    );
    assert_eq!(dnd.p_position(XS, 1), vec![status(true, XAction::Copy)]);
    assert_eq!(dnd.source_drop_performed(SRC, 2), vec![Cmd::ReleaseButtons]);
    assert!(!dnd.holds_buttons());
    assert_eq!(
        dnd.deadline(),
        Some(2 + X_DROP_WAIT),
        "the wait for its drop"
    );
    assert_eq!(
        dnd.p_drop(XS, 2),
        vec![Cmd::UnmapProxy],
        "P goes at the X source's drop (as mutter's dnd windows); the answer \
         when the target finishes"
    );
    assert_eq!(dnd.deadline(), None, "the Wayland target takes its time");
    assert_eq!(
        dnd.source_send(SRC, UTF8, 9),
        (
            true,
            vec![Cmd::Convert {
                target: "UTF8_STRING".into(),
                send: 9
            }]
        )
    );
    assert_eq!(
        dnd.source_finished(SRC, 3),
        vec![Cmd::DestroySource { source: SRC }]
    );
    assert_eq!(
        dnd.source_send_done(9, 3),
        vec![Cmd::SendFinished {
            to: XS,
            version: 5,
            accepted: true,
            action: XAction::Copy
        }]
    );
    assert!(dnd.idle());
    // what mutter's selection source does after the finish changes nothing
    assert!(dnd.source_cancelled(SRC, 4).is_empty());
}

/// Two `send`s of one drop are two conversions; the X source hears how the
/// drop ended only when both are done.
#[test]
fn two_sends_of_one_drop_finish_once_after_both() {
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    dnd.source_target(SRC, Some(URIS));
    dnd.source_action(SRC, COPY);
    dnd.source_drop_performed(SRC, 2);
    assert_eq!(dnd.p_drop(XS, 2), vec![Cmd::UnmapProxy]);
    assert_eq!(
        dnd.source_send(SRC, URIS, 9),
        (
            true,
            vec![Cmd::Convert {
                target: "text/uri-list".into(),
                send: 9
            }]
        )
    );
    assert_eq!(
        dnd.source_send(SRC, UTF8, 10),
        (
            true,
            vec![Cmd::Convert {
                target: "UTF8_STRING".into(),
                send: 10
            }]
        )
    );
    assert_eq!(
        dnd.source_finished(SRC, 3),
        vec![Cmd::DestroySource { source: SRC }]
    );
    assert!(
        dnd.source_send_done(9, 3).is_empty(),
        "the second conversion is still running"
    );
    assert_eq!(
        dnd.source_send_done(10, 4),
        vec![Cmd::SendFinished {
            to: XS,
            version: 5,
            accepted: true,
            action: XAction::Copy
        }]
    );
    assert!(dnd.idle());
}

#[test]
fn a_move_deletes_the_x_sources_data_before_it_is_told() {
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    dnd.source_target(SRC, Some(URIS));
    dnd.source_action(SRC, MOVE);
    dnd.source_drop_performed(SRC, 2);
    // the drop comes after the finish this time
    let cmds = dnd.source_finished(SRC, 3);
    assert_eq!(cmds, vec![Cmd::DestroySource { source: SRC }]);
    assert_eq!(
        dnd.p_drop(XS, 4),
        vec![
            Cmd::ConvertDelete,
            Cmd::SendFinished {
                to: XS,
                version: 5,
                accepted: true,
                action: XAction::Move
            },
            Cmd::UnmapProxy
        ]
    );
}

/// A drag that went out and comes back drops on the window its button went
/// down on: the desktop's pointer never left that one's surface for its grab,
/// so the X source gets the release alone, as on GNOME's Xwayland.
#[test]
fn a_drop_back_on_the_origin_has_no_motion_before_the_release() {
    let mut dnd = Dnd::new(D, true);
    started(&mut dnd);
    let own = OfferId(0xff00_0003);
    offered(&mut dnd, own, &[URIS], ALL);
    enter(&mut dnd, own, Some(W1), 5);
    dnd.observed_status(W1, XS, true, XAction::Copy);
    dnd.offer_action(own, COPY, 6);
    assert_eq!(dnd.drop(9, 7), vec![Cmd::ReleaseButtons]);
}

/// Escape over Nautilus: GNOME cancels; the X source is told the target
/// refuses, then released, so it ends with XdndLeave (or a refused drop).
#[test]
fn a_cancel_ends_the_x_drag_through_xdnd() {
    for drops in [false, true] {
        let mut dnd = Dnd::new(D, false);
        started(&mut dnd);
        dnd.source_target(SRC, Some(URIS));
        dnd.source_action(SRC, COPY);
        assert_eq!(
            dnd.source_cancelled(SRC, 10),
            vec![Cmd::DestroySource { source: SRC }]
        );
        assert_eq!(
            dnd.dispatch_done(10, false),
            vec![status(false, XAction::None), Cmd::ReleaseButtons]
        );
        let cmds = if drops {
            dnd.p_drop(XS, 11)
        } else {
            dnd.p_leave(XS, 11)
        };
        let mut want = Vec::new();
        if drops {
            want.push(Cmd::SendFinished {
                to: XS,
                version: 5,
                accepted: false,
                action: XAction::None,
            });
        }
        want.push(Cmd::UnmapProxy);
        assert_eq!(cmds, want);
        assert!(dnd.idle());
    }
}

/// X <-> X between two shown windows: the X pointer goes to the other
/// window and the X source speaks to it directly; the bridge's own offer
/// accepts a copy without RECORD, and finishes once dropped.
#[test]
fn an_x_drag_over_another_shown_window_stays_inside_x() {
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    let own = OfferId(0xff00_0003);
    offered(&mut dnd, own, &[UTF8, "UTF8_STRING", URIS], ALL);
    let cmds = enter(&mut dnd, own, Some(W2), 5);
    assert_eq!(
        cmds,
        vec![
            Cmd::Accept {
                offer: own,
                serial: 42,
                mime: Some(UTF8.into())
            },
            Cmd::SetActions {
                offer: own,
                actions: ALL,
                preferred: COPY
            },
            Cmd::UnmapProxy,
            Cmd::RaiseWindow { window: W2 },
            Cmd::MovePointer { root: (100, 50) },
        ]
    );
    assert!(!dnd.parks_pointer());
    assert_eq!(
        dnd.motion((120, 60), 2, 6),
        vec![Cmd::MovePointer { root: (120, 60) }]
    );
    dnd.offer_action(own, COPY, 6);
    assert_eq!(
        dnd.drop(9, 7),
        vec![
            // in place, before the release
            Cmd::MovePointer { root: (120, 60) },
            Cmd::ReleaseButtons,
            Cmd::SetActions {
                offer: own,
                actions: COPY,
                preferred: COPY
            },
            Cmd::Finish { offer: own },
            Cmd::DestroyOffer { offer: own },
        ]
    );
    assert!(dnd.leave().is_empty());
    assert_eq!(
        dnd.source_finished(SRC, 8),
        vec![Cmd::DestroySource { source: SRC }],
        "the X target answers the X source itself"
    );
    assert!(dnd.idle());
}

#[test]
fn without_record_a_shown_window_that_does_not_speak_xdnd_takes_nothing() {
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    let own = OfferId(0xff00_0003);
    offered(&mut dnd, own, &[URIS], ALL);
    let cmds = enter(&mut dnd, own, Some(0x777), 5);
    assert_eq!(
        cmds,
        vec![
            Cmd::UnmapProxy,
            Cmd::RaiseWindow { window: 0x777 },
            Cmd::MovePointer { root: (100, 50) },
        ]
    );
    // the compositor drops nothing there; the cancel ends the X drag
    let cmds = dnd.source_cancelled(SRC, 6);
    assert!(cmds.contains(&Cmd::DestroyOffer { offer: own }));
}

#[test]
fn with_record_the_own_offer_says_what_the_x_target_says() {
    let mut dnd = Dnd::new(D, true);
    started(&mut dnd);
    let own = OfferId(0xff00_0003);
    offered(&mut dnd, own, &[URIS], ALL);
    let cmds = enter(&mut dnd, own, Some(W2), 5);
    assert!(
        !cmds.iter().any(|c| matches!(c, Cmd::Accept { .. })),
        "nothing until the target speaks"
    );
    assert_eq!(
        dnd.observed_status(W2, XS, true, XAction::Move),
        vec![
            Cmd::Accept {
                offer: own,
                serial: 42,
                mime: Some(URIS.into())
            },
            Cmd::SetActions {
                offer: own,
                actions: ALL,
                preferred: MOVE
            },
        ]
    );
    // another window's status, or one to another source, is not this drag's
    assert!(dnd.observed_status(W1, XS, false, XAction::None).is_empty());
    assert!(
        dnd.observed_status(W2, 0x999, false, XAction::None)
            .is_empty()
    );
    dnd.offer_action(own, MOVE, 6);
    assert_eq!(
        dnd.drop(9, 7),
        vec![Cmd::MovePointer { root: (100, 50) }, Cmd::ReleaseButtons]
    );
    assert_eq!(
        dnd.observed_finished(W2, XS, true, XAction::Move, 5, 8),
        vec![
            Cmd::SetActions {
                offer: own,
                actions: MOVE,
                preferred: MOVE
            },
            Cmd::Finish { offer: own },
            Cmd::DestroyOffer { offer: own },
        ]
    );
    dnd.source_finished(SRC, 9);
    assert!(dnd.idle());
}

/// A cancel while the X pointer is over a shown window that would take the
/// drop: the pointer goes over to P first, which refuses.
#[test]
fn a_cancel_over_a_shown_window_moves_the_x_source_to_the_proxy_first() {
    for answered in [true, false] {
        let mut dnd = Dnd::new(D, false);
        started(&mut dnd);
        let own = OfferId(0xff00_0003);
        offered(&mut dnd, own, &[URIS], ALL);
        enter(&mut dnd, own, Some(W2), 5);
        assert_eq!(
            dnd.source_cancelled(SRC, 100),
            vec![
                Cmd::DestroySource { source: SRC },
                Cmd::DestroyOffer { offer: own },
            ]
        );
        assert_eq!(
            dnd.dispatch_done(100, false),
            vec![Cmd::MapProxy, Cmd::NudgePointer]
        );
        assert!(dnd.holds_buttons());
        let cmds = if answered {
            dnd.p_position(XS, 101)
        } else {
            assert_eq!(dnd.deadline(), Some(100 + CANCEL_WAIT));
            dnd.tick(100 + CANCEL_WAIT)
        };
        let mut want = Vec::new();
        if answered {
            want.push(status(false, XAction::None));
        }
        want.push(Cmd::ReleaseButtons);
        assert_eq!(cmds[..want.len()], want[..], "{cmds:?}");
        dnd.p_leave(XS, 102);
        assert!(dnd.idle(), "{dnd:?}");
    }
}

#[test]
fn no_enter_on_the_proxy_means_the_types_are_fetched() {
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    dnd.left_origin(10);
    assert_eq!(dnd.deadline(), Some(10 + PROBE_WAIT));
    assert_eq!(
        dnd.tick(10 + PROBE_WAIT),
        vec![Cmd::FetchTypes {
            owner: XS,
            fetch: 1
        }]
    );
    let cmds = dnd.types_fetched(1, strings(&[URIS]));
    assert!(matches!(
        cmds[..],
        [Cmd::CreateSource { .. }, Cmd::StartDrag { .. }]
    ));
    // with no XDND session nothing is said to the X source
    assert!(dnd.source_action(SRC, COPY).is_empty());
}

#[test]
fn a_release_before_the_drag_starts_goes_to_x_as_before() {
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    dnd.left_origin(0);
    assert_eq!(dnd.button_released(), (true, vec![Cmd::UnmapProxy]));
    // the X source dropped on P: refused
    assert_eq!(
        dnd.p_drop(XS, 1),
        vec![Cmd::SendFinished {
            to: XS,
            version: 5,
            accepted: false,
            action: XAction::None
        }]
    );
    assert!(dnd.idle());
    // a drag inside its window never involves the bridge
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    assert_eq!(dnd.button_released(), (true, Vec::new()));
    assert!(dnd.idle());
}

#[test]
fn a_start_drag_the_compositor_did_not_take_ends_with_the_release() {
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    dnd.left_origin(0);
    dnd.p_enter(XS, 5, strings(&[URIS]));
    // no leave, no event: the pointer still has its focus and gets the
    // release, which the X source then sees after P's refusal
    assert_eq!(
        dnd.button_released(),
        (
            true,
            vec![
                Cmd::DestroySource { source: SRC },
                status(false, XAction::None),
                Cmd::UnmapProxy
            ]
        )
    );
    assert!(dnd.idle());
}

#[test]
fn touch_and_self_drags_are_not_drags_and_drops() {
    for h in [
        Held {
            touch: true,
            ..held()
        },
        Held {
            self_drag: true,
            ..held()
        },
    ] {
        let mut dnd = Dnd::new(D, false);
        dnd.selection_owner(Some(XS), Some(h));
        assert!(dnd.left_origin(0).is_empty());
    }
    // nor is a selection taken with no button held, or by the bridge's D
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), None);
    assert!(dnd.left_origin(0).is_empty());
    dnd.selection_owner(Some(D), Some(held()));
    assert!(dnd.left_origin(0).is_empty());
}

#[test]
fn losing_the_selection_ends_everything_at_once() {
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    assert_eq!(
        dnd.selection_owner(None, None),
        vec![
            Cmd::DestroySource { source: SRC },
            Cmd::ReleaseButtons,
            Cmd::UnmapProxy
        ]
    );
    assert!(dnd.idle());
}

#[test]
fn an_x_drag_with_no_type_that_can_travel_stays_inside_x() {
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    dnd.left_origin(0);
    assert_eq!(
        dnd.p_enter(XS, 5, strings(&["", "a\0b"])),
        vec![Cmd::UnmapProxy]
    );
    assert!(!dnd.holds_buttons());
    assert_eq!(dnd.button_released(), (true, Vec::new()));
    assert!(dnd.idle());
}

/// A drop the compositor takes for the desktop itself (the X source offers
/// application/x-rootwindow-drop) finishes with no dnd_drop_performed: the
/// X source is released then, and its drop answered.
#[test]
fn a_root_window_drop_releases_and_then_answers_the_drop() {
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    dnd.source_target(SRC, Some("application/x-rootwindow-drop"));
    dnd.source_action(SRC, COPY);
    assert_eq!(
        dnd.source_finished(SRC, 50),
        vec![Cmd::DestroySource { source: SRC }, Cmd::ReleaseButtons]
    );
    assert_eq!(dnd.deadline(), Some(50 + X_DROP_WAIT));
    let cmds = dnd.p_drop(XS, 51);
    assert_eq!(
        cmds,
        vec![
            Cmd::SendFinished {
                to: XS,
                version: 5,
                accepted: true,
                action: XAction::Copy
            },
            Cmd::UnmapProxy
        ]
    );
}

#[test]
/// Reset ends the X side of every drag and destroys every offer and source
/// the compositor no longer reads; the offer under the pointer it still
/// reads goes with its leave (destroying it now would leave mutter 50.1
/// pointing to freed memory).
fn reset_destroys_every_offer_and_source_and_releases() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    dnd.status(W1, true, XAction::Copy, 1);
    let mut dnd2 = dnd.clone();
    let cmds = dnd2.reset();
    assert_eq!(
        cmds,
        vec![
            Cmd::SendLeave { to: w1() },
            Cmd::Accept {
                offer: OFFER,
                serial: 42,
                mime: None
            },
        ]
    );
    assert!(!dnd2.idle());
    assert!(dnd2.motion((1, 1), 1, 2).is_empty(), "no more XDND");
    assert_eq!(dnd2.leave(), vec![Cmd::DestroyOffer { offer: OFFER }]);
    assert!(dnd2.idle());
    // a dropped one still finishing goes at once
    dnd.drop(7, 3);
    assert_eq!(dnd.reset(), vec![Cmd::DestroyOffer { offer: OFFER }]);
    assert!(dnd.idle());
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    let cmds = dnd.reset();
    assert!(
        cmds.contains(&Cmd::ReleaseButtons) && cmds.contains(&Cmd::DestroySource { source: SRC })
    );
    assert!(dnd.idle());
}

// what the review of the first version found, and what came with it

/// A shell grab (the lock screen, the overview) takes the pointer while
/// start_drag is on its way: mutter sends wl_pointer.leave and then ignores
/// the start_drag (the pointer's focus is no longer the origin). The leave
/// keeps the X buttons, as the drag's own leave must, but no source event
/// comes, so nothing confirms a drag; the first sign that none runs ends it:
/// the pointer's next enter (the X buttons released there, as Xwayland
/// releases held buttons at an enter), a release the pointer still gets, or
/// another drag's enter.
#[test]
fn a_start_drag_mutter_ignored_after_a_leave_ends_at_the_first_sign() {
    for sign in 0..3 {
        let mut dnd = Dnd::new(D, false);
        dnd.selection_owner(Some(XS), Some(held()));
        dnd.left_origin(0);
        dnd.p_enter(XS, 5, strings(&[URIS]));
        assert_eq!(dnd.pointer_left(), (false, Vec::new()));
        assert!(dnd.holds_buttons() && !dnd.parks_pointer());
        assert_eq!(dnd.deadline(), None);
        // the compositor has read the start_drag, and said nothing
        assert_eq!(dnd.start_read(SRC), (false, Vec::new()));
        assert!(dnd.holds_buttons());
        let end = [
            Cmd::DestroySource { source: SRC },
            status(false, XAction::None),
        ];
        match sign {
            0 => assert_eq!(
                dnd.pointer_entered(),
                [&end[..], &[Cmd::ReleaseButtons, Cmd::UnmapProxy]].concat()
            ),
            1 => assert_eq!(
                dnd.button_released(),
                (true, [&end[..], &[Cmd::UnmapProxy]].concat()),
                "the release goes to X"
            ),
            _ => {
                // a Wayland app's drag enters a shown window
                offered(&mut dnd, OFFER, &[URIS], COPY);
                let cmds = enter(&mut dnd, OFFER, Some(W1), 5);
                assert_eq!(
                    cmds[..5],
                    [
                        &end[..],
                        &[Cmd::ReleaseButtons, Cmd::UnmapProxy, Cmd::OwnSelection]
                    ]
                    .concat()[..],
                    "{cmds:?}"
                );
                assert!(cmds.contains(&Cmd::SendEnter {
                    to: w1(),
                    types: strings(&[URIS])
                }));
                dnd.leave();
            }
        }
        assert!(!dnd.holds_buttons());
        // the X source's own end on P changes nothing
        assert!(dnd.p_leave(XS, 9).is_empty());
        assert!(dnd.idle(), "{dnd:?}");
    }
}

/// A pointer enter the compositor sent before it read the start_drag says
/// nothing about the drag: the X buttons stay down, and the drag goes on once
/// the compositor says that it runs. The icon of a GTK 4 drag made such
/// enters (the pointer went onto it and back within some 10 ms), the buttons
/// were released, and GTK ended its drag.
#[test]
fn an_enter_sent_before_start_drag_was_read_does_not_end_the_drag() {
    let started = || {
        let mut dnd = Dnd::new(D, false);
        dnd.selection_owner(Some(XS), Some(held()));
        assert_eq!(dnd.dragging(), Some(XS));
        dnd.left_origin(0);
        assert!(
            !dnd.start_asked(),
            "nothing asked before the types are known"
        );
        dnd.p_enter(XS, 5, strings(&[URIS]));
        assert!(dnd.start_asked());
        assert!(dnd.pointer_entered().is_empty(), "on its way");
        assert!(dnd.holds_buttons() && dnd.start_asked());
        dnd
    };
    // taken: the compositor says so before the answer to the sync
    let mut dnd = started();
    assert_eq!(dnd.pointer_left(), (false, Vec::new()));
    dnd.source_target(SRC, None);
    assert!(!dnd.start_asked());
    assert_eq!(dnd.start_read(SRC), (false, Vec::new()));
    assert!(dnd.holds_buttons());
    assert_eq!(dnd.dragging(), Some(XS));
    // an enter after that is a sign as before
    assert!(dnd.pointer_entered().contains(&Cmd::ReleaseButtons));
    assert_eq!(dnd.dragging(), None);
    // refused: that enter counts once the start_drag is read
    let mut dnd = started();
    assert_eq!(
        dnd.start_read(SRC),
        (
            true,
            vec![
                Cmd::DestroySource { source: SRC },
                status(false, XAction::None),
                Cmd::ReleaseButtons,
                Cmd::UnmapProxy,
            ]
        )
    );
    assert!(!dnd.holds_buttons());
    // the button let go on the way: the release is the pointer's, no drag
    // can start any more
    let mut dnd = started();
    let (forward, _) = dnd.button_released();
    assert!(forward && !dnd.holds_buttons());
    assert_eq!(dnd.start_read(SRC), (false, Vec::new()), "of no drag now");
}

/// The origin window going away: nothing starts from it before the drag,
/// and a drag ends as a cancel, as mutter ends a drag whose origin goes away
/// (destroy_data_device_origin).
#[test]
fn the_origin_window_going_away_starts_nothing_and_cancels_a_drag() {
    // armed
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    assert!(dnd.window_gone(W1, 0).is_empty());
    assert!(dnd.left_origin(1).is_empty());
    assert!(dnd.idle() && !dnd.holds_buttons());
    // probing: P unmapped, and the X source's enter on P starts nothing
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    dnd.left_origin(0);
    assert_eq!(dnd.window_gone(W1, 1), vec![Cmd::UnmapProxy]);
    assert!(dnd.p_enter(XS, 5, strings(&[URIS])).is_empty());
    assert!(dnd.idle());
    // a drag, taken or not
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    assert!(dnd.window_gone(W2, 2).is_empty(), "not the origin");
    assert_eq!(
        dnd.window_gone(W1, 2),
        vec![
            Cmd::DestroySource { source: SRC },
            status(false, XAction::None),
            Cmd::ReleaseButtons
        ],
        "the X commands go at once, on the X event, not at the next dispatch"
    );
    assert!(
        dnd.dispatch_done(2, false).is_empty(),
        "nothing left to defer"
    );
    assert!(!dnd.holds_buttons());
    assert_eq!(dnd.p_leave(XS, 3), vec![Cmd::UnmapProxy]);
    assert!(dnd.idle());
}

/// D keeps XdndSelection, as mutter keeps it for its own window, so a drop
/// still finishing gives nothing up when it ends: an X app that took the
/// selection for its drag meanwhile keeps it, and its drag goes on.
#[test]
fn an_x_client_that_takes_xdnd_selection_keeps_it() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], COPY | MOVE);
    enter(&mut dnd, OFFER, Some(W1), 0);
    dnd.status(W1, true, XAction::Copy, 1);
    dnd.drop(777, 2);
    dnd.leave();
    // an X app's drag in a shown window
    assert!(dnd.selection_owner(Some(XS), Some(held())).is_empty());
    assert!(!dnd.owns_selection());
    dnd.left_origin(3);
    assert_eq!(dnd.p_enter(XS, 5, strings(&[URIS])).len(), 2);
    assert_eq!(dnd.pointer_left(), (false, Vec::new()));
    // the old target finishes
    assert_eq!(
        dnd.finished(W1, true, XAction::Copy),
        vec![
            set(COPY, COPY),
            Cmd::Finish { offer: OFFER },
            Cmd::DestroyOffer { offer: OFFER },
        ]
    );
    assert!(dnd.holds_buttons(), "the X drag goes on");
    assert!(!dnd.owns_selection());
}

/// Another client taking XdndSelection while a Wayland drag is over a shown
/// window: conversions reach the new owner now, so the drag's XDND session
/// ends and its offer accepts nothing; the next enter takes it again.
#[test]
fn losing_xdnd_selection_ends_the_xdnd_session_under_the_pointer() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    dnd.status(W1, true, XAction::Copy, 1);
    assert_eq!(
        dnd.selection_owner(Some(0x777), None),
        vec![
            Cmd::SendLeave { to: w1() },
            Cmd::Accept {
                offer: OFFER,
                serial: 42,
                mime: None
            },
        ]
    );
    assert!(dnd.motion((3, 3), 2, 2).is_empty());
    assert!(dnd.status(W1, true, XAction::Copy, 3).is_empty());
    assert_eq!(dnd.drop(5, 4), vec![Cmd::DestroyOffer { offer: OFFER }]);
    let second = OfferId(0xff00_0002);
    offered(&mut dnd, second, &[URIS], ALL);
    assert_eq!(enter(&mut dnd, second, Some(W1), 5)[0], Cmd::OwnSelection);
}

/// A Wayland app's drag enters a shown window while an X drag's tail still
/// waits for the X source (here its drop on P after a finished Wayland
/// drop): D takes XdndSelection, as mutter takes it when a Wayland drag
/// starts, and that tail ends first: P unmapped before any XDND to the
/// window, a drop on P still owed an answer refused, a later one too.
#[test]
fn a_wayland_drag_over_a_shown_window_ends_an_x_drags_tail_first() {
    // the X source has not dropped on P yet
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    dnd.source_target(SRC, Some(URIS));
    dnd.source_action(SRC, COPY);
    assert_eq!(dnd.source_drop_performed(SRC, 4), vec![Cmd::ReleaseButtons]);
    assert_eq!(
        dnd.source_finished(SRC, 5),
        vec![Cmd::DestroySource { source: SRC }]
    );
    offered(&mut dnd, OFFER, &[URIS], COPY);
    let cmds = enter(&mut dnd, OFFER, Some(W1), 6);
    assert_eq!(
        cmds[..3],
        [
            Cmd::UnmapProxy,
            Cmd::OwnSelection,
            Cmd::RaiseWindow { window: W1 }
        ],
        "{cmds:?}"
    );
    let refused = Cmd::SendFinished {
        to: XS,
        version: 5,
        accepted: false,
        action: XAction::None,
    };
    assert_eq!(dnd.p_drop(XS, 7), vec![refused.clone()]);
    // the X source dropped on P and waits while the target reads (the
    // compositor cancels the source when the new drag starts; if its
    // enter came first)
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    dnd.source_target(SRC, Some(URIS));
    dnd.source_action(SRC, COPY);
    dnd.source_drop_performed(SRC, 3);
    assert_eq!(dnd.p_drop(XS, 4), vec![Cmd::UnmapProxy]);
    offered(&mut dnd, OFFER, &[URIS], COPY);
    let cmds = enter(&mut dnd, OFFER, Some(W1), 6);
    assert_eq!(
        cmds[..3],
        [
            Cmd::DestroySource { source: SRC },
            refused,
            Cmd::OwnSelection
        ],
        "{cmds:?}"
    );
    assert!(dnd.source_cancelled(SRC, 7).is_empty());
}

/// Shift pressed and let go over an X target without a motion: each change
/// of the compositor's choice sends the position again at once (mutter's
/// drag_grab_key sends one), so the X target always answers for what the
/// user holds, and the drop ends as on GNOME's Xwayland. The target's own
/// answer does not change what is asked (mutter asks for the user's action,
/// else the source's first).
#[test]
fn a_modifier_change_reaches_the_x_target_without_a_motion() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], COPY | MOVE);
    enter(&mut dnd, OFFER, Some(W1), 0);
    assert!(dnd.offer_action(OFFER, COPY, 1).is_empty());
    // a target that answers move when asked for copy
    assert_eq!(
        dnd.status(W1, true, XAction::Move, 2),
        vec![accept(URIS), set(COPY | MOVE, MOVE)]
    );
    let pos = |action| Cmd::SendPosition {
        to: w1(),
        root: (100, 50),
        time: 1000,
        action,
    };
    // Shift
    assert_eq!(dnd.offer_action(OFFER, MOVE, 3), vec![pos(XAction::Move)]);
    assert!(dnd.status(W1, true, XAction::Move, 4).is_empty());
    // let go: the default again, not what the target said
    assert_eq!(dnd.offer_action(OFFER, COPY, 5), vec![pos(XAction::Copy)]);
    assert_eq!(
        dnd.status(W1, true, XAction::Copy, 6),
        vec![set(COPY | MOVE, COPY)]
    );
    // Shift, and the drop without a motion
    assert_eq!(dnd.offer_action(OFFER, MOVE, 7), vec![pos(XAction::Move)]);
    assert_eq!(
        dnd.status(W1, true, XAction::Move, 8),
        vec![set(COPY | MOVE, MOVE)]
    );
    dnd.drop(9, 9);
    assert_eq!(
        dnd.finished(W1, true, XAction::Move),
        vec![
            set(MOVE, MOVE),
            Cmd::Finish { offer: OFFER },
            Cmd::DestroyOffer { offer: OFFER },
        ]
    );
}

/// Shift held as the drag enters: the first position goes before the
/// compositor answered the offer's actions, so it asks for the source's
/// first action; the compositor's choice follows as soon as that
/// position's status is in.
#[test]
fn a_modifier_held_at_enter_reaches_the_x_target() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], COPY | MOVE);
    let cmds = enter(&mut dnd, OFFER, Some(W1), 0);
    assert!(cmds.contains(&Cmd::SendPosition {
        to: w1(),
        root: (100, 50),
        time: 1000,
        action: XAction::Copy
    }));
    assert!(
        dnd.offer_action(OFFER, MOVE, 1).is_empty(),
        "waits for the status"
    );
    assert_eq!(
        dnd.status(W1, true, XAction::Copy, 2),
        vec![
            accept(URIS),
            set(COPY | MOVE, COPY),
            Cmd::SendPosition {
                to: w1(),
                root: (100, 50),
                time: 1000,
                action: XAction::Move
            }
        ]
    );
    dnd.status(W1, true, XAction::Move, 3);
    dnd.drop(9, 4);
    assert!(
        dnd.finished(W1, true, XAction::Move)
            .contains(&set(MOVE, MOVE))
    );
}

/// A shown window destroyed under a Wayland drag (its content or its
/// header): the compositor's leave of its surface does not destroy the
/// offer, which mutter 50.1 still points to as the drag's current one (the
/// next modifier change would read the freed offer); the next enter, made
/// after mutter let go of it, destroys it.
#[test]
fn an_offer_whose_surface_went_away_under_the_drag_is_kept_until_the_next_enter() {
    for content in [true, false] {
        let mut dnd = Dnd::new(D, false);
        offered(&mut dnd, OFFER, &[URIS], ALL);
        enter_on(&mut dnd, OFFER, Some(W1), content, 0);
        assert!(dnd.window_gone(W1, 1).is_empty());
        assert!(dnd.leave().is_empty(), "kept");
        assert_eq!(dnd.parked_offers(), vec![OFFER]);
        assert!(dnd.idle());
        let second = OfferId(0xff00_0002);
        offered(&mut dnd, second, &[URIS], ALL);
        let cmds = enter(&mut dnd, second, Some(W2), 2);
        assert_eq!(cmds[0], Cmd::DestroyOffer { offer: OFFER }, "{cmds:?}");
        assert!(dnd.parked_offers().is_empty());
    }
}

/// The same for the bridge's own offer over a shown window that goes away
/// during an X drag: kept until the source is destroyed.
#[test]
fn an_own_offer_whose_surface_went_away_is_kept_until_the_source_goes() {
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    let own = OfferId(0xff00_0003);
    offered(&mut dnd, own, &[URIS], ALL);
    enter(&mut dnd, own, Some(W2), 5);
    assert!(dnd.window_gone(W2, 6).is_empty());
    assert_eq!(dnd.leave(), vec![Cmd::MapProxy, Cmd::NudgePointer]);
    assert_eq!(dnd.parked_offers(), vec![own]);
    assert_eq!(
        dnd.source_cancelled(SRC, 7)[..2],
        [
            Cmd::DestroySource { source: SRC },
            Cmd::DestroyOffer { offer: own }
        ]
    );
    assert!(dnd.parked_offers().is_empty());
}

/// An `XdndProxy` decides where the messages go and whose `XdndAware` sets
/// the version (XDND: the proxy is checked for XdndAware).
#[test]
fn a_targets_version_is_read_from_the_window_its_messages_go_to() {
    let aware = |w: XWindow| match w {
        10 => Some(5),
        20 => Some(4),
        30 => Some(2),
        _ => None,
    };
    let t = |window, dest, version| {
        Some(XTarget {
            window,
            dest,
            version,
        })
    };
    assert_eq!(XTarget::read(10, None, None, aware), t(10, 10, 5));
    assert_eq!(XTarget::read(10, Some(20), Some(20), aware), t(10, 20, 4));
    assert_eq!(
        XTarget::read(10, Some(20), None, aware),
        t(10, 10, 5),
        "a crashed client's leftover proxy"
    );
    assert_eq!(XTarget::read(10, Some(40), Some(40), aware), None);
    assert_eq!(XTarget::read(30, None, None, aware), None, "version 2");
    assert_eq!(XTarget::read(40, None, None, aware), None);
}

// the X drag's tail (review 2)

/// The button of the user's next press, with its own serial.
fn held2() -> Held {
    Held {
        serial: model::SERIAL + 1,
        ..held()
    }
}

/// The source of the X source's next drag.
const SRC2: SourceId = SourceId(2);

fn refused() -> Cmd {
    Cmd::SendFinished {
        to: XS,
        version: 5,
        accepted: false,
        action: XAction::None,
    }
}

/// An X drag dropped on another client (the target took `action`), the X
/// buttons released at 10; `x_drop`: the X source dropped on P at 11; the
/// Wayland target is still reading.
fn dropped_on_another_client(dnd: &mut Dnd, action: u32, x_drop: bool) {
    started(dnd);
    dnd.source_target(SRC, Some(URIS));
    dnd.source_action(SRC, action);
    assert_eq!(
        dnd.source_drop_performed(SRC, 10),
        vec![Cmd::ReleaseButtons]
    );
    if x_drop {
        assert_eq!(dnd.p_drop(XS, 11), vec![Cmd::UnmapProxy]);
    }
    assert!(dnd.source_send(SRC, UTF8, 9).0);
}

/// P (InputOnly, raised over the whole X screen, so every X hit test finds
/// it) is unmapped at the X source's drop on it, as mutter hides its dnd
/// windows at the X source's XdndDrop (`meta_xwayland_end_dnd_grab`), not
/// when the Wayland target is done reading, which may take any time. With
/// no drop: at the X source's leave, or X_DROP_WAIT after the release; at
/// the release itself when the X source has no XDND session with P then
/// (as mutter's release of a drag with no focus). What is owed to the X
/// source has a deadline of its own: a drop on P, however late before the
/// target is done, and up to X_DROP_WAIT after, is answered with what the
/// target did (mutter's Wayland drop is the X source's XdndDrop, so it
/// answers a late one too); P being unmapped by then changes nothing, as
/// the drop reaches P's window all the same.
#[test]
fn p_goes_at_the_x_sources_drop_not_at_the_wayland_targets_finish() {
    // the drop: P goes, and the answer waits for the target as long as it
    // takes, with nothing else to wait for
    let mut dnd = Dnd::new(D, false);
    dropped_on_another_client(&mut dnd, COPY, true);
    assert_eq!(dnd.deadline(), None);
    assert!(dnd.tick(60_000).is_empty());
    assert_eq!(
        dnd.source_finished(SRC, 60_001),
        vec![Cmd::DestroySource { source: SRC }]
    );
    assert_eq!(
        dnd.source_send_done(9, 60_002),
        vec![Cmd::SendFinished {
            to: XS,
            version: 5,
            accepted: true,
            action: XAction::Copy
        }]
    );
    assert!(dnd.idle());
    // the leave: P goes, and nothing is owed
    let mut dnd = Dnd::new(D, false);
    dropped_on_another_client(&mut dnd, COPY, false);
    assert_eq!(dnd.deadline(), Some(10 + X_DROP_WAIT));
    assert_eq!(dnd.p_leave(XS, 12), vec![Cmd::UnmapProxy]);
    assert_eq!(dnd.deadline(), None);
    assert_eq!(
        dnd.source_finished(SRC, 13),
        vec![Cmd::DestroySource { source: SRC }]
    );
    assert!(dnd.idle());
    // no word from the X source: P goes when the wait ends; a slow X
    // source's drop after that, while the target still reads a move, is
    // answered when the target is done: DELETE, then XdndFinished(1)
    let mut dnd = Dnd::new(D, false);
    dropped_on_another_client(&mut dnd, MOVE, false);
    assert_eq!(dnd.tick(10 + X_DROP_WAIT), vec![Cmd::UnmapProxy]);
    assert_eq!(dnd.deadline(), None, "the Wayland target takes its time");
    assert!(dnd.p_drop(XS, 610).is_empty());
    assert!(dnd.tick(60_000).is_empty());
    assert_eq!(
        dnd.source_finished(SRC, 60_001),
        vec![Cmd::DestroySource { source: SRC }]
    );
    assert_eq!(
        dnd.source_send_done(9, 60_002),
        vec![
            Cmd::ConvertDelete,
            Cmd::SendFinished {
                to: XS,
                version: 5,
                accepted: true,
                action: XAction::Move
            },
        ]
    );
    assert!(dnd.idle());
    // the target is done first (at 20): P still goes X_DROP_WAIT after the
    // release, and the X source's drop is answered at once up to
    // X_DROP_WAIT after the target's end, whether P is mapped or not
    for (drop_at, answered) in [(15, true), (10 + X_DROP_WAIT + 5, true), (600, false)] {
        let mut dnd = Dnd::new(D, false);
        dropped_on_another_client(&mut dnd, MOVE, false);
        assert_eq!(
            dnd.source_finished(SRC, 20),
            vec![Cmd::DestroySource { source: SRC }]
        );
        assert!(dnd.source_send_done(9, 20).is_empty());
        assert_eq!(dnd.deadline(), Some(10 + X_DROP_WAIT), "P's wait first");
        if drop_at > 10 + X_DROP_WAIT {
            assert_eq!(dnd.tick(10 + X_DROP_WAIT), vec![Cmd::UnmapProxy]);
            assert_eq!(dnd.deadline(), Some(20 + X_DROP_WAIT), "then the answer's");
        }
        if drop_at > 20 + X_DROP_WAIT {
            assert!(dnd.tick(20 + X_DROP_WAIT).is_empty());
            assert!(dnd.idle(), "nothing is owed any more");
        }
        let mut want = if answered {
            vec![
                Cmd::ConvertDelete,
                Cmd::SendFinished {
                    to: XS,
                    version: 5,
                    accepted: true,
                    action: XAction::Move,
                },
            ]
        } else {
            vec![refused()]
        };
        if drop_at < 10 + X_DROP_WAIT {
            want.push(Cmd::UnmapProxy);
        }
        assert_eq!(dnd.p_drop(XS, drop_at), want, "a drop at {drop_at}");
        assert!(dnd.idle());
    }
    // no XDND session with P at the release (the types were fetched): P
    // goes at once; a drop on P that was on its way is still answered
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    dnd.left_origin(0);
    assert_eq!(
        dnd.tick(PROBE_WAIT),
        vec![Cmd::FetchTypes {
            owner: XS,
            fetch: 1
        }]
    );
    assert_eq!(dnd.types_fetched(1, strings(&[URIS])).len(), 2);
    dnd.pointer_left();
    dnd.source_target(SRC, Some(URIS));
    dnd.source_action(SRC, COPY);
    assert_eq!(
        dnd.source_drop_performed(SRC, 60),
        vec![Cmd::ReleaseButtons, Cmd::UnmapProxy]
    );
    assert_eq!(dnd.deadline(), None, "P is gone, the target reads");
    assert!(dnd.p_enter(XS, 5, strings(&[URIS])).is_empty());
    assert!(dnd.p_drop(XS, 61).is_empty());
    assert_eq!(dnd.deadline(), None);
    assert_eq!(
        dnd.source_finished(SRC, 62),
        vec![
            Cmd::DestroySource { source: SRC },
            Cmd::SendFinished {
                to: XS,
                version: 5,
                accepted: true,
                action: XAction::Copy
            },
        ]
    );
    assert!(dnd.idle());
}

/// A second drag by the same X window during the first one's tail (Qt and
/// Chromium take XdndSelection with one window per application) is armed
/// and becomes a Wayland drag of its own, as mutter starts a new drag at
/// every notify with a press held
/// (`meta_xwayland_dnd_handle_xfixes_selection_notify`). The first drag's
/// tail ends first, whichever it is (the Wayland target still reading after
/// the X source dropped on P, the wait for that drop, or with RECORD the
/// shown target's finish), with nothing more sent to the X source:
/// XdndSelection holds the new drag's data now, so no conversion, no
/// DELETE of a move, and no XdndFinished, which would reach the new drag.
/// The old source's later events reach nothing.
#[test]
fn a_new_drag_of_the_same_x_window_in_the_last_ones_tail_is_a_drag_of_its_own() {
    for tail in 0..3 {
        let mut dnd = Dnd::new(D, tail == 2);
        let mut end = vec![Cmd::DestroySource { source: SRC }];
        let own = OfferId(0xff00_0003);
        match tail {
            0 => dropped_on_another_client(&mut dnd, MOVE, true),
            1 => {
                dropped_on_another_client(&mut dnd, MOVE, false);
                end.push(Cmd::UnmapProxy);
            }
            _ => {
                started(&mut dnd);
                offered(&mut dnd, own, &[URIS], ALL);
                enter(&mut dnd, own, Some(W2), 5);
                dnd.observed_status(W2, XS, true, XAction::Move);
                dnd.offer_action(own, MOVE, 6);
                assert_eq!(
                    dnd.drop(9, 7),
                    vec![Cmd::MovePointer { root: (100, 50) }, Cmd::ReleaseButtons]
                );
                end.push(Cmd::DestroyOffer { offer: own });
            }
        }
        assert!(!dnd.idle() && !dnd.holds_buttons(), "the tail {tail}");
        // the user presses in the X app again; its next drag takes
        // XdndSelection with the same window
        assert_eq!(
            dnd.selection_owner(Some(XS), Some(held2())),
            end,
            "tail {tail}"
        );
        assert!(dnd.armed(), "tail {tail}");
        assert_eq!(dnd.left_origin(20), vec![Cmd::MapProxy, Cmd::NudgePointer]);
        assert_eq!(
            dnd.p_enter(XS, 5, strings(&[URIS])),
            vec![
                Cmd::CreateSource {
                    source: SRC2,
                    mimes: strings(&[URIS]),
                    actions: ALL
                },
                Cmd::StartDrag {
                    source: SRC2,
                    origin: model::ORIGIN,
                    serial: model::SERIAL + 1
                },
            ]
        );
        assert!(dnd.holds_buttons());
        // what the old source and the old target do later reaches nothing
        assert!(dnd.source_finished(SRC, 30).is_empty(), "tail {tail}");
        assert!(dnd.source_cancelled(SRC, 31).is_empty());
        assert_eq!(dnd.source_send(SRC, UTF8, 10), (false, Vec::new()));
        assert!(
            dnd.observed_finished(W2, XS, true, XAction::Move, 5, 32)
                .is_empty()
        );
        // the new drag goes on as any drag
        assert_eq!(
            dnd.source_target(SRC2, None),
            vec![status(false, XAction::None)]
        );
        assert!(dnd.parks_pointer());
    }
}

/// The answer to a type fetch a probe asked for is that probe's drag's
/// only: a late one, after that drag was released and the X source's next
/// drag probed, starts nothing (the next drag's own answer does).
#[test]
fn a_late_answer_to_a_type_fetch_is_not_the_next_drags() {
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    dnd.left_origin(0);
    let fetch = |fetch| Cmd::FetchTypes { owner: XS, fetch };
    assert_eq!(dnd.tick(PROBE_WAIT), vec![fetch(1)]);
    assert_eq!(dnd.button_released(), (true, vec![Cmd::UnmapProxy]));
    // the next drag of the same window, probed, fetches again
    assert!(dnd.selection_owner(Some(XS), Some(held2())).is_empty());
    dnd.left_origin(100);
    assert_eq!(dnd.tick(100 + PROBE_WAIT), vec![fetch(2)]);
    assert!(dnd.types_fetched(1, strings(&["image/png"])).is_empty());
    assert_eq!(
        dnd.types_fetched(2, strings(&[URIS])),
        vec![
            Cmd::CreateSource {
                source: SRC,
                mimes: strings(&[URIS]),
                actions: ALL
            },
            Cmd::StartDrag {
                source: SRC,
                origin: model::ORIGIN,
                serial: model::SERIAL + 1
            },
        ]
    );
}

/// The same window taking XdndSelection again while its drag goes on (the
/// X buttons still held for it) is that drag's own: nothing changes.
#[test]
fn the_x_source_taking_its_selection_again_during_its_drag_changes_nothing() {
    let mut dnd = Dnd::new(D, false);
    dnd.selection_owner(Some(XS), Some(held()));
    assert!(dnd.selection_owner(Some(XS), Some(held())).is_empty());
    assert!(dnd.armed());
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    assert!(dnd.selection_owner(Some(XS), Some(held())).is_empty());
    assert!(dnd.holds_buttons() && dnd.parks_pointer());
}

/// The bridge's own offer over a shown X window; the X target answers the
/// X source itself, so GNOME's action is mirrored into X.
#[test]
fn the_bridge_mirrors_gnomes_drag_action_into_x() {
    let own = OfferId(0xff00_0003);
    let setup = |record| {
        let mut dnd = Dnd::new(D, record);
        started(&mut dnd);
        offered(&mut dnd, own, &[URIS], ALL);
        enter(&mut dnd, own, Some(W2), 5);
        dnd
    };
    // no RECORD: the base is a copy; GNOME's copy agrees
    let mut dnd = setup(false);
    assert!(dnd.offer_action(own, COPY, 6).is_empty());
    // GNOME's user action is move (Shift pressed mid-drag): the X target
    // must see the Shift, so it answers move as on R
    assert_eq!(
        dnd.offer_action(own, MOVE, 7),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: true
        }]
    );
    assert_eq!(dnd.injected(), 1);
    // the same action again does not press it twice
    assert!(dnd.offer_action(own, MOVE, 8).is_empty());
    // Shift let go: GNOME falls back to its base (copy), the injected key goes
    assert_eq!(
        dnd.offer_action(own, COPY, 9),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: false
        }]
    );
    assert_eq!(dnd.injected(), 0);
    // Ctrl mid-drag chooses the base anyway: nothing to mirror
    assert!(dnd.offer_action(own, COPY, 10).is_empty());
    // Alt mid-drag: GNOME asks, the X target sees Alt
    assert_eq!(
        dnd.offer_action(own, ASK, 11),
        vec![Cmd::Modifier {
            which: Modifier::Alt,
            down: true
        }]
    );
    // a physical Ctrl: U(S) is copy, GNOME's copy agrees
    assert_eq!(dnd.held(4, false), Vec::new());
    assert!(dnd.offer_action(own, COPY, 12).is_empty());
    // a physical Shift wins over the injected Alt: U(S) is move
    assert_eq!(dnd.held(1, false), Vec::new());
    assert!(dnd.offer_action(own, MOVE, 13).is_empty());
    // button 2 held is ask
    assert_eq!(dnd.held(0, true), Vec::new());
    assert!(dnd.offer_action(own, ASK, 14).is_empty());
    assert_eq!(
        dnd.release_injected(),
        vec![Cmd::Modifier {
            which: Modifier::Alt,
            down: false
        }]
    );
    assert_eq!(dnd.injected(), 0);
}

/// The minimal key sequence: move presses Shift, copy releases it and
/// presses Control, ask releases both and presses Alt, none releases all.
#[test]
fn the_mirror_changes_the_modifiers_minimally() {
    let own = OfferId(0xff00_0003);
    let modifier = |which, down| Cmd::Modifier { which, down };
    // the production base is a copy: GNOME's copy means no user action
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    offered(&mut dnd, own, &[URIS], ALL);
    enter(&mut dnd, own, Some(W2), 5);
    assert_eq!(
        dnd.offer_action(own, MOVE, 1),
        vec![modifier(Modifier::Shift, true)]
    );
    assert_eq!(
        dnd.offer_action(own, COPY, 2),
        vec![modifier(Modifier::Shift, false)],
        "copy is the base: the user action is none"
    );
    // with RECORD the target prefers move: copy is no longer the base, so
    // GNOME's copy becomes a user action the X target must see
    let mut dnd = Dnd::new(D, true);
    started(&mut dnd);
    offered(&mut dnd, own, &[URIS], ALL);
    enter(&mut dnd, own, Some(W2), 5);
    dnd.observed_status(W2, XS, true, XAction::Move);
    assert_eq!(
        dnd.offer_action(own, COPY, 1),
        vec![modifier(Modifier::Control, true)]
    );
    // move is the base again: none, Control goes
    assert_eq!(
        dnd.offer_action(own, MOVE, 2),
        vec![modifier(Modifier::Control, false)]
    );
    // ask: Alt goes down
    assert_eq!(
        dnd.offer_action(own, ASK, 3),
        vec![modifier(Modifier::Alt, true)]
    );
    // copy: Shift is not down, Control goes down (Alt stays: Control wins)
    assert_eq!(
        dnd.offer_action(own, COPY, 4),
        vec![modifier(Modifier::Control, true)]
    );
    // move (the base): pressing Shift (one change) explains it as well as
    // releasing Control and Alt (two): the fewest changes win (fb2)
    assert_eq!(
        dnd.offer_action(own, MOVE, 5),
        vec![modifier(Modifier::Shift, true)]
    );
    assert_eq!(dnd.injected(), 1 | 4 | 8);
    // move again: consistent, nothing
    assert!(dnd.offer_action(own, MOVE, 6).is_empty());
    assert_eq!(dnd.release_injected().len(), 3);
    assert_eq!(dnd.injected(), 0);
}

/// With RECORD the mirrored target status is the base while the user action
/// is none, and it freezes once a modifier is mirrored.
#[test]
fn with_record_the_mirrored_base_freezes_while_the_user_action_runs() {
    let own = OfferId(0xff00_0003);
    let mut dnd = Dnd::new(D, true);
    started(&mut dnd);
    offered(&mut dnd, own, &[URIS], ALL);
    enter(&mut dnd, own, Some(W2), 5);
    // the target prefers move: that becomes the base
    dnd.observed_status(W2, XS, true, XAction::Move);
    assert!(dnd.offer_action(own, MOVE, 6).is_empty());
    // GNOME asks (Alt mid-drag): U' = ask, Alt goes down
    assert_eq!(
        dnd.offer_action(own, ASK, 7),
        vec![Cmd::Modifier {
            which: Modifier::Alt,
            down: true
        }]
    );
    // the target now prefers copy, but the base is frozen (U(S) is ask)
    dnd.observed_status(W2, XS, true, XAction::Copy);
    // GNOME's action is move (= the old base): U' = none, Alt goes up
    assert_eq!(
        dnd.offer_action(own, MOVE, 8),
        vec![Cmd::Modifier {
            which: Modifier::Alt,
            down: false
        }]
    );
    assert_eq!(dnd.injected(), 0);
}

/// B4: a physical modifier the user lets go is released in X too: the mirror
/// only sent releases for its own injected keys before.
#[test]
fn the_mirror_releases_physical_modifiers() {
    let own = OfferId(0xff00_0003);
    let modifier = |which, down| Cmd::Modifier { which, down };
    let setup = || {
        let mut dnd = Dnd::new(D, false);
        started(&mut dnd);
        offered(&mut dnd, own, &[URIS], ALL);
        enter(&mut dnd, own, Some(W2), 5);
        dnd
    };
    // physical Shift, GNOME's copy (= the base): the Shift goes up
    let mut dnd = setup();
    dnd.held(1, false);
    assert_eq!(
        dnd.offer_action(own, COPY, 1),
        vec![modifier(Modifier::Shift, false)]
    );
    assert_eq!(dnd.injected(), 0);
    // physical Alt, GNOME's copy: Control explains it with the user's Alt
    // still held (Control wins over Alt), as releasing Alt does; a key the
    // user may still hold is not released then (fb2's tie rule)
    let mut dnd = setup();
    dnd.held(8, false);
    assert_eq!(
        dnd.offer_action(own, COPY, 1),
        vec![modifier(Modifier::Control, true)]
    );
    assert_eq!(dnd.injected(), 4);
    // physical Control, GNOME's move: Shift is injected, Control stays
    let mut dnd = setup();
    dnd.held(4, false);
    assert_eq!(
        dnd.offer_action(own, MOVE, 1),
        vec![modifier(Modifier::Shift, true)]
    );
    assert_eq!(dnd.injected(), 1);
}

/// The mirror's oracle, written from mutter 50.1 and not from the machine:
/// data_source_update_user_dnd_action (meta-wayland-data-device.c:426) over
/// the X modifier bits (Shift 1, Control 4, Mod1 8) and button 2.
fn oracle_user(mods: u8, button2: bool) -> u32 {
    if mods & 1 != 0 {
        MOVE
    } else if mods & 4 != 0 {
        COPY
    } else if mods & 8 != 0 || button2 {
        ASK
    } else {
        NONE
    }
}

/// data_offer_choose_action (meta-wayland-data-offer.c:270-297) before the
/// drop, `available` the source's actions & the offer's: none available,
/// none; the user action if available; the offer's preferred if available;
/// else the lowest available bit.
fn oracle_choose(user: u32, available: u32, preferred: u32) -> u32 {
    if available == NONE {
        return NONE;
    }
    if user & available != 0 {
        return user;
    }
    if preferred & available != 0 {
        return preferred;
    }
    1 << available.trailing_zeros()
}

/// The eight subsets of the mirrored bits.
fn modifier_subsets() -> Vec<u8> {
    (0..8u8)
        .map(|s| (s & 1) | ((s & 2) << 1) | ((s & 4) << 1))
        .collect()
}

/// Applies the machine's modifier commands to the physical bits `p` and
/// the injected bits `i` as the State does: a release takes every key of the
/// modifier, a press is an injected key. A press of a bit already down, a
/// release of one that is up, a release after a press, or another command
/// is an error.
fn apply_modifiers(cmds: &[Cmd], p: &mut u8, i: &mut u8) -> Result<(), String> {
    let mut pressed = false;
    for c in cmds {
        let Cmd::Modifier { which, down } = c else {
            return Err(format!("not a modifier change: {c:?}"));
        };
        let bit = match which {
            Modifier::Shift => 1,
            Modifier::Control => 4,
            Modifier::Alt => 8,
        };
        if *down {
            if (*p | *i) & bit != 0 {
                return Err(format!("{which:?} pressed while down"));
            }
            *i |= bit;
            pressed = true;
        } else {
            if (*p | *i) & bit == 0 {
                return Err(format!("{which:?} released while up"));
            }
            if pressed {
                return Err(format!("{which:?} released after a press"));
            }
            *p &= !bit;
            *i &= !bit;
        }
    }
    Ok(())
}

const SETUP_OFFER: OfferId = OfferId(0xff00_0010);
const CELL_OFFER: OfferId = OfferId(0xff00_0011);

/// The (physical, injected, button 2) states the machine reaches through its
/// own API from a drag over a shown window whose offer has every action and
/// copy preferred: `held` sets the physical keys and button 2, the own
/// offer's `action` makes the injected ones. Breadth first, each state with
/// the first machine that reached it.
fn mirror_states(record: bool) -> Vec<(u8, u8, bool, Dnd)> {
    let mut dnd = Dnd::new(D, record);
    started(&mut dnd);
    offered(&mut dnd, SETUP_OFFER, &[URIS], ALL);
    enter(&mut dnd, SETUP_OFFER, Some(W2), 5);
    if record {
        dnd.observed_status(W2, XS, true, XAction::Copy);
    }
    let subsets = modifier_subsets();
    let mut seen = vec![(0u8, 0u8, false, dnd)];
    let mut next = 0;
    while next < seen.len() {
        let (p, i, b2, dnd) = seen[next].clone();
        next += 1;
        let mut moves = Vec::new();
        for &np in subsets.iter().filter(|&&np| np & i == 0) {
            for nb2 in [false, true] {
                let mut m = dnd.clone();
                assert!(m.held(np, nb2).is_empty());
                moves.push((np, i, nb2, m));
            }
        }
        for a in [COPY, MOVE, ASK] {
            let mut m = dnd.clone();
            let cmds = m.offer_action(SETUP_OFFER, a, 6);
            let (mut np, mut ni) = (p, i);
            apply_modifiers(&cmds, &mut np, &mut ni).unwrap();
            assert_eq!(m.injected(), ni, "{cmds:?}");
            moves.push((np, ni, b2, m));
        }
        for (np, ni, nb2, m) in moves {
            if !seen.iter().any(|s| (s.0, s.1, s.2) == (np, ni, nb2)) {
                seen.push((np, ni, nb2, m));
            }
        }
    }
    seen
}

/// fb2's property over every state of the mirror, against the oracle above:
/// every disjoint (physical P, injected I) pair, button 2 up and down, the
/// offer's available actions V and preferred, every action GNOME can choose,
/// both RECORD modes. (1) a consistent action changes nothing; (2) otherwise
/// the new modifiers explain GNOME's action; (3) in the fewest changed bits,
/// counted by brute force here; (3b) releasing the fewest physical keys over
/// every state that explains it (a key the user may still hold goes up only
/// when the action cannot be explained with it held); (4) no physical key is
/// pressed; (5) the same action again changes nothing.
#[test]
fn the_mirror_follows_gnomes_choice_minimally_in_every_state() {
    let subsets = modifier_subsets();
    let mut checked = 0;
    let mut unreachable = 0;
    for record in [false, true] {
        let states = mirror_states(record);
        let mut pairs: Vec<(u8, u8)> = states.iter().map(|s| (s.0, s.1)).collect();
        pairs.sort_unstable();
        pairs.dedup();
        assert_eq!(pairs.len(), 27, "record {record}: every disjoint pair");
        for &(p, i) in &pairs {
            let reached = &states.iter().find(|s| (s.0, s.1) == (p, i)).unwrap().3;
            for v in [COPY, MOVE, COPY | MOVE, COPY | ASK, COPY | MOVE | ASK] {
                for pref in [COPY, NONE] {
                    // a fresh own offer with V and pref: without RECORD the
                    // enter sets copy if it can; with RECORD a status sets
                    // its action if V has it (with no modifier, else the
                    // frozen copy)
                    let mut dnd = reached.clone();
                    dnd.leave();
                    offered(&mut dnd, CELL_OFFER, &[URIS], v);
                    let mut made = enter(&mut dnd, CELL_OFFER, Some(W2), 7);
                    if record {
                        assert!(dnd.held(0, false).is_empty());
                        let st = if pref == COPY {
                            Some(XAction::Copy)
                        } else if v & MOVE == 0 {
                            Some(XAction::Move)
                        } else if v & ASK == 0 {
                            Some(XAction::Ask)
                        } else {
                            None
                        };
                        if let Some(st) = st {
                            made.extend(dnd.observed_status(W2, XS, true, st));
                        }
                    }
                    let made = made.iter().rev().find_map(|c| match c {
                        Cmd::SetActions {
                            offer,
                            actions,
                            preferred,
                        } if *offer == CELL_OFFER => Some((*actions, *preferred)),
                        _ => None,
                    });
                    let copy_if = if v & COPY != 0 { COPY } else { NONE };
                    let reachable = if record && i == 0 {
                        (pref == COPY && v & COPY != 0)
                            || (pref == NONE && (v & MOVE == 0 || v & ASK == 0))
                    } else {
                        pref == copy_if
                    };
                    assert_eq!(
                        made == Some((v, pref)),
                        reachable,
                        "record {record} P {p:#x} I {i:#x} V {v:#x} pref {pref:#x}: {made:?}"
                    );
                    if !reachable {
                        unreachable += 1;
                        continue;
                    }
                    for b2 in [false, true] {
                        for a in [NONE, COPY, MOVE, ASK] {
                            if a != NONE && a & v == 0 {
                                continue;
                            }
                            let mut m = dnd.clone();
                            assert!(m.held(p, b2).is_empty());
                            let cmds = m.offer_action(CELL_OFFER, a, 8);
                            let cell = format!(
                                "record {record} P {p:#x} I {i:#x} b2 {b2} V {v:#x} \
                                 pref {pref:#x} A {a:#x}: {cmds:?}"
                            );
                            let s = p | i;
                            let (mut np, mut ni) = (p, i);
                            apply_modifiers(&cmds, &mut np, &mut ni)
                                .unwrap_or_else(|e| panic!("{e}: {cell}"));
                            let fits = |c: u8| oracle_choose(oracle_user(c, b2), v, pref) == a;
                            if a == NONE || fits(s) {
                                assert!(cmds.is_empty(), "(1) {cell}");
                            } else {
                                let s2 = np | ni;
                                assert!(fits(s2), "(2) {cell}");
                                let min_changes = subsets
                                    .iter()
                                    .filter(|&&c| fits(c))
                                    .map(|&c| (c ^ s).count_ones())
                                    .min()
                                    .unwrap();
                                assert_eq!((s2 ^ s).count_ones(), min_changes, "(3) {cell}");
                                let min_physical = subsets
                                    .iter()
                                    .filter(|&&c| fits(c))
                                    .map(|&c| (p & !c).count_ones())
                                    .min()
                                    .unwrap();
                                assert_eq!((p & !np).count_ones(), min_physical, "(3b) {cell}");
                            }
                            assert_eq!(ni & p, 0, "(4) {cell}");
                            assert_eq!(m.injected(), ni, "the machine's books: {cell}");
                            assert!(m.offer_action(CELL_OFFER, a, 9).is_empty(), "(5) {cell}");
                            checked += 1;
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "mirror property: {checked} cells checked, {unreachable} (V, pref) settings unreachable"
    );
    assert!(checked > 1500, "{checked}");
}

/// RECORD: the X target's status that answers a mirrored modifier (the X
/// source asks for a move because X holds the injected Shift) does not become
/// the offer's preferred, or mutter would keep choosing move after the user
/// let Shift go (choose_action falls back to the preferred), and the Shift
/// would never go up. The base and the preferred stay frozen while a
/// modifier is held.
#[test]
fn with_record_a_status_answering_a_mirrored_modifier_keeps_the_preferred() {
    let own = OfferId(0xff00_0003);
    let mut dnd = Dnd::new(D, true);
    started(&mut dnd);
    offered(&mut dnd, own, &[URIS], ALL);
    enter(&mut dnd, own, Some(W2), 5);
    let copy = Cmd::SetActions {
        offer: own,
        actions: ALL,
        preferred: COPY,
    };
    assert!(
        dnd.observed_status(W2, XS, true, XAction::Copy)
            .contains(&copy)
    );
    assert_eq!(
        dnd.offer_action(own, MOVE, 6),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: true
        }]
    );
    // the X target answers the X source's move (it sees the Shift)
    let cmds = dnd.observed_status(W2, XS, true, XAction::Move);
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            Cmd::SetActions {
                preferred: MOVE,
                ..
            }
        )),
        "{cmds:?}"
    );
    // the user lets Shift go: mutter falls back to the preferred, copy
    assert_eq!(
        dnd.offer_action(own, COPY, 7),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: false
        }]
    );
    // with no modifier the target's own answer is the preferred again; it
    // injects nothing for the action mutter chose before (mutter chooses
    // again: move)
    assert!(dnd.observed_status(W2, XS, true, XAction::Copy).is_empty());
    assert_eq!(
        dnd.observed_status(W2, XS, true, XAction::Move),
        vec![Cmd::SetActions {
            offer: own,
            actions: ALL,
            preferred: MOVE,
        }]
    );
    assert!(dnd.offer_action(own, MOVE, 8).is_empty());
    assert_eq!(dnd.injected(), 0);
}

/// fb2 (ii): Control held before the press, Shift pressed mid-drag (the
/// bridge injects it) and let go: GNOME's copy comes from Control, so only
/// the Shift goes up; the user's Control stays down in X, as on GNOME's
/// Xwayland.
#[test]
fn a_tapped_shift_over_a_held_control_releases_only_the_shift() {
    let own = OfferId(0xff00_0003);
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    offered(&mut dnd, own, &[URIS], ALL);
    enter(&mut dnd, own, Some(W2), 5);
    assert!(dnd.held(4, false).is_empty());
    assert!(dnd.offer_action(own, COPY, 6).is_empty(), "Control's copy");
    assert_eq!(
        dnd.offer_action(own, MOVE, 7),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: true
        }]
    );
    assert_eq!(
        dnd.offer_action(own, COPY, 8),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: false
        }]
    );
    assert_eq!(dnd.injected(), 0);
}

/// fb2 (i): Shift held and an offer that cannot move: GNOME's copy is
/// choose_action's fallback, not the user letting Shift go, so the Shift
/// stays down in X.
#[test]
fn a_held_shift_the_offer_cannot_move_stays_down() {
    let own = OfferId(0xff00_0003);
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    offered(&mut dnd, own, &[URIS], COPY);
    assert!(
        enter(&mut dnd, own, Some(W2), 5).contains(&Cmd::SetActions {
            offer: own,
            actions: COPY,
            preferred: COPY
        })
    );
    assert!(dnd.held(1, false).is_empty());
    assert!(dnd.offer_action(own, COPY, 6).is_empty());
    assert_eq!(dnd.injected(), 0);
}

/// fb2 (ii): Shift and Control held before the press, Shift let go: only
/// the Shift goes up (Control explains GNOME's copy).
#[test]
fn shift_let_go_over_a_held_control_releases_only_the_shift() {
    let own = OfferId(0xff00_0003);
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    offered(&mut dnd, own, &[URIS], ALL);
    enter(&mut dnd, own, Some(W2), 5);
    assert!(dnd.held(1 | 4, false).is_empty());
    assert!(dnd.offer_action(own, MOVE, 6).is_empty(), "Shift wins");
    assert_eq!(
        dnd.offer_action(own, COPY, 7),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: false
        }]
    );
    assert_eq!(dnd.injected(), 0);
}

/// Every end path releases each injected modifier exactly once.
#[test]
fn injected_modifiers_are_released_exactly_once() {
    let own = OfferId(0xff00_0003);
    let setup = || {
        let mut dnd = Dnd::new(D, false);
        started(&mut dnd);
        offered(&mut dnd, own, &[URIS], ALL);
        enter(&mut dnd, own, Some(W2), 5);
        assert_eq!(
            dnd.offer_action(own, MOVE, 1),
            vec![Cmd::Modifier {
                which: Modifier::Shift,
                down: true
            }]
        );
        dnd
    };
    // the drag-ending enter without the key: released once
    let mut dnd = setup();
    assert_eq!(
        dnd.keyboard_enter(&[], &[(Modifier::Shift, 42)]),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: false
        }]
    );
    assert_eq!(
        dnd.keyboard_enter(&[], &[(Modifier::Shift, 42)]),
        Vec::new()
    );
    assert_eq!(dnd.release_injected(), Vec::new());
    // the enter still holds the key: it becomes an ordinary held key
    let mut dnd = setup();
    assert_eq!(
        dnd.keyboard_enter(&[42], &[(Modifier::Shift, 42)]),
        Vec::new()
    );
    assert_eq!(dnd.injected(), 0);
    assert_eq!(dnd.release_injected(), Vec::new());
    // no enter at all
    let mut dnd = setup();
    assert_eq!(
        dnd.release_injected(),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: false
        }]
    );
    assert_eq!(dnd.release_injected(), Vec::new());
}

/// N4: the drag-ending enter is compared with the keycode actually pressed,
/// not a fixed evdev code (a keymap change mid-drag).
#[test]
fn the_enter_knows_the_injected_modifiers_real_keycode() {
    let own = OfferId(0xff00_0003);
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    offered(&mut dnd, own, &[URIS], ALL);
    enter(&mut dnd, own, Some(W2), 5);
    assert_eq!(
        dnd.offer_action(own, MOVE, 1),
        vec![Cmd::Modifier {
            which: Modifier::Shift,
            down: true
        }]
    );
    // the Shift was pressed on evdev 9 (a swapped keymap): the enter holding
    // *that* key keeps it down, a fixed 42 would release it
    assert_eq!(
        dnd.keyboard_enter(&[9], &[(Modifier::Shift, 9)]),
        Vec::new()
    );
    assert_eq!(dnd.injected(), 0);
}

/// Escape: the X source gets the key before anything releases its buttons;
/// without Escape the cancel is exactly the old one.
#[test]
fn escape_cancels_the_x_source_before_the_release() {
    for over_own in [false, true] {
        let mut dnd = Dnd::new(D, false);
        started(&mut dnd);
        if over_own {
            let own = OfferId(0xff00_0003);
            offered(&mut dnd, own, &[URIS], ALL);
            enter(&mut dnd, own, Some(W2), 5);
        }
        dnd.source_cancelled(SRC, 10);
        let cmds = dnd.dispatch_done(10, true);
        assert_eq!(cmds.first(), Some(&Cmd::KeyEscape), "{cmds:?}");
        if over_own {
            assert!(
                !cmds.contains(&Cmd::ReleaseButtons),
                "the buttons wait for the X source's position"
            );
        } else {
            assert!(cmds.contains(&Cmd::ReleaseButtons));
        }
    }
    // never after the release
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    dnd.source_cancelled(SRC, 10);
    assert_eq!(
        dnd.dispatch_done(10, false).last(),
        Some(&Cmd::ReleaseButtons)
    );
    assert!(!dnd.dispatch_done(10, true).contains(&Cmd::KeyEscape));
}

// the exhaustive exploration

/// A budget from its fields, in [`Budget`]'s order: pointer moves, motions,
/// modifier changes, X statuses, X finished messages, X windows destroyed,
/// conversions, selection offers, foreign target answers, X source messages
/// to P, RECORD observations, selection losses, timeouts, shell grabs,
/// Wayland apps' drags, X app's drags.
fn budget(b: [u8; 16]) -> Budget {
    Budget {
        pointer: b[0],
        motion: b[1],
        modifiers: b[2],
        x_status: b[3],
        x_finished: b[4],
        x_gone: b[5],
        x_request: b[6],
        selection: b[7],
        foreign: b[8],
        p_msgs: b[9],
        observed: b[10],
        owner_lost: b[11],
        ticks: b[12],
        modal: b[13],
        drags: b[14],
        x_drags: b[15],
        popups: 0,
    }
}

fn inbound(actions: u32) -> (Scenario, bool) {
    (Scenario::Inbound { actions }, false)
}

fn both(actions: u32) -> (Scenario, bool) {
    (Scenario::Combined { actions }, false)
}

const OUT: (Scenario, bool) = (Scenario::Outbound, false);
const OUT_RECORD: (Scenario, bool) = (Scenario::Outbound, true);

fn explore_all(runs: &[((Scenario, bool), [u8; 16])], limit: usize) {
    for &((scenario, record), b) in runs {
        let t = std::time::Instant::now();
        let n = model::explore(World::new(scenario, record, budget(b)), limit)
            .unwrap_or_else(|e| panic!("{scenario:?} record {record} budget {b:?}: {e}"));
        eprintln!(
            "{scenario:?} record {record} budget {b:?}: {n} states in {:?}",
            t.elapsed()
        );
        assert!(n > 1000, "{n} states");
    }
}

/// Every order of a Wayland app's drag over two shown windows (versions 5
/// and 4, one with a proxy) and a header, and off them: enters and leaves,
/// motion, the user's modifiers, release, Escape; the X target's answers at
/// any time (every status, finished with and without success, the window
/// destroyed with its surfaces), conversions of the selection, a selection
/// offer, the bridge's timeouts, a second drag after the first; and every
/// interleaving of the bridge's requests with the compositor's events and
/// the user's input, for sources offering every action, copy and move, or
/// move only. No request is one mutter refuses or wayland.xml forbids, no
/// offer is destroyed while mutter still points to it, P is never mapped
/// during an XDND session of D's, and once things settle every offer is
/// destroyed (but one kept for mutter's sake) and every XDND session ended.
#[test]
fn no_event_order_makes_a_wayland_drag_over_shown_windows_send_a_wrong_request() {
    explore_all(
        &[
            // the drag's own races: pointer, modifiers, status, finish, timeouts
            (
                inbound(ALL),
                [2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 1, 1],
            ),
            // a target that changes its mind
            (
                inbound(COPY | MOVE),
                [1, 1, 1, 2, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 1],
            ),
            // destroyed targets and selection offers, a move-only source
            (
                inbound(MOVE),
                [2, 0, 0, 1, 1, 1, 0, 1, 0, 0, 0, 0, 1, 0, 1, 1],
            ),
            // conversions during and after the drag
            (
                inbound(ALL),
                [1, 1, 0, 1, 1, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1, 1],
            ),
            // a second drag while the first drop still finishes
            (
                inbound(COPY | MOVE),
                [1, 0, 0, 2, 2, 0, 1, 0, 0, 0, 0, 0, 1, 0, 2, 1],
            ),
        ],
        3_000_000,
    );
}

/// Every order of an X app's drag out of a shown window: the probe; the X
/// source's XDND to P at any time; the compositor's focus on other clients,
/// on another shown window, on a header or on nothing; the foreign target's
/// answers and its end of a drop; the user's modifiers, release and Escape;
/// the X source losing its selection; the bridge's timeouts; with and
/// without RECORD's view of the X target. No wrong request, and at rest the
/// source and every offer destroyed, the X buttons released once, P
/// unmapped and every drop on P answered once: after a drop on another
/// client, with what that client did, when it came before the client was
/// done or within X_DROP_WAIT after.
#[test]
fn no_event_order_makes_an_x_drag_send_a_wrong_request() {
    explore_all(
        &[
            (OUT, [2, 0, 0, 0, 0, 0, 0, 0, 2, 3, 0, 0, 1, 0, 0, 1]),
            (OUT, [2, 0, 1, 0, 0, 0, 0, 0, 1, 2, 0, 1, 1, 0, 0, 1]),
            (OUT_RECORD, [2, 0, 0, 0, 0, 0, 0, 0, 1, 2, 1, 0, 1, 0, 0, 1]),
        ],
        3_000_000,
    );
}

/// The budget of the combined world in CI: both drags, a status and a
/// finished message of an X target, a foreign target's answer, two messages
/// of the X source to P, a timeout.
const BOTH: [u8; 16] = [2, 0, 0, 1, 1, 0, 0, 0, 1, 2, 0, 0, 1, 0, 1, 1];

/// Every order of both drags in one world: a Wayland app's drag from a
/// foreign surface over the shown windows, and the user's press on W1 with
/// an X app's drag out of it, either first, so a drag's tail runs while the
/// other starts and `XdndSelection` changes hands (an X source taking it
/// from D while a drop still finishes, D taking it from the X source of a
/// drag that ended on the Wayland side), all with every interleaving of the
/// bridge's requests, the compositor's events and the X peers. Besides the
/// checks of the two worlds above: `XdndSelection` has one owner, D never
/// gives up one it does not own (it never gives it up at all), no
/// conversion of the X source's data runs once it lost the selection, and
/// what the bridge believes about D's ownership is the X server's.
#[test]
fn no_event_order_of_both_drags_in_one_world_makes_a_wrong_request() {
    explore_all(&[(both(ALL), BOTH)], 3_000_000);
}

/// The X drag with a shell grab that takes the pointer (and makes mutter
/// ignore a start_drag on its way) and with a shown window destroyed at any
/// time (the origin: mutter ends the drag; one the own offer is on: its
/// leave keeps the offer, which mutter still points to), with and without
/// RECORD; and the shell grab followed by a Wayland app's drag. At rest the X buttons are released, P unmapped, the source and
/// every offer destroyed but one kept for mutter's sake, and no offer was
/// destroyed while it was the current offer of a running drag.
#[test]
fn no_event_order_of_a_shell_grab_or_a_window_going_away_makes_a_wrong_request() {
    explore_all(
        &[
            (OUT, [2, 0, 0, 0, 0, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 1]),
            (OUT_RECORD, [2, 0, 0, 0, 0, 1, 0, 0, 0, 2, 1, 0, 1, 0, 0, 1]),
            // the shell grab, then a Wayland app's drag over a shown window
            (both(ALL), [2, 0, 0, 0, 1, 0, 0, 0, 1, 1, 0, 0, 1, 1, 1, 1]),
        ],
        3_000_000,
    );
}

/// The X drag with the held button's pointer on popups of the origin window
/// and back at any time (each an enter with no drag running yet), with the
/// foreign target's answers, RECORD's view and a shell grab: an enter that
/// crosses the start_drag ends no drag the compositor runs.
#[test]
fn no_event_order_of_a_popup_under_the_held_pointer_ends_a_running_drag() {
    for ((scenario, record), b) in [
        (OUT, [1, 0, 0, 0, 0, 0, 0, 0, 1, 2, 0, 0, 1, 0, 0, 1]),
        (OUT_RECORD, [1, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 0, 1, 0, 0, 1]),
        (OUT, [1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 1, 0, 1]),
    ] {
        let popups = Budget {
            popups: 2,
            ..budget(b)
        };
        let n = model::explore(World::new(scenario, record, popups), 3_000_000)
            .unwrap_or_else(|e| panic!("{scenario:?} record {record} budget {b:?}: {e}"));
        eprintln!("{scenario:?} record {record} budget {b:?}, popups: {n} states");
        assert!(n > 1000, "{n} states");
    }
}

/// Applies `steps`, each one enabled where it is taken, and between them
/// the requests and events in flight.
fn walk(w: &mut World, steps: &[model::Step]) {
    let drain = |w: &mut World| {
        while let Some(s) = w
            .steps()
            .into_iter()
            .find(|s| matches!(s, model::Step::Process | model::Step::Deliver))
        {
            w.apply(&s).unwrap();
        }
    };
    for s in steps {
        drain(w);
        assert!(w.steps().contains(s), "{s:?} is not enabled: {w:?}");
        w.apply(s).unwrap();
    }
    drain(w);
}

/// The Escape step's cancel and the drag-ending keyboard enter (KEY_ESC)
/// are one dispatch: the bridge presses Escape in X before it releases.
#[test]
fn an_escape_cancel_and_the_key_escape_enter_are_one_dispatch() {
    use model::{Step, Surf};
    let mut w = World::new(
        Scenario::Outbound,
        false,
        budget([1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 1]),
    );
    walk(
        &mut w,
        &[
            Step::XOwner,
            Step::PointerTo(Surf::Foreign),
            Step::PEnter,
            Step::Escape,
        ],
    );
    assert!(w.escape_pressed(), "{w:?}");
    assert!(!w.dnd.holds_buttons());
    assert!(w.dnd.injected() == 0);
    w.settle().and_then(|()| w.check_rest()).unwrap();
}

/// The combined world's budget holds both orders the exploration is for;
/// each path here is one it walks.
#[test]
fn the_combined_world_holds_both_orders() {
    use model::{Step, Surf};
    // an X drag cancelled over another client, its tail waiting for the X
    // source; then a Wayland drag enters W1: D takes XdndSelection and the
    // tail ends first
    let mut w = World::new(Scenario::Combined { actions: ALL }, false, budget(BOTH));
    walk(
        &mut w,
        &[
            Step::Press,
            Step::XOwner,
            Step::PointerTo(Surf::Foreign),
            Step::PEnter,
            Step::Escape,
            Step::Release,
        ],
    );
    assert!(!w.dnd.idle() && !w.dnd.holds_buttons(), "the tail: {w:?}");
    walk(
        &mut w,
        &[Step::ForeignDrag, Step::PointerTo(Surf::Content(W1))],
    );
    assert!(w.dnd.owns_selection());
    w.settle().and_then(|()| w.check_rest()).unwrap();
    // a Wayland drop on W1 still finishing; then an X drag takes
    // XdndSelection, and the old target's finish gives nothing up
    let mut w = World::new(Scenario::Combined { actions: ALL }, false, budget(BOTH));
    walk(
        &mut w,
        &[
            Step::ForeignDrag,
            Step::PointerTo(Surf::Content(W1)),
            Step::XStatus(W1, true, XAction::Copy),
            Step::Release,
            Step::Press,
            Step::XOwner,
        ],
    );
    assert!(!w.dnd.owns_selection() && !w.dnd.holds_buttons());
    walk(&mut w, &[Step::XFinished(W1, true, XAction::Copy)]);
    w.settle().and_then(|()| w.check_rest()).unwrap();
}

/// The budget of the two-X-drag world in CI: two presses on W1, each a
/// drag of the X app's, two pointer moves, two foreign target answers, two
/// messages of the X source to P, a timeout (the second drag can start
/// with fetched types, so it can follow the first one's drop on P).
const TWO_X: [u8; 16] = [2, 0, 0, 0, 0, 0, 0, 0, 2, 2, 0, 0, 1, 0, 0, 2];

/// Every order of two X drags out of W1, one after the other, the second
/// one starting in the first one's tail: the first one dropped on another
/// client (the Wayland target still reading, the X source's drop on P
/// waiting for its answer or not made yet) or, with RECORD, on a shown
/// window that has not finished; the user's next press and the X source
/// taking XdndSelection again with the same window at any point of that
/// tail. Besides the X drag's checks: the new drag is armed (mutter starts
/// a drag at every such notify), nothing of the old one reaches the X side
/// once the X source moved on (no conversion, no DELETE, no XdndFinished,
/// which would reach the new drag), P is unmapped at the X source's drop on
/// it or its leave after the release, and P is never left mapped over the
/// X screen after the release with nothing to end it.
///
/// D4's proof: exhaustive and large, so it is part of the deep run rather
/// than the default debug gate (where a loaded host can take over a minute).
/// It still runs in a release build, and explicitly with `--ignored`.
#[cfg_attr(debug_assertions, ignore = "exhaustive; run with --release")]
#[test]
fn no_event_order_of_two_x_drags_one_in_the_others_tail_makes_a_wrong_request() {
    explore_all(&[(OUT, TWO_X)], 3_000_000);
}

/// The same with RECORD, the first drag dropped on a shown window: the
/// second one starts while that window's XdndFinished is awaited.
#[test]
fn no_event_order_of_two_x_drags_with_record_makes_a_wrong_request() {
    explore_all(
        &[(OUT_RECORD, [2, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 0, 1, 0, 0, 2])],
        3_000_000,
    );
}

/// The two-X-drag world's budget holds the order it is for: an X drag
/// dropped on another client, the X source's drop on P (P unmapped then),
/// and while the Wayland target still reads, the user's next press and the
/// X source's next drag from the same window, which is armed and becomes a
/// Wayland drag of its own (its types fetched); the old target finishes
/// while settling, and reaches nothing.
#[test]
fn the_two_x_drag_world_holds_a_drag_in_the_last_ones_tail() {
    use model::{Step, Surf};
    let mut w = World::new(Scenario::Outbound, false, budget(TWO_X));
    walk(
        &mut w,
        &[
            Step::XOwner,
            Step::PointerTo(Surf::Foreign),
            Step::PEnter,
            Step::ForeignAccept(true),
            Step::ForeignActions(COPY | MOVE, MOVE),
            Step::Release,
            Step::PDrop,
        ],
    );
    assert!(!w.dnd.idle() && !w.dnd.holds_buttons(), "the tail: {w:?}");
    assert_eq!(w.dnd.deadline(), None, "P is unmapped: {w:?}");
    walk(&mut w, &[Step::Press, Step::XOwner]);
    assert!(w.dnd.armed(), "{w:?}");
    walk(
        &mut w,
        &[
            Step::PointerTo(Surf::Foreign),
            Step::Tick,
            Step::TypesFetched,
        ],
    );
    assert!(w.comp.dragging() && w.dnd.holds_buttons(), "{w:?}");
    w.settle().and_then(|()| w.check_rest()).unwrap();
}

/// A late answer to a type fetch in the two-X-drag world: the first drag's
/// probe fetches its types, the user lets go before the answer, the next
/// drag of the same window probes and fetches again, and the first answer
/// comes then. It starts nothing; the second answer starts the drag with the
/// second drag's types (the model's X source offers each drag its own, and
/// checks every source against them).
#[test]
fn the_two_x_drag_world_holds_a_late_answer_to_a_type_fetch() {
    use model::{Step, Surf};
    let mut w = World::new(
        Scenario::Outbound,
        false,
        budget([2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 2]),
    );
    walk(
        &mut w,
        &[
            Step::XOwner,
            Step::PointerTo(Surf::Foreign),
            Step::Tick,
            Step::Release,
            Step::Press,
            Step::XOwner,
            Step::PointerTo(Surf::Foreign),
            Step::Tick,
            Step::TypesFetched,
        ],
    );
    assert!(
        !w.dnd.holds_buttons() && !w.dnd.idle(),
        "the first answer started nothing, the probe goes on: {w:?}"
    );
    walk(&mut w, &[Step::TypesFetched]);
    assert!(w.comp.dragging() && w.dnd.holds_buttons(), "{w:?}");
    w.settle().and_then(|()| w.check_rest()).unwrap();
}

/// The same with larger budgets (some 30 minutes; the last seven have two
/// X drags, the second in the first one's tail): run with
/// `cargo test --release --features gnome,xvfb -- --ignored deep_`. The
/// largest (the fourth Wayland one) has some 39 M states: the limit leaves
/// room for model changes.
#[test]
#[ignore]
fn deep_exploration_of_both_directions() {
    explore_all(
        &[
            (
                inbound(COPY),
                [2, 0, 0, 2, 1, 0, 1, 0, 0, 0, 0, 0, 1, 0, 2, 1],
            ),
            (
                inbound(ALL),
                [2, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 1, 0, 1, 1],
            ),
            (OUT, [2, 0, 0, 0, 0, 1, 0, 0, 1, 2, 0, 0, 1, 1, 0, 1]),
            (both(ALL), [2, 0, 1, 1, 1, 0, 0, 0, 0, 2, 0, 0, 1, 0, 1, 1]),
            (both(ALL), [2, 0, 0, 1, 1, 1, 0, 0, 1, 2, 0, 0, 1, 1, 1, 1]),
            (
                both(COPY | MOVE),
                [2, 0, 0, 1, 1, 0, 1, 0, 1, 2, 0, 1, 1, 0, 1, 1],
            ),
            (
                inbound(ALL),
                [2, 1, 1, 2, 1, 0, 1, 0, 0, 0, 0, 0, 2, 0, 1, 1],
            ),
            (
                inbound(COPY | MOVE),
                [3, 1, 1, 1, 1, 0, 1, 0, 0, 0, 0, 0, 2, 0, 1, 1],
            ),
            (
                inbound(MOVE),
                [2, 1, 1, 2, 1, 1, 0, 1, 0, 0, 0, 0, 2, 0, 1, 1],
            ),
            (
                inbound(MOVE),
                [3, 1, 1, 1, 1, 1, 0, 1, 0, 0, 0, 0, 1, 0, 1, 1],
            ),
            (OUT, [2, 1, 1, 0, 0, 0, 0, 0, 2, 3, 0, 1, 2, 0, 0, 1]),
            (OUT, [3, 0, 0, 0, 0, 0, 0, 0, 1, 2, 0, 0, 1, 0, 0, 1]),
            (OUT_RECORD, [2, 0, 1, 0, 0, 0, 0, 0, 2, 3, 2, 1, 2, 0, 0, 1]),
            // two X drags, the second in the first one's tail
            (OUT, [2, 0, 0, 0, 0, 0, 0, 0, 2, 3, 0, 0, 1, 0, 0, 2]),
            (OUT, [2, 0, 0, 0, 0, 0, 0, 0, 2, 2, 0, 1, 1, 0, 0, 2]),
            (OUT, [2, 0, 1, 0, 0, 0, 0, 0, 2, 3, 0, 0, 2, 0, 0, 2]),
            (OUT_RECORD, [2, 0, 0, 0, 0, 0, 0, 0, 1, 3, 2, 0, 1, 0, 0, 2]),
            (OUT, [2, 0, 0, 0, 0, 1, 0, 0, 2, 2, 0, 0, 1, 1, 0, 2]),
            (both(ALL), [2, 0, 0, 0, 1, 0, 0, 0, 2, 3, 0, 0, 1, 0, 1, 2]),
            (
                both(COPY | MOVE),
                [2, 0, 0, 1, 1, 0, 0, 0, 2, 2, 0, 0, 1, 0, 1, 2],
            ),
        ],
        50_000_000,
    );
}

fn big_budget() -> Budget {
    Budget {
        popups: 3,
        ..budget([12, 12, 6, 12, 4, 2, 6, 2, 12, 12, 8, 1, 8, 1, 2, 2])
    }
}

/// Deeper than the exhaustive runs: long random paths with large budgets,
/// for both directions, each request checked when the compositor processes
/// it, each path's rest checked.
#[test]
fn long_random_event_orders_never_make_a_wrong_request() {
    for (i, (scenario, record)) in [
        inbound(ALL),
        inbound(COPY | MOVE),
        inbound(MOVE),
        OUT,
        OUT_RECORD,
        both(ALL),
        both(COPY | MOVE),
    ]
    .into_iter()
    .enumerate()
    {
        let w = World::new(scenario, record, big_budget());
        let n = model::random_walks(&w, 0x9e37_79b9_7f4a_7c15 ^ i as u64, 20_000, 150)
            .unwrap_or_else(|e| panic!("{scenario:?} record {record}: {e}"));
        eprintln!("{scenario:?} record {record}: {n} random steps");
        assert!(n > 200_000, "{n} steps");
    }
}

/// For sizing the explorations: `DND_BUDGET` as [`budget`]'s 16 fields,
/// comma-separated, and `DND_SCENARIO=in<actions>|out|outrec|both<actions>`.
#[test]
#[ignore]
fn explore_with_a_budget_from_the_environment() {
    let b: Vec<u8> = std::env::var("DND_BUDGET")
        .unwrap()
        .split(',')
        .map(|v| v.parse().unwrap())
        .collect();
    let sc = std::env::var("DND_SCENARIO").unwrap();
    let run = match sc.as_str() {
        "out" => OUT,
        "outrec" => OUT_RECORD,
        s if s.starts_with("both") => both(s.trim_start_matches("both").parse().unwrap()),
        s => inbound(s.trim_start_matches("in").parse().unwrap()),
    };
    explore_all(&[(run, b.try_into().unwrap())], 50_000_000);
}
