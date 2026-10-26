//! What XDND's actions and types are on the Wayland side, both ways, as
//! mutter's own Xwayland bridge maps them (`meta-xwayland-dnd.c`,
//! `meta-x11-selection.c`, `meta-selection-source-x11.c`, mutter 50.1), plus
//! the checks every string needs before it goes on the Wayland connection.

use super::codec::XAction;
use super::{ASK, COPY, MOVE, NONE};
use crate::util::wire;

/// The most types a drag carries over, either way. GTK and Qt offer about a
/// dozen; a source with thousands would only flood the connection (one
/// request per type on Wayland, one atom each on X).
pub const MAX_TYPES: usize = 256;

/// The Wayland action of an XDND action (`atom_to_action`): Copy and
/// Private are copies, Move and Ask themselves; Link, None and any other
/// atom are no action.
pub fn to_wl(a: XAction) -> u32 {
    match a {
        XAction::Copy | XAction::Private => COPY,
        XAction::Move => MOVE,
        XAction::Ask => ASK,
        XAction::None | XAction::Link | XAction::Other(_) => NONE,
    }
}

/// The XDND action of a set of Wayland actions (`action_to_atom`): copy if
/// it is one of them, else move, else ask.
pub fn to_x(actions: u32) -> XAction {
    if actions & COPY != 0 {
        XAction::Copy
    } else if actions & MOVE != 0 {
        XAction::Move
    } else if actions & ASK != 0 {
        XAction::Ask
    } else {
        XAction::None
    }
}

/// Whether a type name can travel on both sides: not empty (InternAtom of
/// an empty name), no control character (it is an identifier), and short
/// enough to go whole into `wl_data_source.offer` / `wl_data_offer.receive`
/// ([`wire::ident`]: no NUL, at most [`wire::OFFER`] bytes). Mutter passes
/// any name; one longer than a Wayland request can carry would end the
/// connection, so such a type is left out.
pub fn type_ok(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(char::is_control)
        && wire::ident(name, wire::OFFER).is_some()
        && wire::ident(name, wire::RECEIVE).is_some()
}

fn push_unique(v: &mut Vec<String>, s: &str) {
    if v.len() < MAX_TYPES && type_ok(s) && !v.iter().any(|t| t == s) {
        v.push(s.to_owned());
    }
}

/// Wayland -> X: the types of `XdndEnter` (inline up to three, else in
/// `XdndTypeList`): a Wayland source's mime types verbatim, as mutter sends
/// them (`xdnd_send_enter`), without the ones that are not valid names.
/// Mutter adds the `UTF8_STRING`/`STRING` aliases only to TARGETS, and so
/// does the bridge: a target that takes only `UTF8_STRING` refuses the drop
/// on GNOME's own Xwayland too.
pub fn enter_types(mimes: &[String]) -> Vec<String> {
    let mut v = Vec::new();
    for m in mimes {
        push_unique(&mut v, m);
    }
    v
}

/// The mime type a Wayland target names for `text/plain;charset=utf-8`'s
/// X counterpart, and the other way round.
pub const UTF8_MIME: &str = "text/plain;charset=utf-8";
/// The mime type `STRING` stands for.
pub const STRING_MIME: &str = "text/plain";

/// Wayland -> X: the reply to a TARGETS conversion of `XdndSelection`
/// (`mimetypes_to_bytes`): the types, then `UTF8_STRING` for
/// `text/plain;charset=utf-8` and `STRING` for `text/plain` when the source
/// does not offer those names itself, then TARGETS and TIMESTAMP.
pub fn targets(mimes: &[String]) -> Vec<String> {
    let mut v = enter_types(mimes);
    let has = |v: &[String], s: &str| v.iter().any(|t| t == s);
    if has(&v, UTF8_MIME) && !has(&v, "UTF8_STRING") {
        v.push("UTF8_STRING".to_owned());
    }
    if has(&v, STRING_MIME) && !has(&v, "STRING") {
        v.push("STRING".to_owned());
    }
    v.push("TARGETS".to_owned());
    v.push("TIMESTAMP".to_owned());
    v
}

/// How a SelectionRequest on `XdndSelection` (the bridge's window owns it
/// during a Wayland drag over a shown X window) is answered.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Serve {
    /// An ATOM list of these names ([`targets`]).
    Targets(Vec<String>),
    /// The ownership time, as a 32-bit INTEGER. Mutter lists TIMESTAMP and
    /// then refuses it; ICCCM 2.6.2 says an owner answers it, and the bridge
    /// does what it lists.
    Timestamp,
    /// Success with no data: the end of a move, which the Wayland source
    /// carries out itself (`DELETE` in `meta_x11_selection_handle_selection_request`).
    Delete,
    /// The data of this mime type, from `wl_data_offer.receive`.
    Receive(String),
    /// A refusal (property None): MULTIPLE (mutter has none either), or a
    /// type the source does not offer.
    Refuse,
}

/// Wayland -> X: the answer to a conversion of `XdndSelection` to target
/// `name`, for a Wayland source offering `mimes`
/// (`meta_x11_selection_find_target`): the name itself when it is offered,
/// `UTF8_STRING` as `text/plain;charset=utf-8` and `STRING` as `text/plain`.
pub fn serve(mimes: &[String], name: &str) -> Serve {
    let offered = enter_types(mimes);
    let has = |s: &str| offered.iter().any(|t| t == s);
    match name {
        "TARGETS" => Serve::Targets(targets(mimes)),
        "TIMESTAMP" => Serve::Timestamp,
        "DELETE" => Serve::Delete,
        "MULTIPLE" => Serve::Refuse,
        n if has(n) => Serve::Receive(n.to_owned()),
        "UTF8_STRING" if has(UTF8_MIME) => Serve::Receive(UTF8_MIME.to_owned()),
        "STRING" if has(STRING_MIME) => Serve::Receive(STRING_MIME.to_owned()),
        _ => Serve::Refuse,
    }
}

/// The mime type a drop target accepts (`wl_data_offer.accept`): the
/// source's first one that the request can carry. Which type is named does
/// not decide anything for an offer of version 3 (only whether one is), and
/// the X target picks the type it converts to itself.
pub fn accept_mime(mimes: &[String]) -> Option<&str> {
    mimes
        .iter()
        .map(String::as_str)
        .find(|m| type_ok(m) && wire::ident(m, wire::ACCEPT).is_some())
}

/// X -> Wayland: the mime types of the bridge's `wl_data_source` for an X
/// source with types `names` (from `XdndEnter` or `XdndTypeList`): each name
/// verbatim, with `text/plain;charset=utf-8` before `UTF8_STRING` (mutter's
/// `meta_xwayland_data_source_fetch_mimetype_list`; it does this only for a
/// type list, the bridge for inline types too, so the same source offers
/// the same types however it announced them). Names that cannot travel are
/// left out, duplicates once.
pub fn source_mimes(names: &[String]) -> Vec<String> {
    let mut v = Vec::new();
    for n in names {
        if n == "UTF8_STRING" {
            push_unique(&mut v, UTF8_MIME);
        }
        push_unique(&mut v, n);
    }
    v
}

/// X -> Wayland: the X target to convert `XdndSelection` to for a Wayland
/// target's `send(mime)` (`meta_selection_source_x11_read_async`):
/// `text/plain` as `STRING` and `text/plain;charset=utf-8` as `UTF8_STRING`
/// when the X source has those, else the mime type itself.
pub fn x_target<'a>(names: &[String], mime: &'a str) -> &'a str {
    let has = |s: &str| names.iter().any(|n| n == s);
    if mime == STRING_MIME && has("STRING") {
        "STRING"
    } else if mime == UTF8_MIME && has("UTF8_STRING") {
        "UTF8_STRING"
    } else {
        mime
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xvfb::dnd::ALL;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    /// mutter's `atom_to_action` and `action_to_atom`, every input.
    #[test]
    fn actions_map_as_mutter_maps_them() {
        assert_eq!(to_wl(XAction::Copy), COPY);
        assert_eq!(to_wl(XAction::Private), COPY);
        assert_eq!(to_wl(XAction::Move), MOVE);
        assert_eq!(to_wl(XAction::Ask), ASK);
        assert_eq!(to_wl(XAction::Link), NONE);
        assert_eq!(to_wl(XAction::None), NONE);
        assert_eq!(to_wl(XAction::Other(1234)), NONE);
        let want = [
            XAction::None,
            XAction::Copy,
            XAction::Move,
            XAction::Copy,
            XAction::Ask,
            XAction::Copy,
            XAction::Move,
            XAction::Copy,
        ];
        for mask in 0..=ALL {
            assert_eq!(to_x(mask), want[mask as usize], "mask {mask}");
        }
        // an X action that maps to a Wayland one maps back to its own kind
        for a in [XAction::Copy, XAction::Move, XAction::Ask] {
            assert_eq!(to_x(to_wl(a)), a);
        }
    }

    #[test]
    fn enter_types_are_the_mime_types_verbatim() {
        let m = s(&["text/uri-list", "text/plain;charset=utf-8", "text/plain"]);
        assert_eq!(enter_types(&m), m, "no UTF8_STRING/STRING aliases (mutter)");
        let dup = s(&["a/b", "a/b", "", "c\u{7}d", "e/f"]);
        assert_eq!(enter_types(&dup), s(&["a/b", "e/f"]));
        let many: Vec<String> = (0..1000).map(|i| format!("x/{i}")).collect();
        assert_eq!(enter_types(&many).len(), MAX_TYPES);
    }

    #[test]
    fn targets_are_mutters_list() {
        let m = s(&["text/plain;charset=utf-8", "text/plain", "text/html"]);
        assert_eq!(
            targets(&m),
            s(&[
                "text/plain;charset=utf-8",
                "text/plain",
                "text/html",
                "UTF8_STRING",
                "STRING",
                "TARGETS",
                "TIMESTAMP"
            ])
        );
        // aliases only once
        let m = s(&["text/plain", "STRING"]);
        assert_eq!(
            targets(&m),
            s(&["text/plain", "STRING", "TARGETS", "TIMESTAMP"])
        );
        assert_eq!(targets(&[]), s(&["TARGETS", "TIMESTAMP"]));
    }

    #[test]
    fn a_conversion_names_an_offered_type_or_an_alias_of_one() {
        let m = s(&["text/uri-list", "text/plain;charset=utf-8", "text/plain"]);
        assert_eq!(
            serve(&m, "text/uri-list"),
            Serve::Receive("text/uri-list".into())
        );
        assert_eq!(serve(&m, "UTF8_STRING"), Serve::Receive(UTF8_MIME.into()));
        assert_eq!(serve(&m, "STRING"), Serve::Receive(STRING_MIME.into()));
        assert_eq!(serve(&m, "DELETE"), Serve::Delete);
        assert_eq!(serve(&m, "TIMESTAMP"), Serve::Timestamp);
        assert_eq!(serve(&m, "MULTIPLE"), Serve::Refuse);
        assert_eq!(serve(&m, "image/png"), Serve::Refuse);
        assert_eq!(serve(&m, "TARGETS"), Serve::Targets(targets(&m)));
        // without the mime types there are no aliases
        let png = s(&["image/png"]);
        assert_eq!(serve(&png, "UTF8_STRING"), Serve::Refuse);
        assert_eq!(serve(&png, "STRING"), Serve::Refuse);
        // a source that offers the X name itself gets it verbatim
        let x = s(&["UTF8_STRING", UTF8_MIME]);
        assert_eq!(
            serve(&x, "UTF8_STRING"),
            Serve::Receive("UTF8_STRING".into())
        );
        // a type that cannot travel is never received
        let long = "x".repeat(wire::RECEIVE + 1);
        assert_eq!(serve(std::slice::from_ref(&long), &long), Serve::Refuse);
    }

    #[test]
    fn the_accepted_type_is_the_first_one_the_request_can_carry() {
        assert_eq!(accept_mime(&s(&["a/b", "c/d"])), Some("a/b"));
        assert_eq!(accept_mime(&[]), None);
        // accept(serial, mime) carries 4 bytes more than offer(mime)
        let longest = "y".repeat(wire::ACCEPT);
        let too_long = "z".repeat(wire::ACCEPT + 1);
        assert!(too_long.len() <= wire::OFFER, "fits offer, not accept");
        assert_eq!(
            accept_mime(&[too_long.clone(), longest.clone()]),
            Some(longest.as_str())
        );
        assert_eq!(accept_mime(&[too_long]), None);
        assert_eq!(accept_mime(&s(&["", "a\0b"])), None);
    }

    #[test]
    fn an_x_sources_types_are_offered_verbatim_with_the_utf8_mime_type() {
        let names = s(&[
            "UTF8_STRING",
            "COMPOUND_TEXT",
            "TEXT",
            "STRING",
            "text/plain",
        ]);
        assert_eq!(
            source_mimes(&names),
            s(&[
                UTF8_MIME,
                "UTF8_STRING",
                "COMPOUND_TEXT",
                "TEXT",
                "STRING",
                "text/plain"
            ])
        );
        // the alias once, also when the source lists it itself
        let names = s(&[UTF8_MIME, "UTF8_STRING"]);
        assert_eq!(source_mimes(&names), s(&[UTF8_MIME, "UTF8_STRING"]));
        let names = s(&["text/uri-list", "application/x-rootwindow-drop"]);
        assert_eq!(source_mimes(&names), names, "passed through");
        // names that cannot travel are left out
        let long = "n".repeat(wire::OFFER + 1);
        let names = vec![long, "a\0b".to_owned(), String::new(), "ok/1".to_owned()];
        assert_eq!(source_mimes(&names), s(&["ok/1"]));
        let many: Vec<String> = (0..1000).map(|i| format!("x/{i}")).collect();
        assert_eq!(source_mimes(&many).len(), MAX_TYPES);
    }

    #[test]
    fn a_wayland_targets_type_is_converted_as_mutter_converts_it() {
        let names = s(&["UTF8_STRING", "STRING", "text/uri-list"]);
        assert_eq!(x_target(&names, STRING_MIME), "STRING");
        assert_eq!(x_target(&names, UTF8_MIME), "UTF8_STRING");
        assert_eq!(x_target(&names, "text/uri-list"), "text/uri-list");
        let bare = s(&["text/plain"]);
        assert_eq!(x_target(&bare, STRING_MIME), "text/plain");
        assert_eq!(x_target(&bare, UTF8_MIME), UTF8_MIME);
    }

    #[test]
    fn a_type_is_valid_only_when_both_sides_can_carry_it() {
        assert!(type_ok("text/plain;charset=utf-8"));
        assert!(type_ok("application/x-qt-image"));
        assert!(!type_ok(""));
        assert!(!type_ok("a\nb"));
        assert!(!type_ok("a\0b"));
        assert!(type_ok(&"m".repeat(wire::OFFER)));
        assert!(!type_ok(&"m".repeat(wire::OFFER + 1)));
    }
}
