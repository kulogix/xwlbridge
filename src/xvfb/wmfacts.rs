//! What the engine display's clients ask of the window manager, as facts
//! from their own requests (RECORD), for the -showwindows thread.
//!
//! On GNOME's own Xwayland, mutter is the X window manager: it sees these
//! requests itself, or Xwayland tells it about them. On the bridge's display
//! the bridge stands in for it, and needs the same facts: keyboard grabs (for
//! shortcut inhibition), pointer grabs, warps and cursor hiding (for pointer
//! confinement and warp emulation), the drag-and-drop messages that clients
//! send each other (XDND routing), and screen-saver suspension. They come
//! from the agent's one RECORD context, whose ranges (record.rs) carry:
//! - the core requests SendEvent through UngrabKey (25-34), WarpPointer (41),
//!   SetInputFocus (42) and ForceScreenSaver (115);
//! - XInput's XIWarpPointer (41), XIGrabDevice and XIUngrabDevice (51-52),
//!   XIPassiveGrabDevice and XIPassiveUngrabDevice (54-55);
//! - XFIXES' HideCursor and ShowCursor (29-30), and MIT-SCREEN-SAVER's
//!   Suspend (5);
//! - CreateWindow (1), XKB's SelectEvents (1) and the bridge's own
//!   XISetClientPointer (44), which are no facts themselves: the order the
//!   server handled them in says which clients asked for their keyboard's
//!   state before they had the reverse one (`LateKeyboard`; the RECORD
//!   thread gives it to them then, [`Reader::asking`]);
//! - the replies to GrabPointer, GrabKeyboard and XIGrabDevice: an active
//!   grab is a fact once the server has answered it, with the answer's status
//!   (a grab the server refused with an X error gets no reply, and is no
//!   fact). Passive grabs (GrabButton, GrabKey, XIPassiveGrabDevice) are facts
//!   as they are made, without their outcome;
//! - the end of each client that had a fact.
//!
//! Never input events, and never what is typed: RECORD is asked for no
//! delivered or device events, and a SendEvent is a fact only when it sends
//! a ClientMessage of a [`Message`] type, the ones a consumer reads (XDND's
//! and Motif's drag and drop). A synthetic key or button event that a client
//! sends is not read, and neither is any other client message: XIM's
//! `_XIM_PROTOCOL` and `_XIM_MOREDATA`, for one, carry the keys typed into an
//! input method and the text it commits. A request is a fact only at the
//! length the server accepts (`REQUEST_SIZE_MATCH`, `REQUEST_FIXED_SIZE`),
//! and only with the values the server accepts where the request names them
//! (a SendEvent's event type, format and mask, ForceScreenSaver's mode).
//! Errors are not recorded. A request without a reply that the server
//! refuses for another reason (a bad window, say) is still a fact.
//!
//! The RECORD thread reads the facts ([`Reader`]) and queues them
//! ([`Live::deliver`]) once somebody takes them; it reads them from its own
//! start under -showwindows ([`follow`]), so that it knows what came before.
//! The -showwindows thread polls the queue's eventfd ([`subscribe`]) and
//! takes the facts ([`drain`]) in the order the server handled the requests.
//! Xorg sends RECORD's data when it next sends output to any client: an
//! active grab arrives at once (its reply is output), a request that makes no
//! output (an ungrab without crossing events, a Suspend, HideCursor, a
//! client's end) when the server next answers some client, which on an idle
//! display was up to about half a second. A consumer that must see such a
//! request sooner makes a round trip of its own while it waits for one.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use x11rb::protocol::record::{EnableContextReply, HType};

/// CreateWindow: no fact itself (see [`Keyboard`]).
pub const CREATE_WINDOW: u8 = 1;
/// The core requests the window manager must know about.
pub const SEND_EVENT: u8 = 25;
pub const GRAB_POINTER: u8 = 26;
pub const UNGRAB_POINTER: u8 = 27;
pub const GRAB_BUTTON: u8 = 28;
pub const UNGRAB_BUTTON: u8 = 29;
pub const CHANGE_ACTIVE_POINTER_GRAB: u8 = 30;
pub const GRAB_KEYBOARD: u8 = 31;
pub const UNGRAB_KEYBOARD: u8 = 32;
pub const GRAB_KEY: u8 = 33;
pub const UNGRAB_KEY: u8 = 34;
pub const WARP_POINTER: u8 = 41;
pub const SET_INPUT_FOCUS: u8 = 42;
pub const FORCE_SCREEN_SAVER: u8 = 115;
/// XInput's minor opcodes.
pub const XI_WARP_POINTER: u8 = 41;
pub const XI_SET_CLIENT_POINTER: u8 = 44;
pub const XI_GRAB_DEVICE: u8 = 51;
pub const XI_UNGRAB_DEVICE: u8 = 52;
pub const XI_PASSIVE_GRAB_DEVICE: u8 = 54;
pub const XI_PASSIVE_UNGRAB_DEVICE: u8 = 55;
/// XFIXES' minor opcodes.
pub const XFIXES_HIDE_CURSOR: u8 = 29;
pub const XFIXES_SHOW_CURSOR: u8 = 30;
/// XKEYBOARD's minor opcode.
pub const XKB_SELECT_EVENTS: u8 = 1;
/// MIT-SCREEN-SAVER's minor opcode.
pub const SCREEN_SAVER_SUSPEND: u8 = 5;
/// The extension that has XScreenSaverSuspend (x11rb has no name for it
/// without its `screensaver` feature).
pub const SCREEN_SAVER_NAME: &str = "MIT-SCREEN-SAVER";

/// The core event type a SendEvent must carry to be a fact.
const CLIENT_MESSAGE: u8 = 33;
/// The bit SendEvent marks an event with (the server clears it first).
const SEND_EVENT_BIT: u8 = 0x80;
/// Every core event mask bit (dix's AllEventMasks): a SendEvent with another
/// bit set is a BadValue.
const ALL_EVENT_MASKS: u32 = 0x01ff_ffff;
/// XI 2's reply type is its minor opcode: XIGrabDevice's reply has it here.
const X_REPLY: u8 = 1;

/// The most modifier sets of one XI passive grab a fact keeps (hotkey
/// daemons give 1-8; the rest are counted in `num_modifiers`).
pub const MAX_MODIFIERS: usize = 64;
/// The most grabs one client may have waiting for their replies (a client
/// that sends more without reading any is misbehaving; its oldest go).
const MAX_PENDING: usize = 16;
/// The most facts the queue keeps for the -showwindows thread; past this,
/// facts are counted as lost (see [`Notice::Lost`]).
const CAP: usize = 4096;

/// The major opcodes of the extensions whose requests are facts (None: the
/// engine has no such extension, so there are none of its facts).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Majors {
    pub xinput: Option<u8>,
    pub xfixes: Option<u8>,
    pub saver: Option<u8>,
    pub xkb: Option<u8>,
}

/// The client message types that are facts: each is one a consumer reads.
/// A client message of any other type that one client sends another is not
/// read at all (no fact, no data, no log line), as with a synthetic key
/// event: XIM's `_XIM_PROTOCOL` and `_XIM_MOREDATA` carry the keys typed into
/// an input method and the text it commits, and the window manager needs
/// none of the others. A task that needs another type adds it here, with its
/// consumer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message {
    XdndEnter,
    XdndPosition,
    XdndStatus,
    XdndLeave,
    XdndDrop,
    XdndFinished,
    /// Motif's drag and drop (`_MOTIF_DRAG_AND_DROP_MESSAGE`).
    MotifDragAndDrop,
}

impl Message {
    pub const ALL: [Message; 7] = [
        Message::XdndEnter,
        Message::XdndPosition,
        Message::XdndStatus,
        Message::XdndLeave,
        Message::XdndDrop,
        Message::XdndFinished,
        Message::MotifDragAndDrop,
    ];

    /// Its atom's name.
    pub fn atom_name(self) -> &'static str {
        match self {
            Message::XdndEnter => "XdndEnter",
            Message::XdndPosition => "XdndPosition",
            Message::XdndStatus => "XdndStatus",
            Message::XdndLeave => "XdndLeave",
            Message::XdndDrop => "XdndDrop",
            Message::XdndFinished => "XdndFinished",
            Message::MotifDragAndDrop => "_MOTIF_DRAG_AND_DROP_MESSAGE",
        }
    }
}

/// The atoms of the [`Message`] types on the engine display, in
/// [`Message::ALL`]'s order (the RECORD thread interns them before it
/// enables its context). The default has none: no client message is a fact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Messages(pub [u32; Message::ALL.len()]);

impl Messages {
    /// The type a client message of type `atom` is, if it is a fact.
    pub fn of(&self, atom: u32) -> Option<Message> {
        if atom == 0 {
            return None;
        }
        let at = self.0.iter().position(|&a| a == atom)?;
        Some(Message::ALL[at])
    }
}

/// One client's request to the window manager, as the server handled it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fact {
    /// The client's resource base.
    pub client: u32,
    /// The server time (ms) the request was handled at (RECORD's
    /// FromClientTime); 0 for a client's end.
    pub time: u32,
    pub what: What,
}

/// What a client asked for. Windows, cursors, atoms and times are the
/// request's own values (0 is None or CurrentTime); `status` is the reply's
/// GrabStatus (0 Success, 1 AlreadyGrabbed, 2 InvalidTime, 3 NotViewable, 4
/// Frozen).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    GrabPointer {
        window: u32,
        owner_events: bool,
        event_mask: u16,
        pointer_mode: u8,
        keyboard_mode: u8,
        confine_to: u32,
        cursor: u32,
        grab_time: u32,
        status: u8,
    },
    UngrabPointer {
        grab_time: u32,
    },
    /// A passive button grab (it becomes an active grab on a press).
    GrabButton {
        window: u32,
        owner_events: bool,
        event_mask: u16,
        pointer_mode: u8,
        keyboard_mode: u8,
        confine_to: u32,
        cursor: u32,
        button: u8,
        modifiers: u16,
    },
    UngrabButton {
        window: u32,
        button: u8,
        modifiers: u16,
    },
    ChangeActivePointerGrab {
        cursor: u32,
        grab_time: u32,
        event_mask: u16,
    },
    GrabKeyboard {
        window: u32,
        owner_events: bool,
        pointer_mode: u8,
        keyboard_mode: u8,
        grab_time: u32,
        status: u8,
    },
    UngrabKeyboard {
        grab_time: u32,
    },
    /// A passive key grab: the key and modifiers it is for, not a key press.
    GrabKey {
        window: u32,
        owner_events: bool,
        modifiers: u16,
        key: u8,
        pointer_mode: u8,
        keyboard_mode: u8,
    },
    UngrabKey {
        window: u32,
        key: u8,
        modifiers: u16,
    },
    WarpPointer {
        src: u32,
        dst: u32,
        src_x: i16,
        src_y: i16,
        src_width: u16,
        src_height: u16,
        dst_x: i16,
        dst_y: i16,
    },
    /// XSetInputFocus: `focus` (0 None, 1 PointerRoot), the revert-to mode and
    /// the request's own timestamp (0 is CurrentTime).
    SetInputFocus {
        focus: u32,
        revert_to: u8,
        focus_time: u32,
    },
    /// ForceScreenSaver: Activate (true) or Reset (false).
    ForceScreenSaver {
        activate: bool,
    },
    /// A SendEvent of a ClientMessage of a [`Message`] type (`message`, whose
    /// atom is `message_type`). `data` is in our byte order for its format
    /// (16- and 32-bit items swapped from the client's if need be).
    ClientMessage {
        destination: u32,
        propagate: bool,
        event_mask: u32,
        window: u32,
        message: Message,
        message_type: u32,
        format: u8,
        data: [u8; 20],
    },
    /// XIWarpPointer; positions are 16.16 fixed point, as sent.
    XiWarpPointer {
        deviceid: u16,
        src: u32,
        dst: u32,
        src_x: i32,
        src_y: i32,
        src_width: u16,
        src_height: u16,
        dst_x: i32,
        dst_y: i32,
    },
    XiGrabDevice {
        deviceid: u16,
        window: u32,
        cursor: u32,
        grab_time: u32,
        grab_mode: u8,
        paired_device_mode: u8,
        owner_events: bool,
        status: u8,
    },
    XiUngrabDevice {
        deviceid: u16,
        grab_time: u32,
    },
    /// XIPassiveGrabDevice: `detail` is the button, keycode or 0 its
    /// `grab_type` says (0 button, 1 keycode, 2 enter, 3 focus-in, 4 touch
    /// begin, 5/6 gesture begins); `modifiers` the first [`MAX_MODIFIERS`]
    /// of `num_modifiers` modifier sets.
    XiPassiveGrab {
        deviceid: u16,
        window: u32,
        detail: u32,
        grab_type: u8,
        grab_mode: u8,
        paired_device_mode: u8,
        owner_events: bool,
        num_modifiers: u16,
        modifiers: Vec<u32>,
    },
    XiPassiveUngrab {
        deviceid: u16,
        window: u32,
        detail: u32,
        grab_type: u8,
        num_modifiers: u16,
        modifiers: Vec<u32>,
    },
    /// XFixesHideCursor / XFixesShowCursor on `window` (the server counts
    /// them per client and window).
    HideCursor {
        window: u32,
    },
    ShowCursor {
        window: u32,
    },
    /// XScreenSaverSuspend: suspend (true) or the end of one (false). The
    /// server counts suspends per client.
    ScreenSaverSuspend {
        suspend: bool,
    },
    /// The client's XkbStateNotify selection is of the core keyboard,
    /// though the bridge has given it the reverse master since: it made the
    /// selection after it created `window`, its first child of the root, and
    /// before the bridge's XISetClientPointer. `parts`: the parts of the
    /// state it asked for (`StatePart`). None (0): it has selected again, or
    /// asked for none, since then: that request went to the reverse
    /// keyboard, whose events it now hears or does not want (`window` 0: a
    /// client of before an agent restart, [`Reader::resumed`]).
    LateKeyboard {
        window: u32,
        parts: u16,
    },
    /// The client is gone: what it held (grabs, suspends, hidden cursors)
    /// went with it.
    ClientGone,
}

impl What {
    /// The request's name, as the X protocol names it.
    pub fn name(&self) -> &'static str {
        match self {
            What::GrabPointer { .. } => "GrabPointer",
            What::UngrabPointer { .. } => "UngrabPointer",
            What::GrabButton { .. } => "GrabButton",
            What::UngrabButton { .. } => "UngrabButton",
            What::ChangeActivePointerGrab { .. } => "ChangeActivePointerGrab",
            What::GrabKeyboard { .. } => "GrabKeyboard",
            What::UngrabKeyboard { .. } => "UngrabKeyboard",
            What::GrabKey { .. } => "GrabKey",
            What::UngrabKey { .. } => "UngrabKey",
            What::WarpPointer { .. } => "WarpPointer",
            What::SetInputFocus { .. } => "SetInputFocus",
            What::ForceScreenSaver { .. } => "ForceScreenSaver",
            What::ClientMessage { .. } => "SendEvent(ClientMessage)",
            What::XiWarpPointer { .. } => "XIWarpPointer",
            What::XiGrabDevice { .. } => "XIGrabDevice",
            What::XiUngrabDevice { .. } => "XIUngrabDevice",
            What::XiPassiveGrab { .. } => "XIPassiveGrabDevice",
            What::XiPassiveUngrab { .. } => "XIPassiveUngrabDevice",
            What::HideCursor { .. } => "XFixesHideCursor",
            What::ShowCursor { .. } => "XFixesShowCursor",
            What::ScreenSaverSuspend { .. } => "ScreenSaverSuspend",
            What::LateKeyboard { .. } => "LateKeyboard",
            What::ClientGone => "ClientGone",
        }
    }
}

/// GrabStatus' names.
fn status_name(s: u8) -> &'static str {
    match s {
        0 => "Success",
        1 => "AlreadyGrabbed",
        2 => "InvalidTime",
        3 => "NotViewable",
        4 => "Frozen",
        _ => "?",
    }
}

/// One line per fact for the log: the request's name, its client and its
/// values (a ClientMessage's data is left out).
impl fmt::Display for Fact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} client {:#x} time {}",
            self.what.name(),
            self.client,
            self.time
        )?;
        match &self.what {
            What::GrabPointer {
                window,
                owner_events,
                event_mask,
                pointer_mode,
                keyboard_mode,
                confine_to,
                cursor,
                grab_time,
                status,
            } => write!(
                f,
                ": window {window:#x} confine_to {confine_to:#x} cursor {cursor:#x} owner_events {owner_events} \
                 mask {event_mask:#x} modes {pointer_mode}/{keyboard_mode} grab_time {grab_time}: {}",
                status_name(*status)
            ),
            What::UngrabPointer { grab_time } | What::UngrabKeyboard { grab_time } => {
                write!(f, ": grab_time {grab_time}")
            }
            What::GrabButton {
                window,
                owner_events,
                event_mask,
                pointer_mode,
                keyboard_mode,
                confine_to,
                cursor,
                button,
                modifiers,
            } => write!(
                f,
                ": window {window:#x} button {button} modifiers {modifiers:#x} confine_to {confine_to:#x} \
                 cursor {cursor:#x} owner_events {owner_events} mask {event_mask:#x} modes {pointer_mode}/{keyboard_mode}"
            ),
            What::UngrabButton {
                window,
                button,
                modifiers,
            } => write!(
                f,
                ": window {window:#x} button {button} modifiers {modifiers:#x}"
            ),
            What::ChangeActivePointerGrab {
                cursor,
                grab_time,
                event_mask,
            } => write!(
                f,
                ": cursor {cursor:#x} mask {event_mask:#x} grab_time {grab_time}"
            ),
            What::GrabKeyboard {
                window,
                owner_events,
                pointer_mode,
                keyboard_mode,
                grab_time,
                status,
            } => write!(
                f,
                ": window {window:#x} owner_events {owner_events} modes {pointer_mode}/{keyboard_mode} \
                 grab_time {grab_time}: {}",
                status_name(*status)
            ),
            What::GrabKey {
                window,
                owner_events,
                modifiers,
                key,
                pointer_mode,
                keyboard_mode,
            } => write!(
                f,
                ": window {window:#x} keycode {key} modifiers {modifiers:#x} owner_events {owner_events} \
                 modes {pointer_mode}/{keyboard_mode}"
            ),
            What::UngrabKey {
                window,
                key,
                modifiers,
            } => write!(
                f,
                ": window {window:#x} keycode {key} modifiers {modifiers:#x}"
            ),
            What::WarpPointer {
                src,
                dst,
                src_x,
                src_y,
                src_width,
                src_height,
                dst_x,
                dst_y,
            } => write!(
                f,
                ": src {src:#x} ({src_x},{src_y} {src_width}x{src_height}) dst {dst:#x} {dst_x},{dst_y}"
            ),
            What::SetInputFocus {
                focus,
                revert_to,
                focus_time,
            } => write!(
                f,
                ": focus {focus:#x} revert_to {revert_to} time {focus_time}"
            ),
            What::ForceScreenSaver { activate } => {
                write!(f, ": {}", if *activate { "Activate" } else { "Reset" })
            }
            What::ClientMessage {
                destination,
                propagate,
                event_mask,
                window,
                message,
                message_type,
                format,
                data: _,
            } => write!(
                f,
                ": to {destination:#x} propagate {propagate} mask {event_mask:#x}: window {window:#x} \
                 type {} (atom {message_type}) format {format}",
                message.atom_name()
            ),
            What::XiWarpPointer {
                deviceid,
                src,
                dst,
                src_x,
                src_y,
                src_width,
                src_height,
                dst_x,
                dst_y,
            } => write!(
                f,
                ": device {deviceid} src {src:#x} ({},{} {src_width}x{src_height}) dst {dst:#x} {},{}",
                fixed(*src_x),
                fixed(*src_y),
                fixed(*dst_x),
                fixed(*dst_y)
            ),
            What::XiGrabDevice {
                deviceid,
                window,
                cursor,
                grab_time,
                grab_mode,
                paired_device_mode,
                owner_events,
                status,
            } => write!(
                f,
                ": device {deviceid} window {window:#x} cursor {cursor:#x} owner_events {owner_events} \
                 modes {grab_mode}/{paired_device_mode} grab_time {grab_time}: {}",
                status_name(*status)
            ),
            What::XiUngrabDevice {
                deviceid,
                grab_time,
            } => write!(f, ": device {deviceid} grab_time {grab_time}"),
            What::XiPassiveGrab {
                deviceid,
                window,
                detail,
                grab_type,
                grab_mode,
                paired_device_mode,
                owner_events,
                num_modifiers,
                modifiers,
            } => write!(
                f,
                ": device {deviceid} window {window:#x} type {grab_type} detail {detail} modifiers {} \
                 owner_events {owner_events} modes {grab_mode}/{paired_device_mode}",
                mods(*num_modifiers, modifiers)
            ),
            What::XiPassiveUngrab {
                deviceid,
                window,
                detail,
                grab_type,
                num_modifiers,
                modifiers,
            } => write!(
                f,
                ": device {deviceid} window {window:#x} type {grab_type} detail {detail} modifiers {}",
                mods(*num_modifiers, modifiers)
            ),
            What::HideCursor { window } | What::ShowCursor { window } => {
                write!(f, ": window {window:#x}")
            }
            What::ScreenSaverSuspend { suspend } => write!(f, ": suspend {suspend}"),
            What::LateKeyboard { window, parts } => {
                write!(f, ": window {window:#x} parts {parts:#x}")
            }
            What::ClientGone => Ok(()),
        }
    }
}

/// A 16.16 fixed-point value, for the log.
fn fixed(v: i32) -> f64 {
    f64::from(v) / 65536.0
}

/// An XI passive grab's modifier sets, for the log.
fn mods(n: u16, kept: &[u32]) -> String {
    let mut s: Vec<String> = kept.iter().map(|m| format!("{m:#x}")).collect();
    if usize::from(n) > kept.len() {
        s.push(format!("... ({n} in all)"));
    }
    format!("[{}]", s.join(","))
}

/// What the RECORD thread delivers to the -showwindows thread, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// RECORD follows the clients from here on (also the first notice after
    /// subscribing while it does): what came before is unknown.
    Started,
    /// RECORD stopped (the agent's RECORD thread ended): no facts arrive
    /// until the next [`Notice::Started`].
    Stopped,
    /// This many facts were lost here (the queue was full): what they said
    /// is unknown.
    Lost(u64),
    Fact(Fact),
}

/// A grab waiting for its reply.
struct Pending {
    seq: u32,
    time: u32,
    what: What,
}

/// Which keyboard a client with a window has as its core keyboard (the one
/// `XkbUseCoreKbd` names in its requests), in the X server's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keyboard {
    /// Still the core keyboard: `window` is its first child of the root
    /// (GDK's leader window, which GTK 4 makes override-redirect, so that it
    /// does not get its client the reverse master), and `parts` the parts of
    /// that keyboard's XkbStateNotify it asked for since it created it.
    Core { window: u32, parts: u16 },
    /// The reverse keyboard: the bridge has given it the reverse master
    /// (`reverse::adopt_at_create`, [`Reader::asking`]). `late`: its window, while its
    /// XkbStateNotify selection is of the core keyboard all the same.
    Reverse { late: Option<u32> },
}

/// Reads the facts out of one RECORD context's data: its requests, the
/// replies that answer the grabs among them, and its clients' ends. One per
/// RECORD thread run (a new context knows nothing of an old one's grabs).
pub struct Reader {
    majors: Majors,
    messages: Messages,
    /// The agent's resource base: its own requests are no client's.
    agent: u32,
    /// The bases the RECORD thread found to be the bridge's own connections
    /// by the process the X server reports for them ([`own_client`](Self::own_client)).
    ours: HashSet<u32>,
    /// Grabs waiting for their replies, per client, oldest first.
    pending: HashMap<u32, VecDeque<Pending>>,
    /// Clients with a fact, whose end is one too.
    seen: HashSet<u32>,
    /// The clients with a window on the root, and the ones the bridge gave
    /// the reverse master.
    keyboards: HashMap<u32, Keyboard>,
    /// The clients that connected since this context began, when it is not
    /// the process's first ([`resumed`](Self::resumed)): the only ones whose
    /// keyboard it can tell.
    since: Option<HashSet<u32>>,
    /// The root window and the mask of a client's own bits in its resource
    /// ids ([`screen`](Self::screen)); 0: no top-level is known.
    root: u32,
    id_mask: u32,
    /// The RECORD thread's own connection that gives clients the reverse
    /// master, beside the -showwindows thread's (0: it gives none).
    adopter: u32,
    /// Clients that are to be given it now, each with a window of its own
    /// ([`asking`](Self::asking)).
    asking: Vec<(u32, u32)>,
    out: Vec<Fact>,
}

impl Reader {
    pub fn new(majors: Majors, messages: Messages, agent: u32) -> Reader {
        Reader {
            majors,
            messages,
            agent,
            ours: HashSet::new(),
            pending: HashMap::new(),
            seen: HashSet::new(),
            keyboards: HashMap::new(),
            since: None,
            root: 0,
            id_mask: 0,
            adopter: 0,
            asking: Vec::new(),
            out: Vec::new(),
        }
    }

    /// The display's root window and resource id mask, by which a child of
    /// the root and a window's client are known.
    pub fn screen(mut self, root: u32, id_mask: u32) -> Reader {
        (self.root, self.id_mask) = (root, id_mask);
        self
    }

    /// Whether another context of this process followed the clients before
    /// (an agent restart). The clients of that time may have the reverse
    /// keyboard already, or be late: nothing they do makes them late here,
    /// and a selection of theirs ends their being late.
    pub fn resumed(mut self, resumed: bool) -> Reader {
        self.since = resumed.then(HashSet::new);
        self
    }

    /// The connection with resource base `adopter` gives the clients of
    /// [`asking`](Self::asking) the reverse master.
    pub fn adopter(mut self, adopter: u32) -> Reader {
        self.adopter = adopter;
        self
    }

    /// Each client that has asked for its keyboard's state since the last
    /// call and has the core keyboard still, though it has a window (that one):
    /// a toolkit that opens its display. It takes the keyboard (the one its
    /// ClientPointer is paired with) when it needs it, and keeps it: GTK 4's
    /// default seat, whose changes a password entry's Caps Lock warning
    /// follows, is looked up while its first window is set up, which is when
    /// the -showwindows thread hears of that window. So it is given the
    /// reverse master now (but for a desktop driver, which the caller knows).
    /// It is late for the state events all the same.
    pub fn asking(&mut self) -> Vec<(u32, u32)> {
        std::mem::take(&mut self.asking)
    }

    /// Whether this context has seen all that decides which keyboard
    /// `client` has.
    fn knows(&self, client: u32) -> bool {
        self.since.as_ref().is_none_or(|s| s.contains(&client))
    }

    /// Whether `base` is a connection that gives clients the reverse
    /// master.
    fn adopts(&self, base: u32) -> bool {
        (base != 0 && base == self.adopter) || super::reverse::is_reverse_client(base)
    }

    /// Whether `base` is one of the bridge's own connections: the agent's,
    /// the -showwindows thread's or the tray's. Their requests are the window
    /// manager's own (mutter's own grabs, warps and client messages are not
    /// facts for mutter either).
    fn own(&self, base: u32) -> bool {
        base == self.agent
            || self.ours.contains(&base)
            || super::reverse::is_reverse_client(base)
            || super::tray::is_tray_client(base)
    }

    /// Whether the client at `base` is one of the bridge's own connections,
    /// as the RECORD thread's classifier finds it: by the process the X
    /// server reports for the connection, which is known from the moment it
    /// connects, where the tray's and the -showwindows thread's bases are
    /// known only once their threads have recorded them (a connection the
    /// X server reported before that was taken for an ordinary client's).
    /// Told before each of the client's requests are read, so a base a new
    /// client took over is a client's again.
    pub fn own_client(&mut self, base: u32, ours: bool) {
        if ours {
            self.ours.insert(base);
        } else {
            self.ours.remove(&base);
        }
    }

    /// Reads one of RECORD's replies (any category; the ones without facts
    /// are passed over).
    pub fn record(&mut self, r: &EnableContextReply) {
        // the client's own byte order; RECORD says whether it is not ours
        let little = cfg!(target_endian = "little") != r.client_swapped;
        let adopts = self.adopts(r.xid_base);
        if adopts && r.category == super::record::FROM_CLIENT {
            let timed = r.element_header & u8::from(HType::FROM_CLIENT_TIME) != 0;
            let sequenced = r.element_header & u8::from(HType::FROM_CLIENT_SEQUENCE) != 0;
            super::record::for_each_request(
                &r.data,
                little,
                timed,
                sequenced,
                |op, minor, body, time, _| self.adoption(op, minor, body, little, time),
            );
        }
        if adopts || self.own(r.xid_base) {
            return;
        }
        match r.category {
            super::record::FROM_CLIENT => {
                let timed = r.element_header & u8::from(HType::FROM_CLIENT_TIME) != 0;
                let sequenced = r.element_header & u8::from(HType::FROM_CLIENT_SEQUENCE) != 0;
                let base = r.xid_base;
                super::record::for_each_request(
                    &r.data,
                    little,
                    timed,
                    sequenced,
                    |op, minor, body, time, seq| {
                        self.request(base, op, minor, body, little, time, seq);
                    },
                );
            }
            super::record::FROM_SERVER => {
                // (the context asks for no server time, but should it, the
                // word comes before each reply)
                let timed = r.element_header & u8::from(HType::FROM_SERVER_TIME) != 0;
                self.replies(r.xid_base, &r.data, little, timed, r.rec_sequence_num);
            }
            super::record::CLIENT_STARTED => {
                if let Some(since) = &mut self.since {
                    since.insert(r.xid_base);
                }
            }
            super::record::CLIENT_DIED => self.client_died(r.xid_base),
            _ => {}
        }
    }

    /// One request of `client`'s, in its byte order (`little`), handled at
    /// server time `time`, with sequence number `seq` (RECORD's
    /// FromClientSequence; without it a grab can't be told its reply).
    #[allow(clippy::too_many_arguments)]
    pub fn request(
        &mut self,
        client: u32,
        op: u8,
        minor: u8,
        body: &[u8],
        little: bool,
        time: u32,
        seq: Option<u32>,
    ) {
        if op == CREATE_WINDOW {
            if let Some(window) = root_child_created(body, self.root, little)
                && self.knows(client)
            {
                self.keyboards
                    .entry(client)
                    .or_insert(Keyboard::Core { window, parts: 0 });
            }
            return;
        }
        if Some(op) == self.majors.xkb {
            // (an XKB event sent to a client of the other byte order ends
            // the X server, which has no swap function for it: such a
            // client's selection is not followed)
            if minor == XKB_SELECT_EVENTS
                && little == cfg!(target_endian = "little")
                && let Some(selected) = xkb_state_selected(body, little)
            {
                self.state_selected(client, selected, time);
            }
            return;
        }
        let Some((what, reply)) = parse(&self.majors, &self.messages, op, minor, body, little)
        else {
            return;
        };
        if !reply {
            self.fact(client, time, what);
            return;
        }
        let Some(seq) = seq else {
            return;
        };
        let q = self.pending.entry(client).or_default();
        if q.len() >= MAX_PENDING {
            q.pop_front();
        }
        q.push_back(Pending { seq, time, what });
    }

    /// `client` asked for the XkbStateNotify events of its core keyboard,
    /// or for no more of them.
    fn state_selected(&mut self, client: u32, selected: Selected, time: u32) {
        let window = match self.keyboards.get_mut(&client) {
            Some(Keyboard::Core { window, parts }) => {
                let asked = *parts != 0;
                *parts = (*parts & !selected.affect) | selected.parts;
                if !asked && *parts != 0 {
                    self.asking.push((client, *window));
                }
                return;
            }
            // the reverse keyboard's, now that it has it: whatever it asks
            // for is what the client gets from here on
            Some(Keyboard::Reverse { late }) => late.take(),
            None => (!self.knows(client)).then_some(x11rb::NONE),
        };
        if let Some(window) = window {
            self.fact(client, time, What::LateKeyboard { window, parts: 0 });
        }
    }

    /// A request of a connection of the bridge's that adopts
    /// ([`adopts`](Self::adopts)): an XISetClientPointer for a client's
    /// window gives that client the reverse keyboard from here on.
    fn adoption(&mut self, op: u8, minor: u8, body: &[u8], little: bool, time: u32) {
        if Some(op) != self.majors.xinput || minor != XI_SET_CLIENT_POINTER || body.len() != 8 {
            return;
        }
        // (without a window it is the connection's own pointer)
        let client = u32_at(&body[0..4], little) & !self.id_mask;
        if client == 0 || self.id_mask == 0 || !self.knows(client) {
            return;
        }
        match self.keyboards.get(&client) {
            Some(Keyboard::Reverse { .. }) => {}
            Some(&Keyboard::Core { window, parts }) if parts != 0 => {
                self.keyboards
                    .insert(client, Keyboard::Reverse { late: Some(window) });
                self.fact(client, time, What::LateKeyboard { window, parts });
            }
            _ => {
                self.keyboards
                    .insert(client, Keyboard::Reverse { late: None });
            }
        }
    }

    /// The replies RECORD reported for `client` in one element block: `data`
    /// is whole replies in the client's byte order, each after RECORD's
    /// server time word if `timed` (FromServerTime), the first of them to the
    /// request with sequence number `first_seq` (RECORD's
    /// recordedSequenceNumber: the client's sequence number when the block
    /// was begun).
    pub fn replies(&mut self, client: u32, data: &[u8], little: bool, timed: bool, first_seq: u32) {
        for_each_reply(data, little, timed, |seq16, reply| {
            self.reply(client, full_seq(first_seq, seq16), reply);
        });
    }

    /// The reply to `client`'s request number `seq`: the grab that waits
    /// for it is a fact now, with the reply's status. Grabs before it that
    /// got no reply got an error instead, and are none.
    fn reply(&mut self, client: u32, seq: u32, reply: &[u8]) {
        let Some(q) = self.pending.get_mut(&client) else {
            return;
        };
        while q
            .front()
            .is_some_and(|p| (seq.wrapping_sub(p.seq) as i32) > 0)
        {
            q.pop_front();
        }
        let answered = if q.front().is_some_and(|p| p.seq == seq) {
            q.pop_front()
        } else {
            None
        };
        if q.is_empty() {
            self.pending.remove(&client);
        }
        let Some(mut p) = answered else {
            return;
        };
        if reply.len() < 32 || reply[0] != X_REPLY {
            return;
        }
        match &mut p.what {
            What::GrabPointer { status, .. } | What::GrabKeyboard { status, .. } => {
                *status = reply[1];
            }
            // XI 2's replies carry their minor opcode; the status follows the length
            What::XiGrabDevice { status, .. } if reply[1] == XI_GRAB_DEVICE => {
                *status = reply[8];
            }
            _ => return,
        }
        self.fact(client, p.time, p.what);
    }

    /// The client is gone (RECORD's ClientDied).
    pub fn client_died(&mut self, client: u32) {
        self.pending.remove(&client);
        self.keyboards.remove(&client);
        if let Some(since) = &mut self.since {
            since.remove(&client);
        }
        if self.seen.remove(&client) {
            self.out.push(Fact {
                client,
                time: 0,
                what: What::ClientGone,
            });
        }
    }

    fn fact(&mut self, client: u32, time: u32, what: What) {
        self.seen.insert(client);
        self.out.push(Fact { client, time, what });
    }

    /// The facts read since the last call, in order.
    pub fn take(&mut self) -> Vec<Fact> {
        std::mem::take(&mut self.out)
    }
}

/// The full sequence number of a reply whose 16 bits are `seq16`, in a block
/// whose first reply answers request `first` (a reply never comes before its
/// block's first; X's sequence numbers wrap at 2^16 on the wire).
pub fn full_seq(first: u32, seq16: u16) -> u32 {
    first.wrapping_add(u32::from(seq16.wrapping_sub(first as u16)))
}

/// Calls `f(sequence number, reply)` for each whole reply in `data` (in the
/// client's byte order), each after a 4-byte server time if `timed`. An
/// event or error (none are recorded) would be 32 bytes.
fn for_each_reply(mut data: &[u8], little: bool, timed: bool, mut f: impl FnMut(u16, &[u8])) {
    loop {
        if timed {
            let Some(rest) = data.get(4..) else {
                return;
            };
            data = rest;
        }
        if data.len() < 32 {
            return;
        }
        let len = if data[0] == X_REPLY {
            32 + 4 * u32_at(&data[4..8], little) as usize
        } else {
            32
        };
        if len > data.len() {
            return;
        }
        f(u16_at(&data[2..4], little), &data[..len]);
        data = &data[len..];
    }
}

fn u16_at(b: &[u8], little: bool) -> u16 {
    if little {
        u16::from_le_bytes([b[0], b[1]])
    } else {
        u16::from_be_bytes([b[0], b[1]])
    }
}

fn u32_at(b: &[u8], little: bool) -> u32 {
    let a = [b[0], b[1], b[2], b[3]];
    if little {
        u32::from_le_bytes(a)
    } else {
        u32::from_be_bytes(a)
    }
}

/// The window a CreateWindow request (`body`: what follows its header) makes,
/// if it is a child of `root`.
fn root_child_created(body: &[u8], root: u32, little: bool) -> Option<u32> {
    (root != 0 && body.len() >= 28 && u32_at(&body[4..8], little) == root)
        .then(|| u32_at(&body[0..4], little))
}

/// What an XkbSelectEvents request changes of a client's XkbStateNotify
/// selection: the parts of the state it names (`affect`), and those of them
/// it asks for (`StatePart`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selected {
    affect: u16,
    parts: u16,
}

/// What an XkbSelectEvents request (`body`: what follows its header) changes
/// of the client's selection of its core keyboard's state events. None: it
/// names another device, or says nothing of them.
fn xkb_state_selected(body: &[u8], little: bool) -> Option<Selected> {
    const USE_CORE_KBD: u16 = 0x100;
    const NEW_KEYBOARD: u16 = 1;
    const STATE: u16 = 1 << 2;
    /// Every part of the state (`XkbAllStateComponentsMask`).
    const ALL: u16 = 0x3fff;
    let w16 = |at: usize| Some(u16_at(body.get(at..at + 2)?, little));
    if w16(0)? != USE_CORE_KBD || w16(2)? & STATE == 0 {
        return None;
    }
    let (affect, clear, all) = (w16(2)?, w16(4)?, w16(6)?);
    if (clear | all) & STATE != 0 {
        return Some(Selected {
            affect: ALL,
            parts: if clear & STATE != 0 { 0 } else { ALL },
        });
    }
    // its own detail masks, after XkbNewKeyboardNotify's if that has some
    // too (XkbMapNotify's are in the request's fixed part)
    let at = if affect & !clear & !all & NEW_KEYBOARD != 0 {
        16
    } else {
        12
    };
    let (affect, details) = (w16(at)? & ALL, w16(at + 2)?);
    Some(Selected {
        affect,
        parts: affect & details,
    })
}

/// The fact a request is, and whether it is one only once its reply came
/// (a grab): `op` and `minor` are the request header's first two bytes,
/// `body` what follows the header (whole, as its length says), in the
/// client's byte order. None for any other request, for a client message
/// whose type is none of `messages`, and for a request the server refuses
/// for its length or for a value it names.
pub fn parse(
    m: &Majors,
    messages: &Messages,
    op: u8,
    minor: u8,
    body: &[u8],
    little: bool,
) -> Option<(What, bool)> {
    let w16 = |at: usize| u16_at(&body[at..], little);
    let w32 = |at: usize| u32_at(&body[at..], little);
    let i16_ = |at: usize| w16(at) as i16;
    // the length the server checks the request against (`REQUEST_SIZE_MATCH`),
    // less the 4-byte header
    let size = |n: usize| body.len() == n;
    let what = match op {
        SEND_EVENT if size(40) => {
            // destination, event mask, then the 32-byte event
            let event_mask = w32(4);
            let ev = &body[8..40];
            let format = ev[1];
            if ev[0] & !SEND_EVENT_BIT != CLIENT_MESSAGE
                || !matches!(format, 8 | 16 | 32)
                || event_mask & !ALL_EVENT_MASKS != 0
            {
                return None;
            }
            // only the types a consumer reads: never XIM's, which carry
            // what is typed (their data is not even copied)
            let message_type = w32(16);
            let message = messages.of(message_type)?;
            What::ClientMessage {
                destination: w32(0),
                propagate: minor != 0,
                event_mask,
                window: w32(12),
                message,
                message_type,
                format,
                data: native_data(&ev[12..32], format, little),
            }
        }
        GRAB_POINTER if size(20) => {
            return Some((
                What::GrabPointer {
                    window: w32(0),
                    owner_events: minor != 0,
                    event_mask: w16(4),
                    pointer_mode: body[6],
                    keyboard_mode: body[7],
                    confine_to: w32(8),
                    cursor: w32(12),
                    grab_time: w32(16),
                    status: 0,
                },
                true,
            ));
        }
        UNGRAB_POINTER if size(4) => What::UngrabPointer { grab_time: w32(0) },
        GRAB_BUTTON if size(20) => What::GrabButton {
            window: w32(0),
            owner_events: minor != 0,
            event_mask: w16(4),
            pointer_mode: body[6],
            keyboard_mode: body[7],
            confine_to: w32(8),
            cursor: w32(12),
            button: body[16],
            modifiers: w16(18),
        },
        UNGRAB_BUTTON if size(8) => What::UngrabButton {
            window: w32(0),
            button: minor,
            modifiers: w16(4),
        },
        CHANGE_ACTIVE_POINTER_GRAB if size(12) => What::ChangeActivePointerGrab {
            cursor: w32(0),
            grab_time: w32(4),
            event_mask: w16(8),
        },
        GRAB_KEYBOARD if size(12) => {
            return Some((
                What::GrabKeyboard {
                    window: w32(0),
                    owner_events: minor != 0,
                    grab_time: w32(4),
                    pointer_mode: body[8],
                    keyboard_mode: body[9],
                    status: 0,
                },
                true,
            ));
        }
        UNGRAB_KEYBOARD if size(4) => What::UngrabKeyboard { grab_time: w32(0) },
        GRAB_KEY if size(12) => What::GrabKey {
            window: w32(0),
            owner_events: minor != 0,
            modifiers: w16(4),
            key: body[6],
            pointer_mode: body[7],
            keyboard_mode: body[8],
        },
        UNGRAB_KEY if size(8) => What::UngrabKey {
            window: w32(0),
            key: minor,
            modifiers: w16(4),
        },
        WARP_POINTER if size(20) => What::WarpPointer {
            src: w32(0),
            dst: w32(4),
            src_x: i16_(8),
            src_y: i16_(10),
            src_width: w16(12),
            src_height: w16(14),
            dst_x: i16_(16),
            dst_y: i16_(18),
        },
        // the focus window, then the request's own timestamp (0 is
        // CurrentTime); revert_to is the header's second byte
        SET_INPUT_FOCUS if size(8) => What::SetInputFocus {
            focus: w32(0),
            revert_to: minor,
            focus_time: w32(4),
        },
        // ScreenSaverReset 0, ScreenSaverActive 1; any other mode is a BadValue
        FORCE_SCREEN_SAVER if size(0) && minor <= 1 => What::ForceScreenSaver {
            activate: minor == 1,
        },
        _ if Some(op) == m.xinput => return xi(minor, body, little),
        _ if Some(op) == m.xfixes => match minor {
            XFIXES_HIDE_CURSOR if size(4) => What::HideCursor { window: w32(0) },
            XFIXES_SHOW_CURSOR if size(4) => What::ShowCursor { window: w32(0) },
            _ => return None,
        },
        // the server takes any non-zero value as a suspend: old XCB sent a
        // 1-byte bool and three cleared pad bytes
        _ if Some(op) == m.saver && minor == SCREEN_SAVER_SUSPEND && size(4) => {
            What::ScreenSaverSuspend {
                suspend: w32(0) != 0,
            }
        }
        _ => return None,
    };
    Some((what, false))
}

/// The XInput requests among the facts (see [`parse`]).
fn xi(minor: u8, body: &[u8], little: bool) -> Option<(What, bool)> {
    let w16 = |at: usize| u16_at(&body[at..], little);
    let w32 = |at: usize| u32_at(&body[at..], little);
    let i32_ = |at: usize| w32(at) as i32;
    // `REQUEST_FIXED_SIZE(req, n)`: the request's fixed part (less the
    // header) and n more bytes, exactly
    let fixed = |base: usize, extra: usize| body.len() >= base && body.len() == base + extra;
    let modifiers = |at: usize, n: u16| -> Vec<u32> {
        (0..usize::from(n).min(MAX_MODIFIERS))
            .map(|i| w32(at + 4 * i))
            .collect()
    };
    let what = match minor {
        XI_WARP_POINTER if body.len() == 32 => What::XiWarpPointer {
            src: w32(0),
            dst: w32(4),
            src_x: i32_(8),
            src_y: i32_(12),
            src_width: w16(16),
            src_height: w16(18),
            dst_x: i32_(20),
            dst_y: i32_(24),
            deviceid: w16(28),
        },
        XI_GRAB_DEVICE if body.len() >= 20 && fixed(20, 4 * usize::from(w16(18))) => {
            return Some((
                What::XiGrabDevice {
                    window: w32(0),
                    grab_time: w32(4),
                    cursor: w32(8),
                    deviceid: w16(12),
                    grab_mode: body[14],
                    paired_device_mode: body[15],
                    owner_events: body[16] != 0,
                    status: 0,
                },
                true,
            ));
        }
        XI_UNGRAB_DEVICE if body.len() == 8 => What::XiUngrabDevice {
            grab_time: w32(0),
            deviceid: w16(4),
        },
        XI_PASSIVE_GRAB_DEVICE
            if body.len() >= 28 && fixed(28, 4 * (usize::from(w16(20)) + usize::from(w16(18)))) =>
        {
            let (num_modifiers, mask_len) = (w16(18), usize::from(w16(20)));
            What::XiPassiveGrab {
                window: w32(4),
                detail: w32(12),
                deviceid: w16(16),
                num_modifiers,
                grab_type: body[22],
                grab_mode: body[23],
                paired_device_mode: body[24],
                owner_events: body[25] != 0,
                // after the event mask
                modifiers: modifiers(28 + 4 * mask_len, num_modifiers),
            }
        }
        XI_PASSIVE_UNGRAB_DEVICE if body.len() >= 16 && fixed(16, 4 * usize::from(w16(10))) => {
            let num_modifiers = w16(10);
            What::XiPassiveUngrab {
                window: w32(0),
                detail: w32(4),
                deviceid: w16(8),
                num_modifiers,
                grab_type: body[12],
                modifiers: modifiers(16, num_modifiers),
            }
        }
        _ => return None,
    };
    Some((what, false))
}

/// A ClientMessage's 20 data bytes in our byte order for its `format`.
fn native_data(data: &[u8], format: u8, little: bool) -> [u8; 20] {
    let mut out = [0u8; 20];
    out.copy_from_slice(&data[..20]);
    if little == cfg!(target_endian = "little") {
        return out;
    }
    match format {
        16 => out.chunks_exact_mut(2).for_each(|c| c.reverse()),
        32 => out.chunks_exact_mut(4).for_each(|c| c.reverse()),
        _ => {}
    }
    out
}

/// The notices waiting for the -showwindows thread, and how many facts did
/// not fit since the last one queued.
#[derive(Default)]
struct Queue {
    notices: VecDeque<Notice>,
    lost: u64,
}

impl Queue {
    /// Queues `n`; a fact that finds [`CAP`] notices waiting is lost (and
    /// counted). [`Notice::Started`] and [`Notice::Stopped`] always go in,
    /// after a [`Notice::Lost`] for the facts lost before them.
    fn put(&mut self, n: Notice) {
        if matches!(n, Notice::Fact(_)) && self.notices.len() >= CAP {
            self.lost += 1;
            return;
        }
        if self.lost > 0 {
            self.notices
                .push_back(Notice::Lost(std::mem::take(&mut self.lost)));
        }
        self.notices.push_back(n);
    }

    /// Everything waiting, in order (a [`Notice::Lost`] last for facts lost
    /// since the last one queued).
    fn take(&mut self) -> Vec<Notice> {
        let mut out: Vec<Notice> = self.notices.drain(..).collect();
        if self.lost > 0 {
            out.push(Notice::Lost(std::mem::take(&mut self.lost)));
        }
        out
    }
}

/// The queue, once the -showwindows thread subscribed (None before: nobody
/// takes facts, so none are kept).
static QUEUE: Mutex<Option<Queue>> = Mutex::new(None);
/// The [`What::LateKeyboard`] facts of the clients that were late before
/// anyone subscribed: they are late still when somebody does (changed under
/// the queue's lock).
static LATE: Mutex<Vec<Fact>> = Mutex::new(Vec::new());
/// Whether the RECORD thread reads facts at all ([`follow`]).
static FOLLOWED: AtomicBool = AtomicBool::new(false);
/// The [`Live`] generation of the RECORD thread that follows the clients
/// now, 0 for none (changed under the queue's lock).
static LIVE: AtomicU64 = AtomicU64::new(0);
/// The last [`Live`] generation handed out.
static GENERATIONS: AtomicU64 = AtomicU64::new(0);
/// The eventfd that wakes the -showwindows thread (None: none could be made).
static WAKE: OnceLock<Option<OwnedFd>> = OnceLock::new();

fn queue() -> MutexGuard<'static, Option<Queue>> {
    QUEUE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn late() -> MutexGuard<'static, Vec<Fact>> {
    LATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wake_fd() -> Option<RawFd> {
    WAKE.get_or_init(|| {
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw < 0 {
            crate::warning!(
                "-showwindows: no eventfd for the window-manager facts ({}): grabs, warps and \
                 the other requests clients make of the window manager will not be followed",
                std::io::Error::last_os_error()
            );
            return None;
        }
        Some(unsafe { OwnedFd::from_raw_fd(raw) })
    })
    .as_ref()
    .map(AsRawFd::as_raw_fd)
}

/// Wakes the -showwindows thread (also for `sessiond`: a script has ended).
pub fn signal() {
    if let Some(fd) = wake_fd() {
        let one: u64 = 1;
        unsafe { libc::write(fd, (&one as *const u64).cast(), 8) };
    }
}

/// The -showwindows thread will take the facts: the RECORD thread reads them
/// from its own start, so that what the facts are read from (which clients
/// asked for their keyboard's state, and when) is known by the time that
/// thread [`subscribe`]s. None is kept until then, but which clients are
/// late.
pub fn follow() {
    FOLLOWED.store(true, Ordering::SeqCst);
}

/// The -showwindows thread takes the facts from here on: the eventfd to poll
/// (readable while facts wait), None if there is none (then no facts come).
/// If a RECORD thread already follows the clients, the first notice is
/// [`Notice::Started`].
pub fn subscribe() -> Option<RawFd> {
    let fd = wake_fd()?;
    let mut q = queue();
    if q.is_none() {
        let mut fresh = Queue::default();
        // LIVE changes under the queue's lock too (see `Live`): the RECORD
        // thread's own Started came either before, when nobody kept it (this
        // one stands for it), or comes after, when LIVE was still 0 here;
        // never both. Every fact queued from here on comes after this.
        if LIVE.load(Ordering::SeqCst) != 0 {
            fresh.put(Notice::Started);
        }
        for f in late().drain(..) {
            fresh.put(Notice::Fact(f));
        }
        *q = Some(fresh);
        follow();
    }
    drop(q);
    signal();
    Some(fd)
}

/// The -showwindows thread is gone: facts are no longer read or kept.
pub fn unsubscribe() {
    let mut q = queue();
    FOLLOWED.store(false, Ordering::SeqCst);
    *q = None;
}

/// Whether the RECORD thread is to read facts.
pub fn followed() -> bool {
    FOLLOWED.load(Ordering::Relaxed)
}

/// Whether a RECORD thread of this process followed the clients before.
pub fn followed_before() -> bool {
    GENERATIONS.load(Ordering::SeqCst) != 0
}

/// Everything waiting for the -showwindows thread, in order; its eventfd is
/// read empty first (a notice queued meanwhile wakes it again).
pub fn drain() -> Vec<Notice> {
    if let Some(fd) = WAKE.get().and_then(Option::as_ref) {
        let mut n: u64 = 0;
        unsafe { libc::read(fd.as_raw_fd(), (&mut n as *mut u64).cast(), 8) };
    }
    queue().as_mut().map(Queue::take).unwrap_or_default()
}

/// A RECORD thread following the clients: [`Notice::Started`] when it
/// begins (RECORD's StartOfData), [`Notice::Stopped`] when it is dropped.
/// Each has its own generation: when the agent restarts, the old RECORD
/// thread is not waited for, so it may end after the new one began. Then
/// its end is no [`Notice::Stopped`] (the new one follows the clients) and
/// its last facts are not delivered (the new one's Started said that what
/// came before it is unknown).
pub struct Live {
    generation: u64,
}

impl Live {
    pub fn start() -> Live {
        let generation = GENERATIONS.fetch_add(1, Ordering::SeqCst) + 1;
        let mut q = queue();
        LIVE.store(generation, Ordering::SeqCst);
        // (a client of an earlier context may have gone since)
        late().clear();
        if let Some(q) = q.as_mut() {
            q.put(Notice::Started);
        }
        drop(q);
        signal();
        Live { generation }
    }

    /// Queues `facts` for the -showwindows thread and wakes it, while this
    /// is the RECORD thread that follows the clients.
    pub fn deliver(&self, facts: Vec<Fact>) {
        if facts.is_empty() {
            return;
        }
        let mut q = queue();
        if LIVE.load(Ordering::SeqCst) != self.generation {
            return;
        }
        let Some(q) = q.as_mut() else {
            let mut late = late();
            for f in facts {
                match f.what {
                    What::LateKeyboard { parts, .. } => {
                        late.retain(|l| l.client != f.client);
                        if parts != 0 {
                            late.push(f);
                        }
                    }
                    What::ClientGone => late.retain(|l| l.client != f.client),
                    _ => {}
                }
            }
            return;
        };
        for f in facts {
            q.put(Notice::Fact(f));
        }
        signal();
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let mut q = queue();
        if LIVE.load(Ordering::SeqCst) != self.generation {
            return;
        }
        LIVE.store(0, Ordering::SeqCst);
        if let Some(q) = q.as_mut() {
            q.put(Notice::Stopped);
        }
        drop(q);
        signal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const XI: u8 = 131;
    const XFIXES: u8 = 138;
    const SAVER: u8 = 144;
    const XKB: u8 = 135;
    const MAJORS: Majors = Majors {
        xinput: Some(XI),
        xfixes: Some(XFIXES),
        saver: Some(SAVER),
        xkb: Some(XKB),
    };
    /// The [`Message`] types' atoms, in [`Message::ALL`]'s order.
    const MESSAGES: Messages = Messages([0x1a3, 0x1a4, XDND_STATUS, 0x1a6, 0x1a7, 0x1a8, 0x1b0]);
    const XDND_STATUS: u32 = 0x1a5;
    /// Atoms of client message types that are no facts.
    const XIM_PROTOCOL: u32 = 0x1c0;
    const XIM_MOREDATA: u32 = 0x1c1;

    /// A format-32 ClientMessage's five items (`data` from [`What::ClientMessage`]).
    fn data32(data: &[u8; 20]) -> [u32; 5] {
        let mut v = [0u32; 5];
        for (i, c) in data.chunks_exact(4).enumerate() {
            v[i] = u32::from_ne_bytes([c[0], c[1], c[2], c[3]]);
        }
        v
    }

    /// Builds a request in either byte order: `op`, the header's second byte,
    /// then the fields (u8, u16 or u32 each), the length filled in.
    #[derive(Clone, Copy)]
    enum F {
        B(u8),
        W(u16),
        L(u32),
    }
    use F::{B, L, W};

    fn req(little: bool, op: u8, minor: u8, fields: &[F]) -> Vec<u8> {
        let mut body = Vec::new();
        for f in fields {
            match *f {
                B(v) => body.push(v),
                W(v) => body.extend(if little {
                    v.to_le_bytes()
                } else {
                    v.to_be_bytes()
                }),
                L(v) => body.extend(if little {
                    v.to_le_bytes()
                } else {
                    v.to_be_bytes()
                }),
            }
        }
        assert_eq!(body.len() % 4, 0, "requests are whole words");
        let words = (body.len() / 4 + 1) as u16;
        let mut r = vec![op, minor];
        r.extend(if little {
            words.to_le_bytes()
        } else {
            words.to_be_bytes()
        });
        r.extend(body);
        r
    }

    /// What `parse` makes of a whole request.
    fn parsed(r: &[u8], little: bool) -> Option<(What, bool)> {
        parse(&MAJORS, &MESSAGES, r[0], r[1], &r[4..], little)
    }

    fn grab_keyboard(little: bool, window: u32) -> Vec<u8> {
        req(
            little,
            GRAB_KEYBOARD,
            1,
            &[L(window), L(1234), B(1), B(0), W(0)],
        )
    }

    /// A ClientMessage event as a SendEvent carries it (format 32).
    fn client_message(type_: u8, format: u8, window: u32, atom: u32) -> Vec<F> {
        let mut f = vec![B(type_), B(format), W(0), L(window), L(atom)];
        for i in 0..5u32 {
            f.push(L(0x0102_0304 + i));
        }
        f
    }

    #[test]
    fn every_fact_request_is_read_in_both_byte_orders() {
        for little in [true, false] {
            let cases: Vec<(Vec<u8>, What, bool)> = vec![
                (
                    grab_keyboard(little, 0x40_0001),
                    What::GrabKeyboard {
                        window: 0x40_0001,
                        owner_events: true,
                        pointer_mode: 1,
                        keyboard_mode: 0,
                        grab_time: 1234,
                        status: 0,
                    },
                    true,
                ),
                (
                    req(little, UNGRAB_KEYBOARD, 0, &[L(77)]),
                    What::UngrabKeyboard { grab_time: 77 },
                    false,
                ),
                (
                    req(
                        little,
                        GRAB_POINTER,
                        0,
                        &[
                            L(0x40_0001),
                            W(0x0004),
                            B(1),
                            B(1),
                            L(0x40_0002),
                            L(0x40_0003),
                            L(5),
                        ],
                    ),
                    What::GrabPointer {
                        window: 0x40_0001,
                        owner_events: false,
                        event_mask: 4,
                        pointer_mode: 1,
                        keyboard_mode: 1,
                        confine_to: 0x40_0002,
                        cursor: 0x40_0003,
                        grab_time: 5,
                        status: 0,
                    },
                    true,
                ),
                (
                    req(little, UNGRAB_POINTER, 0, &[L(0)]),
                    What::UngrabPointer { grab_time: 0 },
                    false,
                ),
                (
                    req(
                        little,
                        GRAB_BUTTON,
                        1,
                        &[
                            L(0x40_0001),
                            W(0x0c),
                            B(0),
                            B(1),
                            L(0),
                            L(0),
                            B(3),
                            B(0),
                            W(0x8000),
                        ],
                    ),
                    What::GrabButton {
                        window: 0x40_0001,
                        owner_events: true,
                        event_mask: 0x0c,
                        pointer_mode: 0,
                        keyboard_mode: 1,
                        confine_to: 0,
                        cursor: 0,
                        button: 3,
                        modifiers: 0x8000,
                    },
                    false,
                ),
                (
                    req(little, UNGRAB_BUTTON, 3, &[L(0x40_0001), W(0x8000), W(0)]),
                    What::UngrabButton {
                        window: 0x40_0001,
                        button: 3,
                        modifiers: 0x8000,
                    },
                    false,
                ),
                (
                    req(
                        little,
                        CHANGE_ACTIVE_POINTER_GRAB,
                        0,
                        &[L(0x40_0005), L(9), W(0x44), W(0)],
                    ),
                    What::ChangeActivePointerGrab {
                        cursor: 0x40_0005,
                        grab_time: 9,
                        event_mask: 0x44,
                    },
                    false,
                ),
                (
                    req(
                        little,
                        GRAB_KEY,
                        1,
                        &[L(0x3dd), W(0x40), B(75), B(1), B(1), B(0), B(0), B(0)],
                    ),
                    What::GrabKey {
                        window: 0x3dd,
                        owner_events: true,
                        modifiers: 0x40,
                        key: 75,
                        pointer_mode: 1,
                        keyboard_mode: 1,
                    },
                    false,
                ),
                (
                    req(little, UNGRAB_KEY, 75, &[L(0x3dd), W(0x40), W(0)]),
                    What::UngrabKey {
                        window: 0x3dd,
                        key: 75,
                        modifiers: 0x40,
                    },
                    false,
                ),
                (
                    req(
                        little,
                        WARP_POINTER,
                        0,
                        &[
                            L(0),
                            L(0x3dd),
                            W(1),
                            W(2),
                            W(3),
                            W(4),
                            W(-5i16 as u16),
                            W(600),
                        ],
                    ),
                    What::WarpPointer {
                        src: 0,
                        dst: 0x3dd,
                        src_x: 1,
                        src_y: 2,
                        src_width: 3,
                        src_height: 4,
                        dst_x: -5,
                        dst_y: 600,
                    },
                    false,
                ),
                (
                    req(little, SET_INPUT_FOCUS, 2, &[L(0x3dd), L(1234)]),
                    What::SetInputFocus {
                        focus: 0x3dd,
                        revert_to: 2,
                        focus_time: 1234,
                    },
                    false,
                ),
                (
                    req(little, FORCE_SCREEN_SAVER, 1, &[]),
                    What::ForceScreenSaver { activate: true },
                    false,
                ),
                (
                    req(little, FORCE_SCREEN_SAVER, 0, &[]),
                    What::ForceScreenSaver { activate: false },
                    false,
                ),
                (
                    req(
                        little,
                        XI,
                        XI_WARP_POINTER,
                        &[
                            L(0),
                            L(0x3dd),
                            L(0),
                            L(0),
                            W(0),
                            W(0),
                            L(100 << 16),
                            L((-1i32 << 16) as u32),
                            W(2),
                            W(0),
                        ],
                    ),
                    What::XiWarpPointer {
                        deviceid: 2,
                        src: 0,
                        dst: 0x3dd,
                        src_x: 0,
                        src_y: 0,
                        src_width: 0,
                        src_height: 0,
                        dst_x: 100 << 16,
                        dst_y: -1 << 16,
                    },
                    false,
                ),
                (
                    // with a one-word event mask
                    req(
                        little,
                        XI,
                        XI_GRAB_DEVICE,
                        &[
                            L(0x40_0001),
                            L(0),
                            L(0),
                            W(3),
                            B(1),
                            B(1),
                            B(0),
                            B(0),
                            W(1),
                            L(0x0000_0006),
                        ],
                    ),
                    What::XiGrabDevice {
                        deviceid: 3,
                        window: 0x40_0001,
                        cursor: 0,
                        grab_time: 0,
                        grab_mode: 1,
                        paired_device_mode: 1,
                        owner_events: false,
                        status: 0,
                    },
                    true,
                ),
                (
                    req(little, XI, XI_UNGRAB_DEVICE, &[L(8), W(3), W(0)]),
                    What::XiUngrabDevice {
                        deviceid: 3,
                        grab_time: 8,
                    },
                    false,
                ),
                (
                    // keycode 75 on the root, a one-word mask, two modifier sets
                    req(
                        little,
                        XI,
                        XI_PASSIVE_GRAB_DEVICE,
                        &[
                            L(0),
                            L(0x3dd),
                            L(0),
                            L(75),
                            W(3),
                            W(2),
                            W(1),
                            B(1),
                            B(1),
                            B(1),
                            B(0),
                            W(0),
                            L(0x0000_0006),
                            L(0),
                            L(0x10),
                        ],
                    ),
                    What::XiPassiveGrab {
                        deviceid: 3,
                        window: 0x3dd,
                        detail: 75,
                        grab_type: 1,
                        grab_mode: 1,
                        paired_device_mode: 1,
                        owner_events: false,
                        num_modifiers: 2,
                        modifiers: vec![0, 0x10],
                    },
                    false,
                ),
                (
                    req(
                        little,
                        XI,
                        XI_PASSIVE_UNGRAB_DEVICE,
                        &[L(0x3dd), L(75), W(3), W(2), B(1), B(0), W(0), L(0), L(0x10)],
                    ),
                    What::XiPassiveUngrab {
                        deviceid: 3,
                        window: 0x3dd,
                        detail: 75,
                        grab_type: 1,
                        num_modifiers: 2,
                        modifiers: vec![0, 0x10],
                    },
                    false,
                ),
                (
                    req(little, XFIXES, XFIXES_HIDE_CURSOR, &[L(0x40_0001)]),
                    What::HideCursor { window: 0x40_0001 },
                    false,
                ),
                (
                    req(little, XFIXES, XFIXES_SHOW_CURSOR, &[L(0x40_0001)]),
                    What::ShowCursor { window: 0x40_0001 },
                    false,
                ),
                (
                    req(little, SAVER, SCREEN_SAVER_SUSPEND, &[L(1)]),
                    What::ScreenSaverSuspend { suspend: true },
                    false,
                ),
                (
                    req(little, SAVER, SCREEN_SAVER_SUSPEND, &[L(0)]),
                    What::ScreenSaverSuspend { suspend: false },
                    false,
                ),
                (
                    // old XCB: a 1-byte bool and three cleared pad bytes
                    req(
                        little,
                        SAVER,
                        SCREEN_SAVER_SUSPEND,
                        &[B(1), B(0), B(0), B(0)],
                    ),
                    What::ScreenSaverSuspend { suspend: true },
                    false,
                ),
            ];
            for (r, want, reply) in cases {
                assert_eq!(
                    parsed(&r, little),
                    Some((want.clone(), reply)),
                    "little {little}: {}",
                    want.name()
                );
                // one byte short of what the server takes, or one word long:
                // a BadLength, no fact
                if r.len() > 4 {
                    let short = &r[4..r.len() - 1];
                    assert_eq!(
                        parse(&MAJORS, &MESSAGES, r[0], r[1], short, little),
                        None,
                        "{}",
                        want.name()
                    );
                }
                let mut long = r[4..].to_vec();
                long.extend([0; 4]);
                assert_eq!(
                    parse(&MAJORS, &MESSAGES, r[0], r[1], &long, little),
                    None,
                    "{}",
                    want.name()
                );
            }
        }
    }

    #[test]
    fn a_send_event_is_a_fact_only_for_a_client_message_the_server_takes() {
        for little in [true, false] {
            let send = |propagate: u8, mask: u32, event: Vec<F>| {
                let mut f = vec![L(0x40_0009), L(mask)];
                f.extend(event);
                req(little, SEND_EVENT, propagate, &f)
            };
            let cm = send(
                1,
                0,
                client_message(CLIENT_MESSAGE, 32, 0x40_0009, XDND_STATUS),
            );
            let Some((
                What::ClientMessage {
                    destination,
                    propagate,
                    event_mask,
                    window,
                    message,
                    message_type,
                    format,
                    data,
                },
                false,
            )) = parsed(&cm, little)
            else {
                panic!("an XdndStatus is a fact");
            };
            assert_eq!(
                (
                    destination,
                    propagate,
                    event_mask,
                    window,
                    message,
                    message_type,
                    format
                ),
                (
                    0x40_0009,
                    true,
                    0,
                    0x40_0009,
                    Message::XdndStatus,
                    XDND_STATUS,
                    32
                )
            );
            // the items in our byte order, whichever the client's
            assert_eq!(
                data32(&data),
                [
                    0x0102_0304,
                    0x0102_0305,
                    0x0102_0306,
                    0x0102_0307,
                    0x0102_0308
                ]
            );
            // the SendEvent bit set by the client is cleared by the server too
            let marked = send(
                0,
                0,
                client_message(CLIENT_MESSAGE | 0x80, 32, 1, XDND_STATUS),
            );
            assert!(parsed(&marked, little).is_some());
            // a synthetic key press (2), button press (4) or any other event is
            // not read: never input
            for t in [2u8, 3, 4, 5, 6, 31] {
                let ev = send(1, 1, client_message(t, 32, 1, XDND_STATUS));
                assert_eq!(parsed(&ev, little), None, "event type {t}");
            }
            // a format other than 8, 16 or 32, or a mask bit no event has, is a BadValue
            assert_eq!(
                parsed(
                    &send(0, 0, client_message(CLIENT_MESSAGE, 7, 1, XDND_STATUS)),
                    little
                ),
                None
            );
            assert_eq!(
                parsed(
                    &send(
                        0,
                        0x0200_0000,
                        client_message(CLIENT_MESSAGE, 32, 1, XDND_STATUS)
                    ),
                    little
                ),
                None
            );
        }
        // format 16 items are swapped as 16-bit, format 8 not at all
        let raw: Vec<u8> = (0..20).collect();
        let other = cfg!(target_endian = "big");
        assert_eq!(
            native_data(&raw, 8, other),
            <[u8; 20]>::try_from(&raw[..]).unwrap()
        );
        let s16 = native_data(&raw, 16, other);
        assert_eq!(&s16[..4], &[1, 0, 3, 2]);
        let s32 = native_data(&raw, 32, other);
        assert_eq!(&s32[..4], &[3, 2, 1, 0]);
        assert_eq!(
            native_data(&raw, 32, !other),
            <[u8; 20]>::try_from(&raw[..]).unwrap()
        );
    }

    /// XIM's X transport (IMdkit's in ibus-x11 and fcitx, libX11's): a
    /// protocol message of up to 20 bytes is one format-8 `_XIM_PROTOCOL`
    /// client message, a longer one a property and a format-32
    /// `_XIM_PROTOCOL` notification, and divided ones `_XIM_MOREDATA`. They
    /// carry the keys typed and the text committed: no fact, whatever their
    /// format; every [`Message`] type is one.
    #[test]
    fn only_the_client_message_types_a_consumer_reads_are_facts() {
        for little in [true, false] {
            let send = |format: u8, atom: u32, data: Vec<F>| {
                let mut f = vec![L(0x40_0009), L(0), B(CLIENT_MESSAGE), B(format), W(0)];
                f.extend([L(0x40_0009), L(atom)]);
                f.extend(data);
                req(little, SEND_EVENT, 0, &f)
            };
            // XIM_COMMIT (63) of the string "pw" (XLookupChars), as a short
            // message is sent
            let commit: Vec<F> = [63u8, 0, 3, 0, 1, 0, 1, 0, 2, 0, 2, 0, b'p', b'w']
                .into_iter()
                .chain([0; 6])
                .map(B)
                .collect();
            let words = |n: usize| (0..n as u32).map(L).collect::<Vec<F>>();
            for (format, atom, data) in [
                (8, XIM_PROTOCOL, commit.clone()),
                (32, XIM_PROTOCOL, words(5)),
                (8, XIM_MOREDATA, commit.clone()),
                // an atom no client message type has, and None
                (32, 0x7777, words(5)),
                (32, 0, words(5)),
            ] {
                assert_eq!(
                    parsed(&send(format, atom, data), little),
                    None,
                    "type {atom:#x} format {format}"
                );
            }
            for (i, m) in Message::ALL.into_iter().enumerate() {
                let Some((What::ClientMessage { message, .. }, false)) =
                    parsed(&send(32, MESSAGES.0[i], words(5)), little)
                else {
                    panic!("{m:?} is a fact");
                };
                assert_eq!(message, m);
            }
            // a format-8 one of a fact's type keeps its bytes as sent
            let Some((What::ClientMessage { data, format, .. }, _)) =
                parsed(&send(8, XDND_STATUS, commit.clone()), little)
            else {
                panic!("an XdndStatus is a fact");
            };
            assert_eq!((format, &data[12..14]), (8, &b"pw"[..]));
        }
        // a server whose atoms are not known reads none
        let r = req(
            true,
            SEND_EVENT,
            0,
            &client_message(CLIENT_MESSAGE, 32, 1, XDND_STATUS),
        );
        assert_eq!(
            parse(&MAJORS, &Messages::default(), r[0], r[1], &r[4..], true),
            None
        );
        // a Reader keeps no fact, and so no ClientGone, for a client that
        // only sent XIM messages
        let mut reader = Reader::new(MAJORS, MESSAGES, 0x20_0000);
        let xim = req(
            true,
            SEND_EVENT,
            0,
            &client_message(CLIENT_MESSAGE, 8, 1, XIM_PROTOCOL),
        );
        reader.request(0x40_0000, xim[0], xim[1], &xim[4..], true, 1, Some(1));
        reader.client_died(0x40_0000);
        assert!(reader.take().is_empty());
        assert_eq!(
            Message::MotifDragAndDrop.atom_name(),
            "_MOTIF_DRAG_AND_DROP_MESSAGE"
        );
    }

    #[test]
    fn a_client_is_late_when_it_asks_for_its_keyboards_state_between_its_window_and_the_reverse_master()
     {
        const ROOT: u32 = 0x21f;
        const CLIENT: u32 = 0x100_0000;
        const WINDOW: u32 = CLIENT | 3;
        const LITTLE: bool = cfg!(target_endian = "little");
        let reader = || Reader::new(MAJORS, MESSAGES, 0x20_0000).screen(ROOT, 0x1f_ffff);
        let create = |window: u32, parent: u32, override_redirect: Option<u32>| {
            let mut f = vec![
                L(window),
                L(parent),
                W(0),
                W(0),
                W(10),
                W(10),
                W(0),
                W(1),
                L(0),
            ];
            match override_redirect {
                // background pixel and override-redirect
                Some(v) => f.extend([L(1 << 1 | 1 << 9), L(0), L(v)]),
                None => f.push(L(0)),
            }
            req(LITTLE, CREATE_WINDOW, 0, &f)
        };
        // GDK's two: the events with all their details, then the details
        let select = |device: u16, on: bool| {
            let (clear, all) = if on { (0, 7) } else { (4, 0) };
            let f = [W(device), W(7), W(clear), W(all), W(0), W(0)];
            let mut f = f.to_vec();
            if !on {
                f.extend([W(0), W(0)]);
            }
            req(LITTLE, XKB, XKB_SELECT_EVENTS, &f)
        };
        let details = |parts: u16| {
            let f = [W(0x100), W(4), W(0), W(0), W(0), W(0), W(0x3fff), W(parts)];
            req(LITTLE, XKB, XKB_SELECT_EVENTS, &f)
        };
        let run = |r: &mut Reader, q: &[u8]| {
            r.request(CLIENT, q[0], q[1], &q[4..], LITTLE, 5, Some(1));
        };
        let adopt = |r: &mut Reader, w: u32| {
            let q = req(LITTLE, XI, XI_SET_CLIENT_POINTER, &[L(w), W(8), W(0)]);
            r.adoption(q[0], q[1], &q[4..], LITTLE, 7);
        };
        // the parts of the state GDK asks for in the second (the effective
        // modifiers and group), and all, as the first alone asks for
        const GDK: u16 = 0x11;
        const ALL: u16 = 0x3fff;
        let fact = |parts: u16, time: u32| Fact {
            client: CLIENT,
            time,
            what: What::LateKeyboard {
                window: WINDOW,
                parts,
            },
        };

        // window, selection, adoption: late; the adoptions at its other
        // windows change nothing, a selection after them ends it
        let mut r = reader();
        run(&mut r, &create(WINDOW, ROOT, Some(0)));
        run(&mut r, &create(WINDOW + 1, ROOT, None));
        assert!(r.asking().is_empty());
        run(&mut r, &select(0x100, true));
        run(&mut r, &details(GDK));
        assert_eq!(
            r.asking(),
            [(CLIENT, WINDOW)],
            "it is to be adopted now, once"
        );
        assert!(r.take().is_empty(), "it still has the core keyboard");
        adopt(&mut r, WINDOW);
        adopt(&mut r, WINDOW + 1);
        assert_eq!(r.take(), [fact(GDK, 7)]);
        run(&mut r, &details(GDK));
        run(&mut r, &details(GDK));
        assert_eq!(r.take(), [fact(0, 5)]);
        assert!(r.asking().is_empty(), "it has the reverse master");
        r.client_died(CLIENT);
        assert_eq!(r.take().len(), 1, "its end");
        // the adoption fell between GDK's two: only the second counts
        let mut r = reader();
        run(&mut r, &create(WINDOW, ROOT, None));
        run(&mut r, &select(0x100, true));
        adopt(&mut r, WINDOW);
        run(&mut r, &details(GDK));
        assert_eq!(r.take(), [fact(ALL, 7), fact(0, 5)]);
        // a late one that then asks for no state events is sent none either
        let mut r = reader();
        run(&mut r, &create(WINDOW, ROOT, None));
        run(&mut r, &select(0x100, true));
        adopt(&mut r, WINDOW);
        run(&mut r, &select(0x100, false));
        assert_eq!(r.take(), [fact(ALL, 7), fact(0, 5)]);
        // GTK 4: its leader window, which it selects right after, is
        // override-redirect, and it gets the reverse master at its first
        // top-level. The leader is the one that stays
        let mut r = reader();
        run(&mut r, &create(WINDOW, ROOT, Some(1)));
        run(&mut r, &select(0x100, true));
        run(&mut r, &details(GDK));
        run(&mut r, &create(WINDOW + 1, ROOT, Some(0)));
        adopt(&mut r, WINDOW + 1);
        assert_eq!(r.take(), [fact(GDK, 7)]);

        // none of these is late, nor is to be adopted for having asked
        let none = |what: &str, steps: &dyn Fn(&mut Reader)| {
            let mut r = reader();
            steps(&mut r);
            r.client_died(CLIENT);
            assert!(r.take().is_empty(), "{what}");
            assert!(r.asking().is_empty(), "{what}");
        };
        none("adopted in time", &|r| {
            run(r, &create(WINDOW, ROOT, None));
            adopt(r, WINDOW);
            run(r, &select(0x100, true));
            run(r, &details(0x11));
        });
        none("asked before it had a window (Qt, Java)", &|r| {
            run(r, &select(0x100, true));
            run(r, &create(WINDOW, ROOT, None));
            adopt(r, WINDOW);
        });
        none("menus and tooltips after it had the reverse master", &|r| {
            run(r, &create(WINDOW, ROOT, None));
            adopt(r, WINDOW);
            run(r, &create(WINDOW + 1, ROOT, Some(1)));
            run(r, &select(0x100, true));
            run(r, &create(WINDOW + 2, ROOT, None));
            adopt(r, WINDOW + 2);
        });
        none("a launcher, which does not ask (dmenu)", &|r| {
            run(r, &create(WINDOW, ROOT, Some(1)));
        });
        none("a splash screen, and no selection", &|r| {
            run(r, &create(WINDOW, ROOT, Some(1)));
            run(r, &create(WINDOW + 1, ROOT, None));
            adopt(r, WINDOW + 1);
        });
        none("asked before any window, a splash screen first", &|r| {
            run(r, &select(0x100, true));
            run(r, &create(WINDOW, ROOT, Some(1)));
            run(r, &create(WINDOW + 1, ROOT, None));
            adopt(r, WINDOW + 1);
        });
        none("only a child window by then", &|r| {
            run(r, &create(WINDOW, 0x500_0001, None));
            run(r, &select(0x100, true));
            run(r, &create(WINDOW + 1, ROOT, None));
            adopt(r, WINDOW + 1);
        });
        none("the core keyboard by its number", &|r| {
            run(r, &create(WINDOW, ROOT, None));
            run(r, &select(3, true));
            adopt(r, WINDOW);
        });
        none("asked for no state events any more", &|r| {
            run(r, &create(WINDOW, ROOT, None));
            run(r, &select(0x100, true));
            assert_eq!(r.asking(), [(CLIENT, WINDOW)]);
            run(r, &select(0x100, false));
            adopt(r, WINDOW);
        });
        none("every part of the state off", &|r| {
            run(r, &create(WINDOW, ROOT, None));
            run(r, &select(0x100, true));
            assert_eq!(r.asking(), [(CLIENT, WINDOW)]);
            run(r, &details(0));
            adopt(r, WINDOW);
        });
        none("a client of the other byte order", &|r| {
            let f = [
                L(WINDOW),
                L(ROOT),
                W(0),
                W(0),
                W(9),
                W(9),
                W(0),
                W(1),
                L(0),
                L(0),
            ];
            let q = req(!LITTLE, CREATE_WINDOW, 0, &f);
            r.request(CLIENT, q[0], q[1], &q[4..], !LITTLE, 5, Some(1));
            let f = [W(0x100), W(7), W(0), W(7), W(0), W(0)];
            let q = req(!LITTLE, XKB, XKB_SELECT_EVENTS, &f);
            r.request(CLIENT, q[0], q[1], &q[4..], !LITTLE, 5, Some(1));
            adopt(r, WINDOW);
        });
        none("a new client in a gone one's slot", &|r| {
            run(r, &create(WINDOW, ROOT, None));
            run(r, &select(0x100, true));
            assert_eq!(r.asking(), [(CLIENT, WINDOW)]);
            r.client_died(CLIENT);
            run(r, &create(WINDOW, ROOT, None));
            adopt(r, WINDOW);
        });
    }

    /// After an agent restart: a client that was there may have the reverse
    /// keyboard already, or be late since before, so it is never called late,
    /// and its selection is told in any case. One that connects from then on
    /// is judged as in the first context.
    #[test]
    fn a_later_context_judges_only_the_clients_that_connect_in_it() {
        use super::super::record::{CLIENT_DIED, CLIENT_STARTED};
        const ROOT: u32 = 0x21f;
        const LITTLE: bool = cfg!(target_endian = "little");
        let mut r = Reader::new(MAJORS, MESSAGES, 0x20_0000)
            .screen(ROOT, 0x1f_ffff)
            .resumed(true);
        let run = |r: &mut Reader, client: u32, op: u8, minor: u8, f: &[F]| {
            let q = req(LITTLE, op, minor, f);
            r.request(client, q[0], q[1], &q[4..], LITTLE, 5, Some(1));
        };
        let gdk = |r: &mut Reader, client: u32| {
            let f = [
                L(client | 3),
                L(ROOT),
                W(0),
                W(0),
                W(1),
                W(1),
                W(0),
                W(1),
                L(0),
                L(0),
            ];
            run(r, client, CREATE_WINDOW, 0, &f);
            let f = [W(0x100), W(7), W(0), W(7), W(0), W(0)];
            run(r, client, XKB, XKB_SELECT_EVENTS, &f);
        };
        let adopt = |r: &mut Reader, client: u32| {
            let q = req(
                LITTLE,
                XI,
                XI_SET_CLIENT_POINTER,
                &[L(client | 3), W(8), W(0)],
            );
            r.adoption(q[0], q[1], &q[4..], LITTLE, 7);
        };
        let late = |r: &mut Reader| -> Vec<(u32, u32, u16)> {
            r.take()
                .iter()
                .map(|f| match f.what {
                    What::LateKeyboard { window, parts } => (f.client, window, parts),
                    ref w => panic!("{w:?}"),
                })
                .collect()
        };
        let (old, new) = (0x100_0000, 0x120_0000);
        // it was there: another window of its, and a selection
        gdk(&mut r, old);
        assert_eq!(late(&mut r), [(old, 0, 0)], "it is late no more");
        adopt(&mut r, old);
        assert!(late(&mut r).is_empty());
        gdk(&mut r, old);
        assert_eq!(late(&mut r), [(old, 0, 0)], "and again after an adoption");
        // it came since
        r.record(&record_reply(CLIENT_STARTED, new, Vec::new(), 0, 0));
        gdk(&mut r, new);
        assert!(late(&mut r).is_empty());
        adopt(&mut r, new);
        assert_eq!(late(&mut r), [(new, new | 3, 0x3fff)]);
        // its slot's next client, whose start is not seen (it cannot happen)
        r.record(&record_reply(CLIENT_DIED, new, Vec::new(), 0, 0));
        assert_eq!(r.take().len(), 1, "its end");
        gdk(&mut r, new);
        adopt(&mut r, new);
        assert_eq!(late(&mut r), [(new, 0, 0)]);
    }

    #[test]
    fn values_the_server_refuses_and_other_requests_are_no_facts() {
        // ForceScreenSaver's mode 2 is a BadValue
        assert_eq!(parsed(&req(true, FORCE_SCREEN_SAVER, 2, &[]), true), None);
        // another extension's minor 29, XFIXES' other requests, XI's
        // XIAllowEvents (53) and Suspend's neighbours
        assert_eq!(parsed(&req(true, 140, 29, &[L(1)]), true), None);
        assert_eq!(parsed(&req(true, XFIXES, 28, &[L(1)]), true), None);
        assert_eq!(
            parsed(&req(true, XI, 53, &[L(0), W(3), B(0), B(0)]), true),
            None
        );
        assert_eq!(parsed(&req(true, SAVER, 4, &[L(1)]), true), None);
        // core requests next to the ones read
        for op in [24u8, 35, 40, 42, 114, 116] {
            assert_eq!(
                parse(&MAJORS, &MESSAGES, op, 0, &[0; 20], true),
                None,
                "op {op}"
            );
        }
        // an engine without the extensions has none of their facts
        let none = Majors::default();
        let hide = req(true, XFIXES, XFIXES_HIDE_CURSOR, &[L(1)]);
        assert_eq!(
            parse(&none, &MESSAGES, hide[0], hide[1], &hide[4..], true),
            None
        );
        // XIGrabDevice whose mask length runs past the request
        let mut bad = req(
            true,
            XI,
            XI_GRAB_DEVICE,
            &[L(1), L(0), L(0), W(3), B(1), B(1), B(0), B(0), W(2), L(6)],
        );
        assert_eq!(parsed(&bad, true), None);
        bad.truncate(8);
        assert_eq!(parsed(&bad, true), None);
        // XIPassiveGrabDevice with more modifiers than it carries
        let short_mods = req(
            true,
            XI,
            XI_PASSIVE_GRAB_DEVICE,
            &[
                L(0),
                L(1),
                L(0),
                L(75),
                W(3),
                W(3),
                W(0),
                B(1),
                B(1),
                B(1),
                B(0),
                W(0),
                L(0),
                L(0x10),
            ],
        );
        assert_eq!(parsed(&short_mods, true), None);
    }

    #[test]
    fn a_passive_grab_keeps_at_most_max_modifiers_sets() {
        let n = (MAX_MODIFIERS + 3) as u16;
        let mut f = vec![
            L(0),
            L(0x3dd),
            L(0),
            L(75),
            W(3),
            W(n),
            W(0),
            B(1),
            B(1),
            B(1),
            B(0),
            W(0),
        ];
        f.extend((0..u32::from(n)).map(L));
        let r = req(true, XI, XI_PASSIVE_GRAB_DEVICE, &f);
        let Some((
            What::XiPassiveGrab {
                num_modifiers,
                modifiers,
                ..
            },
            false,
        )) = parsed(&r, true)
        else {
            panic!("a passive grab");
        };
        assert_eq!(num_modifiers, n);
        assert_eq!(modifiers, (0..MAX_MODIFIERS as u32).collect::<Vec<_>>());
    }

    /// A grab reply (GrabPointer/GrabKeyboard: status in byte 1; XIGrabDevice:
    /// its minor opcode in byte 1, the status in byte 8).
    fn reply(little: bool, seq: u16, byte1: u8, byte8: u8) -> Vec<u8> {
        let mut r = vec![X_REPLY, byte1];
        r.extend(if little {
            seq.to_le_bytes()
        } else {
            seq.to_be_bytes()
        });
        r.extend([0; 4]); // length 0
        r.push(byte8);
        r.resize(32, 0);
        r
    }

    fn whats(r: &mut Reader) -> Vec<What> {
        r.take().into_iter().map(|f| f.what).collect()
    }

    #[test]
    fn a_grab_is_a_fact_with_its_replys_status() {
        for little in [true, false] {
            let mut r = Reader::new(MAJORS, MESSAGES, 0x20_0000);
            let gk = grab_keyboard(little, 0x40_0001);
            r.request(0x40_0000, gk[0], gk[1], &gk[4..], little, 50, Some(7));
            assert!(r.take().is_empty(), "nothing before the reply");
            // the reply to request 7: AlreadyGrabbed
            r.replies(0x40_0000, &reply(little, 7, 1, 0), little, false, 7);
            let f = r.take();
            assert_eq!(f.len(), 1);
            assert_eq!((f[0].client, f[0].time), (0x40_0000, 50));
            assert!(matches!(f[0].what, What::GrabKeyboard { status: 1, .. }));
            // XIGrabDevice: Success in byte 8
            let xg = req(
                little,
                XI,
                XI_GRAB_DEVICE,
                &[L(1), L(0), L(0), W(3), B(1), B(1), B(0), B(0), W(0)],
            );
            r.request(0x40_0000, xg[0], xg[1], &xg[4..], little, 60, Some(9));
            r.replies(
                0x40_0000,
                &reply(little, 9, XI_GRAB_DEVICE, 0),
                little,
                false,
                9,
            );
            assert!(matches!(
                whats(&mut r)[..],
                [What::XiGrabDevice { status: 0, .. }]
            ));
        }
    }

    #[test]
    fn a_grab_that_got_an_error_is_no_fact_and_replies_pair_by_sequence() {
        let mut r = Reader::new(MAJORS, MESSAGES, 0x20_0000);
        let c = 0x40_0000;
        let gk = grab_keyboard(true, 1);
        let gp = req(
            true,
            GRAB_POINTER,
            0,
            &[L(1), W(0), B(1), B(1), L(0), L(0), L(0)],
        );
        // 10: GrabKeyboard (BadWindow: no reply), 11: GrabPointer, 12: GrabKeyboard
        r.request(c, gk[0], gk[1], &gk[4..], true, 1, Some(10));
        r.request(c, gp[0], gp[1], &gp[4..], true, 2, Some(11));
        r.request(c, gk[0], gk[1], &gk[4..], true, 3, Some(12));
        // one block with the replies to 11 and 12 (the block began at 11)
        let mut block = reply(true, 11, 0, 0);
        block.extend(reply(true, 12, 3, 0));
        r.replies(c, &block, true, false, 11);
        let f = r.take();
        assert_eq!(f.len(), 2);
        assert!(matches!(f[0].what, What::GrabPointer { status: 0, .. }));
        assert_eq!(f[0].time, 2);
        assert!(matches!(f[1].what, What::GrabKeyboard { status: 3, .. }));
        assert!(r.pending.is_empty(), "nothing waits");
        // a reply nobody waits for (a grab from before RECORD started) is passed over
        r.replies(c, &reply(true, 99, 0, 0), true, false, 99);
        assert!(r.take().is_empty());
        // another client's reply does not answer this client's grab
        r.request(c, gk[0], gk[1], &gk[4..], true, 4, Some(13));
        r.replies(0x60_0000, &reply(true, 13, 0, 0), true, false, 13);
        assert!(r.take().is_empty());
        r.replies(c, &reply(true, 13, 0, 0), true, false, 13);
        assert_eq!(r.take().len(), 1);
    }

    #[test]
    fn sequence_numbers_pair_across_the_16_bit_wrap() {
        assert_eq!(full_seq(0x1_fff0, 0xfff0), 0x1_fff0);
        assert_eq!(full_seq(0x1_fff0, 0xffff), 0x1_ffff);
        assert_eq!(full_seq(0x1_fff0, 0x0003), 0x2_0003);
        assert_eq!(full_seq(u32::MAX, 0x0001), 1);
        let mut r = Reader::new(MAJORS, MESSAGES, 0x20_0000);
        let c = 0x40_0000;
        let gk = grab_keyboard(true, 1);
        r.request(c, gk[0], gk[1], &gk[4..], true, 1, Some(0x1_fffe));
        r.request(c, gk[0], gk[1], &gk[4..], true, 2, Some(0x2_0001));
        let mut block = reply(true, 0xfffe, 0, 0);
        block.extend(reply(true, 0x0001, 4, 0));
        r.replies(c, &block, true, false, 0x1_fffe);
        let f = r.take();
        assert_eq!(f.len(), 2);
        assert!(matches!(f[1].what, What::GrabKeyboard { status: 4, .. }));
        // and the requests' own sequence numbers wrap at 2^32
        r.request(c, gk[0], gk[1], &gk[4..], true, 3, Some(u32::MAX));
        r.request(c, gk[0], gk[1], &gk[4..], true, 4, Some(0));
        let mut block = reply(true, 0xffff, 0, 0);
        block.extend(reply(true, 0, 0, 0));
        r.replies(c, &block, true, false, u32::MAX);
        assert_eq!(r.take().len(), 2);
    }

    /// With FromServerTime in the element header, RECORD puts the server
    /// time (in our byte order) before each reply: the replies pair the
    /// same.
    #[test]
    fn replies_after_a_server_time_word_pair_the_same() {
        for little in [true, false] {
            let mut r = Reader::new(MAJORS, MESSAGES, 0x20_0000);
            let c = 0x40_0000;
            let gk = grab_keyboard(little, 1);
            r.request(c, gk[0], gk[1], &gk[4..], little, 1, Some(20));
            r.request(c, gk[0], gk[1], &gk[4..], little, 2, Some(21));
            let mut block = Vec::new();
            for (seq, status) in [(20, 0), (21, 3)] {
                block.extend(0xdead_beef_u32.to_ne_bytes());
                block.extend(reply(little, seq, status, 0));
            }
            r.replies(c, &block, little, true, 20);
            assert!(matches!(
                whats(&mut r)[..],
                [
                    What::GrabKeyboard { status: 0, .. },
                    What::GrabKeyboard { status: 3, .. }
                ]
            ));
            // the same block read without the time words pairs nothing
            r.request(c, gk[0], gk[1], &gk[4..], little, 3, Some(20));
            r.replies(c, &block, little, false, 20);
            assert!(r.take().is_empty());
            // and a time word with no reply after it ends the block
            r.request(c, gk[0], gk[1], &gk[4..], little, 4, Some(20));
            r.replies(c, &block[..36 + 4], little, true, 20);
            assert_eq!(r.take().len(), 1);
        }
        // as the Reader takes it from RECORD's element header
        use super::super::record::FROM_SERVER;
        let mut r = Reader::new(MAJORS, MESSAGES, 0x20_0000);
        let little = cfg!(target_endian = "little");
        let gk = grab_keyboard(little, 1);
        r.request(0x40_0000, gk[0], gk[1], &gk[4..], little, 1, Some(5));
        let mut data = 7u32.to_ne_bytes().to_vec();
        data.extend(reply(little, 5, 1, 0));
        let header = u8::from(HType::FROM_SERVER_TIME) | u8::from(HType::FROM_CLIENT_SEQUENCE);
        r.record(&record_reply(FROM_SERVER, 0x40_0000, data, header, 5));
        assert!(matches!(
            whats(&mut r)[..],
            [What::GrabKeyboard { status: 1, .. }]
        ));
    }

    #[test]
    fn waiting_grabs_are_bounded_and_go_with_their_client() {
        let mut r = Reader::new(MAJORS, MESSAGES, 0x20_0000);
        let c = 0x40_0000;
        let gk = grab_keyboard(true, 1);
        for seq in 0..100 {
            r.request(c, gk[0], gk[1], &gk[4..], true, 0, Some(seq));
        }
        assert_eq!(r.pending[&c].len(), MAX_PENDING);
        // the oldest went: 99's reply still pairs
        r.replies(c, &reply(true, 99, 0, 0), true, false, 99);
        assert_eq!(r.take().len(), 1);
        r.request(c, gk[0], gk[1], &gk[4..], true, 0, Some(100));
        r.client_died(c);
        assert!(r.pending.is_empty());
        // its end is a fact, since it had one; a client without one leaves none
        assert_eq!(whats(&mut r), vec![What::ClientGone]);
        r.client_died(0x60_0000);
        assert!(r.take().is_empty());
        // without a sequence number a grab can't be paired: no fact
        r.request(c, gk[0], gk[1], &gk[4..], true, 0, None);
        assert!(r.pending.is_empty());
    }

    /// RECORD's reply for `client` in `category`: a FromClient block is
    /// `[time][seq][request]...`, a FromServer one whole replies.
    fn record_reply(
        category: u8,
        client: u32,
        data: Vec<u8>,
        header: u8,
        first: u32,
    ) -> EnableContextReply {
        EnableContextReply {
            category,
            sequence: 0,
            element_header: header,
            client_swapped: false,
            xid_base: client,
            server_time: 0,
            rec_sequence_num: first,
            data,
        }
    }

    #[test]
    fn the_reader_takes_record_blocks_and_skips_the_bridges_own_clients() {
        use super::super::record::{CLIENT_DIED, FROM_CLIENT, FROM_SERVER};
        let header = u8::from(HType::FROM_CLIENT_TIME) | u8::from(HType::FROM_CLIENT_SEQUENCE);
        let little = cfg!(target_endian = "little");
        let agent = 0x20_0000;
        let c = 0x40_0000;
        // [time][seq][request]...
        let block = |reqs: &[(u32, u32, Vec<u8>)]| {
            let mut b = Vec::new();
            for (time, seq, req) in reqs {
                b.extend(time.to_ne_bytes());
                b.extend(seq.to_ne_bytes());
                b.extend(req);
            }
            b
        };
        let grab = block(&[(100, 5, grab_keyboard(little, 0x40_0001))]);
        let hides = block(&[
            (
                101,
                6,
                req(little, XFIXES, XFIXES_HIDE_CURSOR, &[L(0x40_0001)]),
            ),
            (
                102,
                7,
                req(little, XFIXES, XFIXES_SHOW_CURSOR, &[L(0x40_0001)]),
            ),
        ]);
        let mut r = Reader::new(MAJORS, MESSAGES, agent);
        // as the server records them: the grab, its reply (a block of its
        // own: another category), then the next requests
        for (who, category, data, first) in [
            (c, FROM_CLIENT, grab.clone(), 5),
            (c, FROM_SERVER, reply(little, 5, 0, 0), 5),
            (c, FROM_CLIENT, hides.clone(), 6),
            // the agent's own requests and replies: none
            (agent, FROM_CLIENT, grab, 5),
            (agent, FROM_SERVER, reply(little, 5, 0, 0), 5),
            (agent, FROM_CLIENT, hides, 6),
            (agent, CLIENT_DIED, vec![0; 4], 0),
            (c, CLIENT_DIED, vec![0; 4], 0),
        ] {
            r.record(&record_reply(category, who, data, header, first));
        }
        let got: Vec<(u32, u32, &str)> = r
            .take()
            .iter()
            .map(|f| (f.client, f.time, f.what.name()))
            .collect();
        assert_eq!(
            got,
            vec![
                (c, 100, "GrabKeyboard"),
                (c, 101, "XFixesHideCursor"),
                (c, 102, "XFixesShowCursor"),
                (c, 0, "ClientGone")
            ]
        );
    }

    /// A connection of the bridge's own process whose base its thread has
    /// not recorded yet (the tray's, the -showwindows thread's, as the X
    /// server can report a connection before that): the RECORD thread's
    /// classifier knows it by its process, and its requests are no facts;
    /// once another client has its base, that client's are.
    #[test]
    fn a_connection_known_as_the_bridges_own_by_its_process_asks_nothing() {
        use super::super::record::{CLIENT_DIED, FROM_CLIENT, FROM_SERVER};
        let header = u8::from(HType::FROM_CLIENT_TIME) | u8::from(HType::FROM_CLIENT_SEQUENCE);
        let little = cfg!(target_endian = "little");
        let (agent, ours, c) = (0x20_0000, 0x60_0000, 0x40_0000);
        let block = |time: u32, seq: u32, req: Vec<u8>| {
            let mut b = Vec::new();
            b.extend(time.to_ne_bytes());
            b.extend(seq.to_ne_bytes());
            b.extend(req);
            b
        };
        let mut r = Reader::new(MAJORS, MESSAGES, agent);
        r.own_client(ours, true);
        r.own_client(c, false);
        for (who, category, data, first) in [
            (
                ours,
                FROM_CLIENT,
                block(100, 5, grab_keyboard(little, 0x60_0001)),
                5,
            ),
            (ours, FROM_SERVER, reply(little, 5, 0, 0), 5),
            (
                c,
                FROM_CLIENT,
                block(101, 9, grab_keyboard(little, 0x40_0001)),
                9,
            ),
            (c, FROM_SERVER, reply(little, 9, 0, 0), 9),
            (ours, CLIENT_DIED, vec![0; 4], 0),
        ] {
            r.record(&record_reply(category, who, data, header, first));
        }
        let got: Vec<(u32, u32, &str)> = r
            .take()
            .iter()
            .map(|f| (f.client, f.time, f.what.name()))
            .collect();
        assert_eq!(got, vec![(c, 101, "GrabKeyboard")]);
        // the slot goes to another client, which is no connection of ours
        r.own_client(ours, false);
        for (category, data, first) in [
            (
                FROM_CLIENT,
                block(102, 3, grab_keyboard(little, 0x60_0001)),
                3,
            ),
            (FROM_SERVER, reply(little, 3, 0, 0), 3),
        ] {
            r.record(&record_reply(category, ours, data, header, first));
        }
        let got: Vec<(u32, u32, &str)> = r
            .take()
            .iter()
            .map(|f| (f.client, f.time, f.what.name()))
            .collect();
        assert_eq!(got, vec![(ours, 102, "GrabKeyboard")]);
    }

    /// A suspend by one of the bridge's own connections (the reverse path's,
    /// the agent's, the tray's) is no fact: it must not inhibit GNOME's idle
    /// screen saver, while another client's suspend must.
    #[test]
    fn a_suspend_from_a_connection_of_ours_is_no_fact() {
        use super::super::record::FROM_CLIENT;
        let header = u8::from(HType::FROM_CLIENT_TIME) | u8::from(HType::FROM_CLIENT_SEQUENCE);
        let little = cfg!(target_endian = "little");
        let (agent, ours, c) = (0x20_0000, 0x60_0000, 0x40_0000);
        let block = |time: u32, seq: u32, req: Vec<u8>| {
            let mut b = Vec::new();
            b.extend(time.to_ne_bytes());
            b.extend(seq.to_ne_bytes());
            b.extend(req);
            b
        };
        let suspend = |seq| {
            block(
                100 + seq,
                seq,
                req(little, SAVER, SCREEN_SAVER_SUSPEND, &[L(1)]),
            )
        };
        let mut r = Reader::new(MAJORS, MESSAGES, agent);
        r.own_client(ours, true);
        r.own_client(c, false);
        for (who, data) in [(ours, suspend(5)), (c, suspend(6))] {
            r.record(&record_reply(FROM_CLIENT, who, data, header, 5));
        }
        let got: Vec<(u32, &str)> = r.take().iter().map(|f| (f.client, f.what.name())).collect();
        assert_eq!(got, vec![(c, "ScreenSaverSuspend")]);
    }

    #[test]
    fn facts_print_one_line_without_message_data() {
        let f = Fact {
            client: 0x40_0000,
            time: 9,
            what: What::ClientMessage {
                destination: 0x40_0009,
                propagate: false,
                event_mask: 0,
                window: 0x40_0009,
                message: Message::XdndStatus,
                message_type: XDND_STATUS,
                format: 32,
                data: [0xab; 20],
            },
        };
        let s = f.to_string();
        assert_eq!(
            s,
            "SendEvent(ClientMessage) client 0x400000 time 9: to 0x400009 propagate false mask 0x0: \
             window 0x400009 type XdndStatus (atom 421) format 32"
        );
        let g = Fact {
            client: 1,
            time: 2,
            what: What::GrabKeyboard {
                window: 3,
                owner_events: false,
                pointer_mode: 1,
                keyboard_mode: 1,
                grab_time: 0,
                status: 3,
            },
        };
        assert!(g.to_string().ends_with(": NotViewable"), "{g}");
        let p = What::XiPassiveGrab {
            deviceid: 3,
            window: 1,
            detail: 75,
            grab_type: 1,
            grab_mode: 1,
            paired_device_mode: 1,
            owner_events: false,
            num_modifiers: 70,
            modifiers: vec![0, 0x10],
        };
        let line = Fact {
            client: 1,
            time: 0,
            what: p,
        }
        .to_string();
        assert!(
            line.contains("modifiers [0x0,0x10,... (70 in all)]"),
            "{line}"
        );
    }

    #[test]
    fn the_queue_counts_what_did_not_fit_and_keeps_its_order() {
        let fact = |n: u32| {
            Notice::Fact(Fact {
                client: n,
                time: 0,
                what: What::ClientGone,
            })
        };
        let mut q = Queue::default();
        q.put(Notice::Started);
        for n in 0..(CAP as u32 + 10) {
            q.put(fact(n));
        }
        // full: facts are counted; Stopped still goes in, after a Lost for them
        q.put(Notice::Stopped);
        q.put(fact(1));
        let out = q.take();
        // Started and CAP - 1 facts, then the 11 that did not fit, Stopped,
        // and the one after it
        assert_eq!(out.len(), CAP + 3);
        assert_eq!(out[0], Notice::Started);
        assert_eq!(out[CAP - 1], fact(CAP as u32 - 2));
        assert_eq!(out[CAP], Notice::Lost(11));
        assert_eq!(out[CAP + 1], Notice::Stopped);
        assert_eq!(out[CAP + 2], Notice::Lost(1));
        assert!(q.take().is_empty());
    }

    /// The process-wide queue: nothing is kept before the -showwindows thread
    /// subscribes; then its eventfd is readable while facts wait, and a
    /// RECORD thread already running is announced first.
    #[test]
    fn the_showwindows_thread_is_woken_for_what_it_subscribed_to() {
        let poll = |fd: RawFd| {
            let mut p = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe { libc::poll(&mut p, 1, 0) };
            p.revents & libc::POLLIN != 0
        };
        let fact = |n: u32| Fact {
            client: n,
            time: 0,
            what: What::ClientGone,
        };
        // (this test alone uses the statics)
        let live = Live::start();
        live.deliver(vec![fact(1)]);
        assert!(!followed());
        assert!(queue().is_none(), "nobody takes facts: none are kept");
        // but the clients that are late for their keyboard's state, and are
        // still so: 3 is
        follow();
        assert!(followed());
        let late = |client: u32, parts: u16| Fact {
            client,
            time: 9,
            what: What::LateKeyboard { window: 1, parts },
        };
        live.deliver(vec![late(1, 0x11), late(2, 0x11), late(3, 0x11)]);
        live.deliver(vec![fact(1), late(2, 0)]);
        assert!(queue().is_none());
        let fd = subscribe().expect("an eventfd");
        assert!(followed());
        assert!(poll(fd));
        assert_eq!(
            drain(),
            vec![Notice::Started, Notice::Fact(late(3, 0x11))],
            "RECORD's start, then the late client"
        );
        assert!(!poll(fd), "read empty");
        live.deliver(vec![fact(2), fact(3)]);
        assert!(poll(fd));
        assert_eq!(drain(), vec![Notice::Fact(fact(2)), Notice::Fact(fact(3))]);
        drop(live);
        assert_eq!(drain(), vec![Notice::Stopped]);
        assert_eq!(subscribe(), Some(fd), "subscribing again keeps the queue");
        assert!(drain().is_empty());
        // a RECORD thread starting while subscribed: one Started
        let live = Live::start();
        assert_eq!(drain(), vec![Notice::Started]);
        // the agent restarted: a new RECORD thread began before the old one
        // ended. The old one's last facts and its end are passed over, and
        // the new one's facts and end are the ones that count
        let new = Live::start();
        assert_eq!(drain(), vec![Notice::Started]);
        live.deliver(vec![fact(5)]);
        drop(live);
        assert!(
            drain().is_empty(),
            "the old thread's facts and end are none"
        );
        assert_ne!(
            LIVE.load(Ordering::SeqCst),
            0,
            "the new one follows the clients"
        );
        new.deliver(vec![fact(6)]);
        assert_eq!(drain(), vec![Notice::Fact(fact(6))]);
        drop(new);
        assert_eq!(drain(), vec![Notice::Stopped]);
        assert_eq!(LIVE.load(Ordering::SeqCst), 0);
        let live = Live::start();
        assert_eq!(drain(), vec![Notice::Started]);
        // the -showwindows thread gone: nothing is read or kept
        unsubscribe();
        assert!(!followed());
        live.deliver(vec![fact(4)]);
        assert!(queue().is_none());
        // subscribing while one runs announces it, once; a client that was
        // late in an earlier context may have gone since
        live.deliver(vec![late(4, 0x11)]);
        drop(live);
        let live = Live::start();
        assert_eq!(subscribe(), Some(fd));
        assert_eq!(drain(), vec![Notice::Started]);
        drop(live);
        unsubscribe();
    }
}
