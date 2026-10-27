//! The XDND wire format: the six ClientMessages, the actions, and the
//! properties a source or a target reads (`XdndAware`, `XdndProxy`,
//! `XdndTypeList`), for protocol versions 3 to 5.
//!
//! Every message is a ClientMessage of format 32 whose `window` field names
//! the *target* window (the top-level under the pointer, also when the event
//! is sent to its proxy) for the source's messages, and the *source* window
//! for the target's. `data.l` per message (XDND specification, version 5):
//!
//! | message      | `l[0]` | `l[1]`                                     | `l[2]`        | `l[3]`      | `l[4]` |
//! |--------------|--------|--------------------------------------------|---------------|-------------|--------|
//! | XdndEnter    | source | bit 0: more than 3 types; bits 24-31: version | type 1     | type 2      | type 3 |
//! | XdndPosition | source | reserved                                   | `x << 16 \| y` (root) | time | action |
//! | XdndStatus   | target | bit 0: accept; bit 1: want positions inside the rectangle | `x << 16 \| y` | `w << 16 \| h` | action (None if refused) |
//! | XdndLeave    | source | reserved                                   |               |             |        |
//! | XdndDrop     | source | reserved                                   | time          |             |        |
//! | XdndFinished | target | bit 0: accepted and performed (version 5)  | action (version 5) |        |        |
//!
//! Version 3 put `XdndAware` on top-level windows only and is the oldest one
//! a compliant peer has to speak; version 4 added `XdndProxy`; version 5 the
//! two `XdndFinished` fields. A source speaks the lower of its version and
//! the target's `XdndAware`. Unused fields and bits are zero on encode and
//! ignored on decode; a finished message of a version below 5 counts as
//! accepted, whatever its bit says.

use super::{Atom, XWindow};

/// The XDND version the bridge speaks (`XdndAware` of its windows), as mutter
/// does (`XDND_VERSION` in `meta-xwayland-dnd.c`).
pub const VERSION: u8 = 5;
/// The oldest version the bridge speaks: version 3 changed where `XdndAware`
/// is set, and peers older than that are not XDND-compliant any more.
pub const MIN_VERSION: u8 = 3;

/// The atoms XDND uses, interned on the X connection that speaks it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Atoms {
    pub selection: Atom,
    pub aware: Atom,
    pub proxy: Atom,
    pub type_list: Atom,
    pub enter: Atom,
    pub position: Atom,
    pub status: Atom,
    pub leave: Atom,
    pub drop: Atom,
    pub finished: Atom,
    pub copy: Atom,
    pub move_: Atom,
    pub link: Atom,
    pub ask: Atom,
    pub private: Atom,
}

impl Atoms {
    /// The atom names, in the order [`Atoms::from_interned`] takes them.
    pub const NAMES: [&'static str; 15] = [
        "XdndSelection",
        "XdndAware",
        "XdndProxy",
        "XdndTypeList",
        "XdndEnter",
        "XdndPosition",
        "XdndStatus",
        "XdndLeave",
        "XdndDrop",
        "XdndFinished",
        "XdndActionCopy",
        "XdndActionMove",
        "XdndActionLink",
        "XdndActionAsk",
        "XdndActionPrivate",
    ];

    /// The atoms of [`Atoms::NAMES`], interned in that order.
    pub fn from_interned(a: [Atom; 15]) -> Atoms {
        Atoms {
            selection: a[0],
            aware: a[1],
            proxy: a[2],
            type_list: a[3],
            enter: a[4],
            position: a[5],
            status: a[6],
            leave: a[7],
            drop: a[8],
            finished: a[9],
            copy: a[10],
            move_: a[11],
            link: a[12],
            ask: a[13],
            private: a[14],
        }
    }

    /// The atom of `action` (`None` is the atom None, 0).
    pub fn action_atom(&self, action: XAction) -> Atom {
        match action {
            XAction::None => 0,
            XAction::Copy => self.copy,
            XAction::Move => self.move_,
            XAction::Link => self.link,
            XAction::Ask => self.ask,
            XAction::Private => self.private,
            XAction::Other(a) => a,
        }
    }

    /// The action an atom names; an atom that is none of the five actions is
    /// kept as `Other`.
    pub fn action(&self, atom: Atom) -> XAction {
        match atom {
            0 => XAction::None,
            a if a == self.copy => XAction::Copy,
            a if a == self.move_ => XAction::Move,
            a if a == self.link => XAction::Link,
            a if a == self.ask => XAction::Ask,
            a if a == self.private => XAction::Private,
            a => XAction::Other(a),
        }
    }
}

/// An XDND action: the five atoms of the specification, the atom None, or
/// some other atom a peer sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum XAction {
    None,
    Copy,
    Move,
    Link,
    Ask,
    Private,
    Other(Atom),
}

/// A rectangle of an `XdndStatus`, in root coordinates: "send no other
/// XdndPosition while the pointer is inside it" (unless the target asked for
/// positions). Empty: send one on the next motion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i16,
    pub y: i16,
    pub w: u16,
    pub h: u16,
}

/// One XDND message, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Xdnd {
    Enter {
        source: XWindow,
        version: u8,
        /// More than three types: the full list is `XdndTypeList` on the
        /// source window.
        more_types: bool,
        /// The first three types, None (0) where unused.
        types: [Atom; 3],
    },
    Position {
        source: XWindow,
        /// The pointer, in root coordinates.
        root: (i16, i16),
        /// The time to convert `XdndSelection` with while dragging.
        time: u32,
        /// The action the user asked for.
        action: XAction,
    },
    Status {
        target: XWindow,
        accept: bool,
        want_position: bool,
        rect: Rect,
        action: XAction,
    },
    Leave {
        source: XWindow,
    },
    Drop {
        source: XWindow,
        /// The time to convert `XdndSelection` with for the drop.
        time: u32,
    },
    Finished {
        target: XWindow,
        /// Bit 0 of `l[1]`: meaningful from version 5 on (see [`Xdnd::succeeded`]).
        accepted: bool,
        /// `l[2]`, the action performed (version 5).
        action: XAction,
    },
}

/// A ClientMessage's `type`, `format` and `data.l`, as they are on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Message {
    /// The ClientMessage's `window` field.
    pub window: XWindow,
    pub type_: Atom,
    pub format: u8,
    pub data: [u32; 5],
}

/// Packs a root position as XDND does: x in the high 16 bits, y in the low.
pub fn pack_point(p: (i16, i16)) -> u32 {
    (u32::from(p.0 as u16) << 16) | u32::from(p.1 as u16)
}

/// The position `pack_point` packed.
pub fn unpack_point(v: u32) -> (i16, i16) {
    ((v >> 16) as u16 as i16, v as u16 as i16)
}

impl Xdnd {
    /// The XDND message `m` is, or `None` when it is not one: another type, a
    /// format other than 32, or an `XdndEnter` of a version the bridge does
    /// not speak (below 3: not compliant; above 5: the specification says to
    /// ignore such a source).
    pub fn decode(atoms: &Atoms, m: &Message) -> Option<Xdnd> {
        if m.format != 32 || m.type_ == 0 {
            return None;
        }
        let l = m.data;
        let t = m.type_;
        Some(if t == atoms.enter {
            let version = (l[1] >> 24) as u8;
            if !(MIN_VERSION..=VERSION).contains(&version) {
                return None;
            }
            Xdnd::Enter {
                source: l[0],
                version,
                more_types: l[1] & 1 != 0,
                types: [l[2], l[3], l[4]],
            }
        } else if t == atoms.position {
            Xdnd::Position {
                source: l[0],
                root: unpack_point(l[2]),
                time: l[3],
                action: atoms.action(l[4]),
            }
        } else if t == atoms.status {
            let (x, y) = unpack_point(l[2]);
            Xdnd::Status {
                target: l[0],
                accept: l[1] & 1 != 0,
                want_position: l[1] & 2 != 0,
                rect: Rect {
                    x,
                    y,
                    w: (l[3] >> 16) as u16,
                    h: l[3] as u16,
                },
                action: atoms.action(l[4]),
            }
        } else if t == atoms.leave {
            Xdnd::Leave { source: l[0] }
        } else if t == atoms.drop {
            Xdnd::Drop {
                source: l[0],
                time: l[2],
            }
        } else if t == atoms.finished {
            Xdnd::Finished {
                target: l[0],
                accepted: l[1] & 1 != 0,
                action: atoms.action(l[2]),
            }
        } else {
            return None;
        })
    }

    /// The message to send to `window` (the ClientMessage's `window` field)
    /// in protocol `version` (clamped to 3..=5). Version only changes
    /// `XdndFinished`, whose two fields are zero below version 5, and the
    /// version field of `XdndEnter`, which carries `version` itself.
    pub fn encode(&self, atoms: &Atoms, window: XWindow, version: u8) -> Message {
        let version = version.clamp(MIN_VERSION, VERSION);
        let (type_, data) = match *self {
            Xdnd::Enter {
                source,
                more_types,
                types,
                ..
            } => (
                atoms.enter,
                [
                    source,
                    (u32::from(version) << 24) | u32::from(more_types),
                    types[0],
                    types[1],
                    types[2],
                ],
            ),
            Xdnd::Position {
                source,
                root,
                time,
                action,
            } => (
                atoms.position,
                [source, 0, pack_point(root), time, atoms.action_atom(action)],
            ),
            Xdnd::Status {
                target,
                accept,
                want_position,
                rect,
                action,
            } => (
                atoms.status,
                [
                    target,
                    u32::from(accept) | (u32::from(want_position) << 1),
                    pack_point((rect.x, rect.y)),
                    (u32::from(rect.w) << 16) | u32::from(rect.h),
                    atoms.action_atom(action),
                ],
            ),
            Xdnd::Leave { source } => (atoms.leave, [source, 0, 0, 0, 0]),
            Xdnd::Drop { source, time } => (atoms.drop, [source, 0, time, 0, 0]),
            Xdnd::Finished {
                target,
                accepted,
                action,
            } => {
                if version >= 5 {
                    (
                        atoms.finished,
                        [target, u32::from(accepted), atoms.action_atom(action), 0, 0],
                    )
                } else {
                    (atoms.finished, [target, 0, 0, 0, 0])
                }
            }
        };
        Message {
            window,
            type_,
            format: 32,
            data,
        }
    }

    /// Whether an `XdndFinished` reports a performed drop, in protocol
    /// `version`: its bit from version 5 on, always below.
    pub fn succeeded(&self, version: u8) -> bool {
        match *self {
            Xdnd::Finished { accepted, .. } => version < 5 || accepted,
            _ => false,
        }
    }
}

/// The version a peer whose `XdndAware` holds `aware` speaks with the bridge:
/// the lower of the two, or `None` for a window that is not XDND-aware or too
/// old (`aware` absent or below 3). `aware` is the property's first item, of
/// type ATOM and format 32 (see [`aware`]).
pub fn negotiate(aware: Option<u32>) -> Option<u8> {
    let v = aware?;
    if v < u32::from(MIN_VERSION) {
        return None;
    }
    Some(v.min(u32::from(VERSION)) as u8)
}

/// `XdndAware`'s version from a GetProperty reply: type ATOM (4), format 32,
/// at least one item.
pub fn aware(type_: Atom, format: u8, value: &[u32]) -> Option<u32> {
    const ATOM: Atom = 4;
    (type_ == ATOM && format == 32).then(|| value.first().copied())?
}

/// The window to send a target's XDND messages to: its proxy when its
/// `XdndProxy` (type WINDOW, `proxy`) names a window whose own `XdndProxy`
/// names itself (`proxy_of_proxy`), else the target itself. A proxy that
/// does not point to itself is a leftover of a crashed client and is
/// ignored (XDND, "Proxy windows").
pub fn send_to(
    target: XWindow,
    proxy: Option<XWindow>,
    proxy_of_proxy: Option<XWindow>,
) -> XWindow {
    match proxy {
        Some(p) if p != 0 && proxy_of_proxy == Some(p) => p,
        _ => target,
    }
}

/// A window property of type WINDOW (33), format 32: its first item.
pub fn window_prop(type_: Atom, format: u8, value: &[u32]) -> Option<XWindow> {
    const WINDOW: Atom = 33;
    (type_ == WINDOW && format == 32).then(|| value.first().copied().filter(|&w| w != 0))?
}

/// `XdndTypeList` from a GetProperty reply: type ATOM, format 32; None
/// entries dropped.
pub fn type_list(type_: Atom, format: u8, value: &[u32]) -> Option<Vec<Atom>> {
    const ATOM: Atom = 4;
    (type_ == ATOM && format == 32).then(|| value.iter().copied().filter(|&a| a != 0).collect())
}

/// The types of an `XdndEnter`: inline, or `None` when the source's
/// `XdndTypeList` holds them (`more_types`).
pub fn inline_types(m: &Xdnd) -> Option<Vec<Atom>> {
    match *m {
        Xdnd::Enter {
            more_types: false,
            types,
            ..
        } => Some(types.into_iter().filter(|&a| a != 0).collect()),
        _ => None,
    }
}

/// The ClientMessage in a 32-byte X event as it is on the wire (a
/// SendEvent's event, as RECORD shows it), in the byte order of the client
/// that sent it; `None` unless it is a ClientMessage (code 33, with or
/// without the sent-event bit).
pub fn parse_event(bytes: &[u8], big_endian: bool) -> Option<Message> {
    if bytes.len() < 32 || bytes[0] & 0x7f != 33 {
        return None;
    }
    let word = |at: usize| {
        let b: [u8; 4] = bytes[at..at + 4].try_into().unwrap_or_default();
        if big_endian {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        }
    };
    let format = bytes[1];
    let mut data = [0u32; 5];
    for (i, d) in data.iter_mut().enumerate() {
        *d = word(12 + 4 * i);
    }
    Some(Message {
        window: word(4),
        type_: word(8),
        format,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atoms() -> Atoms {
        let mut a = [0u32; 15];
        for (i, v) in a.iter_mut().enumerate() {
            *v = 300 + i as u32;
        }
        Atoms::from_interned(a)
    }

    fn all_actions(a: &Atoms) -> Vec<XAction> {
        vec![
            XAction::None,
            XAction::Copy,
            XAction::Move,
            XAction::Link,
            XAction::Ask,
            XAction::Private,
            XAction::Other(9999),
            XAction::Other(a.selection),
        ]
    }

    /// Every message, in every version, decodes back to itself (with the
    /// version-5-only fields of XdndFinished zero, and so not accepted,
    /// below 5).
    #[test]
    fn every_message_round_trips_in_versions_3_to_5() {
        let a = atoms();
        let points = [(0, 0), (1, 2), (1919, 1079), (-1, -1), (i16::MAX, i16::MIN)];
        for version in MIN_VERSION..=VERSION {
            let mut ms = vec![
                Xdnd::Leave { source: 0x40_0001 },
                Xdnd::Drop {
                    source: 0x40_0001,
                    time: 0xdead_beef,
                },
            ];
            for more_types in [false, true] {
                ms.push(Xdnd::Enter {
                    source: 0x40_0001,
                    version,
                    more_types,
                    types: [11, 12, if more_types { 13 } else { 0 }],
                });
            }
            for &root in &points {
                for &action in &all_actions(&a) {
                    ms.push(Xdnd::Position {
                        source: 7,
                        root,
                        time: 123,
                        action,
                    });
                    for (accept, want_position) in
                        [(false, false), (true, false), (false, true), (true, true)]
                    {
                        ms.push(Xdnd::Status {
                            target: 9,
                            accept,
                            want_position,
                            rect: Rect {
                                x: root.0,
                                y: root.1,
                                w: 640,
                                h: u16::MAX,
                            },
                            action,
                        });
                    }
                    for accepted in [false, true] {
                        ms.push(Xdnd::Finished {
                            target: 9,
                            accepted,
                            action,
                        });
                    }
                }
            }
            for m in ms {
                let wire = m.encode(&a, 0x20_0002, version);
                assert_eq!(wire.format, 32);
                assert_eq!(wire.window, 0x20_0002);
                let back = Xdnd::decode(&a, &wire).expect("decodes");
                let want = match m {
                    Xdnd::Finished { target, .. } if version < 5 => Xdnd::Finished {
                        target,
                        accepted: false,
                        action: XAction::None,
                    },
                    m => m,
                };
                assert_eq!(back, want, "version {version}: {m:?}");
            }
        }
    }

    #[test]
    fn the_wire_layout_is_the_specifications() {
        let a = atoms();
        let w = Xdnd::Enter {
            source: 0x1234,
            version: 5,
            more_types: true,
            types: [1, 2, 3],
        }
        .encode(&a, 77, 5);
        assert_eq!(w.type_, a.enter);
        assert_eq!(w.data, [0x1234, 0x0500_0001, 1, 2, 3]);
        let w = Xdnd::Position {
            source: 0x1234,
            root: (100, 200),
            time: 42,
            action: XAction::Move,
        }
        .encode(&a, 77, 5);
        assert_eq!(w.data, [0x1234, 0, (100 << 16) | 200, 42, a.move_]);
        let w = Xdnd::Status {
            target: 77,
            accept: true,
            want_position: true,
            rect: Rect {
                x: 10,
                y: 20,
                w: 30,
                h: 40,
            },
            action: XAction::Copy,
        }
        .encode(&a, 0x1234, 5);
        assert_eq!(w.data, [77, 3, (10 << 16) | 20, (30 << 16) | 40, a.copy]);
        let w = Xdnd::Drop {
            source: 0x1234,
            time: 9,
        }
        .encode(&a, 77, 4);
        assert_eq!(w.data, [0x1234, 0, 9, 0, 0]);
        let fin = Xdnd::Finished {
            target: 77,
            accepted: true,
            action: XAction::Move,
        };
        assert_eq!(fin.encode(&a, 1, 5).data, [77, 1, a.move_, 0, 0]);
        // below version 5 the two fields did not exist: zero
        assert_eq!(fin.encode(&a, 1, 4).data, [77, 0, 0, 0, 0]);
        assert_eq!(fin.encode(&a, 1, 3).data, [77, 0, 0, 0, 0]);
    }

    #[test]
    fn a_finished_message_below_version_5_always_counts_as_performed() {
        let refused = Xdnd::Finished {
            target: 1,
            accepted: false,
            action: XAction::None,
        };
        assert!(refused.succeeded(3));
        assert!(refused.succeeded(4));
        assert!(!refused.succeeded(5));
        let done = Xdnd::Finished {
            target: 1,
            accepted: true,
            action: XAction::Copy,
        };
        assert!(done.succeeded(5));
        assert!(!Xdnd::Leave { source: 1 }.succeeded(5));
    }

    #[test]
    fn what_is_not_an_xdnd_message_does_not_decode() {
        let a = atoms();
        let mut m = Xdnd::Leave { source: 1 }.encode(&a, 2, 5);
        m.format = 8;
        assert_eq!(Xdnd::decode(&a, &m), None, "format 8");
        m.format = 16;
        assert_eq!(Xdnd::decode(&a, &m), None, "format 16");
        m.format = 32;
        m.type_ = a.selection;
        assert_eq!(Xdnd::decode(&a, &m), None, "another type");
        m.type_ = 0;
        assert_eq!(Xdnd::decode(&a, &m), None, "None");
        // XdndEnter of versions the bridge does not speak
        for v in [0u32, 1, 2, 6, 255] {
            let m = Message {
                window: 2,
                type_: a.enter,
                format: 32,
                data: [1, v << 24, 0, 0, 0],
            };
            assert_eq!(Xdnd::decode(&a, &m), None, "version {v}");
        }
    }

    #[test]
    fn reserved_bits_are_ignored_on_decode_and_zero_on_encode() {
        let a = atoms();
        let m = Message {
            window: 2,
            type_: a.status,
            format: 32,
            data: [5, 0xffff_fffc, 0, 0, a.copy],
        };
        assert_eq!(
            Xdnd::decode(&a, &m),
            Some(Xdnd::Status {
                target: 5,
                accept: false,
                want_position: false,
                rect: Rect::default(),
                action: XAction::Copy
            })
        );
        let m = Message {
            window: 2,
            type_: a.enter,
            format: 32,
            data: [5, 0x05ff_fffe, 0, 0, 0],
        };
        assert!(matches!(
            Xdnd::decode(&a, &m),
            Some(Xdnd::Enter {
                more_types: false,
                version: 5,
                ..
            })
        ));
        // an encoded enter only sets bit 0 and the version byte
        let e = Xdnd::Enter {
            source: 1,
            version: 3,
            more_types: false,
            types: [0; 3],
        }
        .encode(&a, 2, 4);
        assert_eq!(e.data[1], 0x0400_0000, "the version given to encode wins");
    }

    #[test]
    fn points_pack_into_16_bits_each() {
        assert_eq!(pack_point((0, 0)), 0);
        assert_eq!(pack_point((1, 0)), 0x0001_0000);
        assert_eq!(pack_point((0, 1)), 1);
        // a negative y does not spill into x (mutter's (x << 16) | y on a
        // signed int would)
        assert_eq!(pack_point((5, -1)), 0x0005_ffff);
        for p in [(0, 0), (3840, 2160), (-5, 7), (i16::MIN, i16::MAX)] {
            assert_eq!(unpack_point(pack_point(p)), p);
        }
    }

    #[test]
    fn actions_and_their_atoms_map_both_ways() {
        let a = atoms();
        for x in all_actions(&a) {
            assert_eq!(a.action(a.action_atom(x)), x);
        }
        assert_eq!(a.action(0), XAction::None);
        assert_eq!(a.action(a.private), XAction::Private);
        assert_eq!(Atoms::NAMES.len(), 15);
        assert_eq!(Atoms::NAMES[10], "XdndActionCopy");
    }

    #[test]
    fn versions_negotiate_to_the_lower_one_from_3_up() {
        assert_eq!(negotiate(None), None);
        assert_eq!(negotiate(Some(0)), None);
        assert_eq!(negotiate(Some(2)), None);
        assert_eq!(negotiate(Some(3)), Some(3));
        assert_eq!(negotiate(Some(4)), Some(4));
        assert_eq!(negotiate(Some(5)), Some(5));
        assert_eq!(negotiate(Some(6)), Some(5));
        assert_eq!(negotiate(Some(u32::MAX)), Some(5));
        assert_eq!(aware(4, 32, &[5]), Some(5));
        assert_eq!(aware(4, 32, &[]), None);
        assert_eq!(aware(6, 32, &[5]), None, "type CARDINAL");
        assert_eq!(aware(4, 8, &[5]), None, "format 8");
    }

    #[test]
    fn a_proxy_counts_only_when_it_points_to_itself() {
        assert_eq!(send_to(10, None, None), 10);
        assert_eq!(send_to(10, Some(20), Some(20)), 20);
        assert_eq!(
            send_to(10, Some(20), None),
            10,
            "a crashed client's leftover"
        );
        assert_eq!(send_to(10, Some(20), Some(10)), 10);
        assert_eq!(send_to(10, Some(0), Some(0)), 10);
        assert_eq!(window_prop(33, 32, &[20]), Some(20));
        assert_eq!(window_prop(33, 32, &[0]), None);
        assert_eq!(window_prop(4, 32, &[20]), None);
    }

    #[test]
    fn type_lists_come_from_the_property_or_the_message() {
        assert_eq!(type_list(4, 32, &[1, 0, 2]), Some(vec![1, 2]));
        assert_eq!(type_list(31, 8, &[1]), None);
        let inline = Xdnd::Enter {
            source: 1,
            version: 5,
            more_types: false,
            types: [7, 0, 0],
        };
        assert_eq!(inline_types(&inline), Some(vec![7]));
        let listed = Xdnd::Enter {
            source: 1,
            version: 5,
            more_types: true,
            types: [7, 8, 9],
        };
        assert_eq!(inline_types(&listed), None);
    }

    #[test]
    fn a_client_message_is_read_from_event_bytes_in_either_byte_order() {
        let a = atoms();
        let m = Xdnd::Status {
            target: 0x0060_0002,
            accept: true,
            want_position: false,
            rect: Rect::default(),
            action: XAction::Copy,
        }
        .encode(&a, 0x0040_0001, 5);
        for big in [false, true] {
            let mut ev = [0u8; 32];
            ev[0] = 33 | 0x80; // sent with SendEvent
            ev[1] = 32;
            let put = |ev: &mut [u8; 32], at: usize, v: u32| {
                let b = if big {
                    v.to_be_bytes()
                } else {
                    v.to_le_bytes()
                };
                ev[at..at + 4].copy_from_slice(&b);
            };
            put(&mut ev, 4, m.window);
            put(&mut ev, 8, m.type_);
            for (i, d) in m.data.iter().enumerate() {
                put(&mut ev, 12 + 4 * i, *d);
            }
            assert_eq!(parse_event(&ev, big), Some(m));
            assert_eq!(
                Xdnd::decode(&a, &parse_event(&ev, big).unwrap()),
                Xdnd::decode(&a, &m)
            );
        }
        let mut other = [0u8; 32];
        other[0] = 28; // PropertyNotify
        assert_eq!(parse_event(&other, false), None);
        assert_eq!(parse_event(&[33u8; 31], false), None, "short");
    }
}
