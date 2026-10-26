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
    dnd.offer_action(id, NONE);
    dnd.offer_source_actions(id, source);
}

fn enter(dnd: &mut Dnd, id: OfferId, window: Option<XWindow>, now: Millis) -> Vec<Cmd> {
    dnd.enter(
        Enter {
            serial: 42,
            offer: Some(id),
            window,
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

/// Nautilus' file over a GTK 3 window: XdndEnter with the types verbatim,
/// positions one at a time asking for the compositor's choice, the target's
/// status as accept + preferred action, the drop, and finish once the
/// target says it is done.
#[test]
fn a_wayland_drag_over_a_shown_window_speaks_xdnd_as_mutter_does() {
    let mut dnd = Dnd::new(D, false);
    let mimes = [URIS, UTF8, "text/plain", "text/x-moz-url"];
    offered(&mut dnd, OFFER, &mimes, COPY | MOVE);
    assert_eq!(
        enter(&mut dnd, OFFER, Some(W1), 0),
        vec![
            Cmd::OwnSelection,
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
    // the compositor's choice arrives; a motion waits for the status
    dnd.offer_action(OFFER, COPY);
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
    dnd.transfer_done(OFFER, 20);
    assert_eq!(
        dnd.finished(W1, true, XAction::Copy),
        vec![
            set(COPY, COPY),
            Cmd::Finish { offer: OFFER },
            Cmd::DestroyOffer { offer: OFFER },
            Cmd::DisownSelection,
        ]
    );
    assert!(dnd.idle());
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
            Cmd::DisownSelection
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
            Cmd::DisownSelection
        ]
    );
    // a late status of that session changes nothing
    assert!(dnd.status(W1, true, XAction::Copy, 1).is_empty());
    assert!(dnd.idle());
}

#[test]
fn a_header_or_a_window_without_xdnd_is_no_drop_target() {
    for window in [None, Some(0x777)] {
        let mut dnd = Dnd::new(D, false);
        offered(&mut dnd, OFFER, &[URIS], ALL);
        assert!(enter(&mut dnd, OFFER, window, 0).is_empty(), "{window:?}");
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
    dnd.offer_action(OFFER, ASK);
    assert_eq!(
        dnd.status(W1, true, XAction::Ask, 1),
        vec![accept(URIS), set(ALL, ASK)]
    );
    assert_eq!(
        dnd.motion((5, 5), 2, 2),
        vec![Cmd::SendPosition {
            to: w1(),
            root: (5, 5),
            time: 2,
            action: XAction::Ask
        }]
    );
    dnd.drop(9, 3);
    assert_eq!(
        dnd.finished(W1, true, XAction::Move),
        vec![
            set(MOVE, MOVE),
            Cmd::Finish { offer: OFFER },
            Cmd::DestroyOffer { offer: OFFER },
            Cmd::DisownSelection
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
        vec![Cmd::DestroyOffer { offer: OFFER }, Cmd::DisownSelection]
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
    dnd.transfer_done(OFFER, 20_000);
    assert_eq!(dnd.deadline(), Some(20_000 + FINISH_TIMEOUT));
    assert_eq!(
        dnd.tick(20_000 + FINISH_TIMEOUT),
        vec![Cmd::DestroyOffer { offer: OFFER }, Cmd::DisownSelection]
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
    assert_eq!(dnd.source_drop_performed(SRC), vec![Cmd::ReleaseButtons]);
    assert!(!dnd.holds_buttons());
    assert!(
        dnd.p_drop(XS, 2).is_empty(),
        "answered when the target finishes"
    );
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
        vec![
            Cmd::DestroySource { source: SRC },
            Cmd::SendFinished {
                to: XS,
                version: 5,
                accepted: true,
                action: XAction::Copy
            },
            Cmd::UnmapProxy,
        ]
    );
    assert!(dnd.idle());
    // what mutter's selection source does after the finish changes nothing
    assert!(dnd.source_cancelled(SRC, 4).is_empty());
}

#[test]
fn a_move_deletes_the_x_sources_data_before_it_is_told() {
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    dnd.source_target(SRC, Some(URIS));
    dnd.source_action(SRC, MOVE);
    dnd.source_drop_performed(SRC);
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
            vec![
                Cmd::DestroySource { source: SRC },
                status(false, XAction::None),
                Cmd::ReleaseButtons
            ]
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
    dnd.offer_action(own, COPY);
    assert_eq!(
        dnd.drop(9, 7),
        vec![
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
    dnd.offer_action(own, MOVE);
    assert_eq!(dnd.drop(9, 7), vec![Cmd::ReleaseButtons]);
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
                Cmd::MapProxy,
                Cmd::NudgePointer
            ]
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
        vec![Cmd::FetchTypes { owner: XS }]
    );
    let cmds = dnd.types_fetched(strings(&[URIS]));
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
    // no leave, no event: the pointer still has its focus and gets the release
    assert_eq!(
        dnd.button_released(),
        (
            true,
            vec![Cmd::DestroySource { source: SRC }, Cmd::UnmapProxy]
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
fn reset_destroys_every_offer_and_source_and_releases() {
    let mut dnd = Dnd::new(D, false);
    offered(&mut dnd, OFFER, &[URIS], ALL);
    enter(&mut dnd, OFFER, Some(W1), 0);
    let mut dnd2 = dnd.clone();
    let cmds = dnd2.reset();
    assert_eq!(
        cmds,
        vec![
            Cmd::SendLeave { to: w1() },
            Cmd::DestroyOffer { offer: OFFER },
            Cmd::DisownSelection
        ]
    );
    assert!(dnd2.idle());
    let mut dnd = Dnd::new(D, false);
    started(&mut dnd);
    let cmds = dnd.reset();
    assert!(
        cmds.contains(&Cmd::ReleaseButtons) && cmds.contains(&Cmd::DestroySource { source: SRC })
    );
    assert!(dnd.idle());
}

// the exhaustive exploration

/// A budget from its fields, in [`Budget`]'s order: pointer moves, motions,
/// modifier changes, X statuses, X finished messages, X windows destroyed,
/// conversions, selection offers, foreign target answers, X source messages
/// to P, RECORD observations, selection losses, timeouts.
fn budget(b: [u8; 13]) -> Budget {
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
    }
}

fn inbound(actions: u32) -> (Scenario, bool) {
    (Scenario::Inbound { actions }, false)
}

const OUT: (Scenario, bool) = (Scenario::Outbound, false);
const OUT_RECORD: (Scenario, bool) = (Scenario::Outbound, true);

fn explore_all(runs: &[((Scenario, bool), [u8; 13])], limit: usize) {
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
/// destroyed), conversions of the selection, a selection offer, the
/// bridge's timeouts; and every interleaving of the bridge's requests with
/// the compositor's events and the user's input, for sources offering
/// every action, copy and move, or move only. No request is one mutter
/// refuses or wayland.xml forbids, and once things settle every offer is
/// destroyed, every XDND session ended and XdndSelection given up.
#[test]
fn no_event_order_makes_a_wayland_drag_over_shown_windows_send_a_wrong_request() {
    explore_all(
        &[
            // the drag's own races: pointer, modifiers, status, finish, timeouts
            (inbound(ALL), [2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 2]),
            // a target that changes its mind
            (
                inbound(COPY | MOVE),
                [1, 1, 1, 2, 1, 0, 0, 0, 0, 0, 0, 0, 1],
            ),
            // destroyed targets and selection offers, a move-only source
            (inbound(MOVE), [2, 0, 0, 1, 1, 1, 0, 1, 0, 0, 0, 0, 1]),
            // conversions during and after the drag
            (inbound(ALL), [1, 1, 0, 1, 1, 0, 1, 0, 0, 0, 0, 0, 1]),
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
/// unmapped and every drop on P answered once.
#[test]
fn no_event_order_makes_an_x_drag_send_a_wrong_request() {
    explore_all(
        &[
            (OUT, [2, 0, 0, 0, 0, 0, 0, 0, 2, 3, 0, 0, 1]),
            (OUT, [2, 0, 1, 0, 0, 0, 0, 0, 1, 2, 0, 1, 1]),
            (OUT_RECORD, [2, 0, 0, 0, 0, 0, 0, 0, 1, 2, 1, 0, 1]),
        ],
        3_000_000,
    );
}

/// The same with larger budgets, about 70 million states in all (some 10
/// minutes): run with
/// `cargo test --release --features gnome,xvfb -- --ignored deep_`.
#[test]
#[ignore]
fn deep_exploration_of_both_directions() {
    explore_all(
        &[
            (inbound(ALL), [2, 1, 1, 2, 1, 0, 1, 0, 0, 0, 0, 0, 2]),
            (
                inbound(COPY | MOVE),
                [3, 1, 1, 1, 1, 0, 1, 0, 0, 0, 0, 0, 2],
            ),
            (inbound(MOVE), [2, 1, 1, 2, 1, 1, 0, 1, 0, 0, 0, 0, 2]),
            (inbound(MOVE), [3, 1, 1, 1, 1, 1, 0, 1, 0, 0, 0, 0, 1]),
            (OUT, [2, 1, 1, 0, 0, 0, 0, 0, 2, 3, 0, 1, 2]),
            (OUT, [3, 0, 0, 0, 0, 0, 0, 0, 1, 2, 0, 0, 1]),
            (OUT_RECORD, [2, 0, 1, 0, 0, 0, 0, 0, 2, 3, 2, 1, 2]),
        ],
        40_000_000,
    );
}

fn big_budget() -> Budget {
    budget([12, 12, 6, 12, 4, 2, 6, 2, 12, 12, 8, 1, 8])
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

/// For sizing the explorations: `DND_BUDGET` as [`budget`]'s 13 fields,
/// comma-separated, and `DND_SCENARIO=in<actions>|out|outrec`.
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
        s => inbound(s.trim_start_matches("in").parse().unwrap()),
    };
    explore_all(&[(run, b.try_into().unwrap())], 50_000_000);
}
