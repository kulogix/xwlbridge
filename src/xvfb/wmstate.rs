//! `-showwindows`: the window manager's state of a shown toplevel and its
//! `_NET_WM_STATE`, kept the way mutter keeps them for an X window on GNOME's
//! own Xwayland (winstate audit C3, W0 and W14). Pure: no X and no Wayland,
//! so every rule is a table test against mutter 50.1's source.
//!
//! The bridge is the engine display's window manager
//! (`_NET_SUPPORTING_WM_CHECK`), so the property is the bridge's, as it is
//! mutter's natively:
//! - at map, the client's pre-map property is read once ([`initial`]), as
//!   mutter's `reload_net_wm_state` reads it at manage time;
//! - the bridge then writes the whole property from its own state, in
//!   mutter's order ([`net_wm_state`]), and again whenever that state
//!   changes;
//! - after map a client changes the state only by asking ([`request`], the
//!   `_NET_WM_STATE` client message). A client's own write of the property
//!   is ignored, as mutter ignores it ("we should be the one who set the
//!   property in the first place"), until the next rewrite;
//! - when the client withdraws the window the property is deleted, so its
//!   next map starts afresh.
//!
//! What the client asked for before map that the compositor carries out is
//! asked for before the window's first commit ([`at_map`], winstate audit
//! W9a), so the desktop opens the window maximised, fullscreen or (after its
//! first frame) minimised, as mutter applies the pre-map state at manage
//! time: the window's first frame on the desktop is already in that state.
//! The compositor answers each request with a configure of its own, in
//! order ([`Answers`], [`configured`]).
//!
//! ICCCM's `WM_STATE` ([`wm_state`]) is the window manager's too: Normal
//! from the map, Iconic while the desktop has the window minimised or on
//! another workspace (the window extension's `hidden` feature), and
//! Withdrawn when the client withdraws the window, as mutter writes it.
//!
//! What the desktop does not carry out for a window is not published
//! ([`Carried`]): the property says what the desktop does with the window,
//! not only what the client wished, with three exceptions: demands-attention
//! is what the desktop was told (mutter decides it, and the desktop does not
//! report it yet), a modal asked for after map is kept as declared, and a
//! pre-map maximise and fullscreen are kept as accepted requests from the map
//! until the compositor answers them ([`mapped`]). A client that wrote
//! `_NET_WM_STATE_MAXIMIZED_*` before map reads "maximised" back only while
//! the desktop has its window maximised (GTK 3's restore button), and
//! `_NET_WM_STATE_FOCUSED` follows the desktop's keyboard focus (GTK 3's
//! `:backdrop`).
//!
//! Decisions (fidelity first: GNOME's own Xwayland is the reference):
//! - `_NET_WM_STATE_STAYS_ON_TOP` alone is not keep-above: mutter has no such
//!   atom (winstate audit D11, settled native). Qt writes it together with
//!   `_NET_WM_STATE_ABOVE`, which is.
//! - `_NET_WM_STATE_HIDDEN` requests are ignored, as mutter and EWMH ignore
//!   them (D12). A pre-map HIDDEN is read (mutter minimises after placement).
//! - `_NET_WM_STATE_SHADED` is dropped: mutter 50.1 has no shading (D13).
//! - A TOGGLE of ABOVE tests demands-attention, as mutter's does (D8,
//!   settled native).
//! - A pre-map maximise on one axis only is not carried out at map: mutter
//!   maximises that axis alone, xdg-shell maximises both, so the window
//!   opens normal-sized rather than larger than asked (one-axis maximise is
//!   the window extension's, winstate audit W9c).

use std::time::{Duration, Instant};

/// The `_NET_WM_WINDOW_TYPE`s mutter knows (`MetaWindowType`, meta/window.h).
/// The bridge reads the first one it knows from the property, as EWMH asks
/// ("the Window Manager should use the first type it understands"), then
/// applies mutter's recalculation from modality and a transient parent
/// (`meta_window_x11_recalc_window_type`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Type {
    #[default]
    Normal,
    Desktop,
    Dock,
    Dialog,
    ModalDialog,
    Toolbar,
    Menu,
    Utility,
    Splashscreen,
}

/// mutter's X type recalculation (`meta_window_x11_recalc_window_type`,
/// x11/window-x11.c): a modal window is a MODAL_DIALOG, and a window with a
/// transient parent that declares no type is a DIALOG. `declared` is `None`
/// when `_NET_WM_WINDOW_TYPE` names no type mutter knows.
pub fn recalc_type(declared: Option<Type>, modal: bool, transient_for: bool) -> Type {
    if modal {
        Type::ModalDialog
    } else if declared.is_none() && transient_for {
        Type::Dialog
    } else {
        declared.unwrap_or(Type::Normal)
    }
}

/// The type the extension's `SetInitialState` `type` key asks for: UTILITY,
/// TOOLBAR and SPLASHSCREEN (1, 2, 3); 0 for NORMAL and everything else. A
/// dialog is not sent: xdg_wm_dialog_v1 already makes a modal dialog modal on
/// the desktop (the extension still accepts 4 DIALOG for other callers).
pub fn initial_type(kind: Type) -> u32 {
    match kind {
        Type::Utility => 1,
        Type::Toolbar => 2,
        Type::Splashscreen => 3,
        _ => 0,
    }
}

/// The effective skip-taskbar and skip-pager of a window, as mutter keeps
/// them (`core/window.c:5838-5878`): the client's hint, plus the skips its
/// type forces. DESKTOP, DOCK, TOOLBAR, MENU, UTILITY and SPLASHSCREEN never
/// appear in a taskbar or pager; a DIALOG (including a MODAL_DIALOG) skips the
/// taskbar when it has a transient parent. The override types (dropdown
/// menus, tooltips and the like) skip both in mutter, but a window of one is
/// override-redirect and the bridge shows it as a popup, not a toplevel.
pub fn skip_hints(
    kind: Type,
    transient_for: bool,
    hint_taskbar: bool,
    hint_pager: bool,
) -> (bool, bool) {
    let always = matches!(
        kind,
        Type::Desktop
            | Type::Dock
            | Type::Toolbar
            | Type::Menu
            | Type::Utility
            | Type::Splashscreen
    );
    let dialog = matches!(kind, Type::Dialog | Type::ModalDialog) && transient_for;
    (hint_taskbar || always || dialog, hint_pager || always)
}

/// Whether showing the desktop hides a managed X window of type `kind` on
/// GNOME's own Xwayland, whose transient ancestors (parent first) have the
/// types `ancestors` (E9b). mutter leaves a desktop component shown
/// (`is_desktop_or_dock_foreach`, core/window.c: a DESKTOP, a DOCK, or a
/// window hidden from the window list, which nothing does for an X window),
/// and it asks the window itself only when it has no transient parent:
/// `meta_window_showing_on_its_workspace` and `maybe_leave_show_desktop_mode`
/// ask the window, then `meta_window_foreach_ancestor` overwrites that answer
/// with the ancestors' walk (stopping at the first component). So a dialog
/// of a dock stays, and a dock with a transient parent that is no dock hides.
pub fn show_desktop_hides(kind: Type, ancestors: &[Type]) -> bool {
    let component = |k: &Type| matches!(k, Type::Desktop | Type::Dock);
    if ancestors.is_empty() {
        !component(&kind)
    } else {
        !ancestors.iter().any(component)
    }
}

/// What a window may be asked to do: mutter's `recalc_features` for an X
/// window (`core/window.c`, applied by `set_allowed_actions_hint`,
/// `x11/window-x11.c`). The window manager's own buttons and the client
/// requests those actions guard both come from these flags, so a window that
/// may not be maximised has no maximise button and its `_NET_WM_STATE`
/// maximise request is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Features {
    pub close: bool,
    pub minimize: bool,
    pub maximize: bool,
    pub move_: bool,
    pub resize: bool,
    pub fullscreen: bool,
}

impl Default for Features {
    /// mutter starts every function allowed (`meta_window_recalc_features`).
    fn default() -> Features {
        Features {
            close: true,
            minimize: true,
            maximize: true,
            move_: true,
            resize: true,
            fullscreen: true,
        }
    }
}

const MWM_HINTS_FUNCTIONS: u32 = 1 << 0;
const MWM_FUNC_ALL: u32 = 1 << 0;
#[cfg(test)]
const MWM_FUNC_RESIZE: u32 = 1 << 1;
const MWM_FUNC_MOVE: u32 = 1 << 2;
const MWM_FUNC_MINIMIZE: u32 = 1 << 3;
const MWM_FUNC_MAXIMIZE: u32 = 1 << 4;
const MWM_FUNC_CLOSE: u32 = 1 << 5;

/// mutter's `meta_window_recalc_features` for an X window, transcribed from
/// `core/window.c` and `x11/window-x11.c` (mutter 50.1): every function
/// starts allowed, then `_MOTIF_WM_HINTS`, `WM_NORMAL_HINTS` (a fixed size or
/// a minimum larger than the work area), the window type and skip-taskbar
/// take functions away. `min` and `max` are `WM_NORMAL_HINTS`' minimum and
/// maximum size (0: none), `work_area` the desktop's work area in X pixels
/// (0: unknown), `kind` mutter's recalculated type and `skip_taskbar` the
/// effective skip (`skip_hints`). A fullscreen window loses move, resize and
/// maximise (measured); leaving fullscreen gives them back.
pub fn features(
    motif: &[u32],
    min: (i32, i32),
    max: (i32, i32),
    work_area: (i32, i32),
    kind: Type,
    skip_taskbar: bool,
    fullscreen: bool,
) -> Features {
    let mut f = Features::default();
    // _MOTIF_WM_HINTS: with MWM_FUNC_ALL the listed bits remove functions,
    // otherwise only the listed bits are allowed. Measured on GNOME 50.1's
    // own Xwayland: the hint controls close, minimise, maximise and move;
    // the resize bit changes nothing, and fullscreen stays.
    let flags = motif.first().copied().unwrap_or(0);
    if flags & MWM_HINTS_FUNCTIONS != 0 && motif.len() >= 2 {
        let funcs = motif[1];
        let all = funcs & MWM_FUNC_ALL != 0;
        let may = |bit: u32| {
            if all {
                funcs & bit == 0
            } else {
                funcs & bit != 0
            }
        };
        f.close &= may(MWM_FUNC_CLOSE);
        f.minimize &= may(MWM_FUNC_MINIMIZE);
        f.maximize &= may(MWM_FUNC_MAXIMIZE);
        f.move_ &= may(MWM_FUNC_MOVE);
    }
    // a fixed size cannot be resized (measured: only when both axes are
    // fixed, and it also loses maximise and fullscreen; one fixed axis
    // changes nothing)
    let fixed = |lo: i32, hi: i32| lo > 0 && hi > 0 && lo == hi;
    if fixed(min.0, max.0) && fixed(min.1, max.1) {
        f.resize = false;
        f.maximize = false;
        f.fullscreen = false;
    }
    // a minimum larger than the work area cannot be fitted maximised
    if (work_area.0 > 0 && min.0 > work_area.0) || (work_area.1 > 0 && min.1 > work_area.1) {
        f.maximize = false;
    }
    // mutter's type rules (window.c:recalc_features), as measured on GNOME
    // 50.1's own Xwayland: DESKTOP, DOCK, TOOLBAR and SPLASH (no frame:
    // `meta_window_get_frame_type` is META_FRAME_TYPE_LAST) take every
    // function; UTILITY, DIALOG, MODAL_DIALOG and MENU keep close, move and
    // resize
    match kind {
        Type::Desktop | Type::Dock | Type::Toolbar | Type::Splashscreen => {
            f.close = false;
            f.minimize = false;
            f.maximize = false;
            f.move_ = false;
            f.resize = false;
            f.fullscreen = false;
        }
        Type::Dialog | Type::ModalDialog | Type::Utility | Type::Menu => {
            f.minimize = false;
            f.maximize = false;
            f.fullscreen = false;
        }
        Type::Normal => {}
    }
    // a fullscreen window may only leave fullscreen: measured, it keeps
    // fullscreen, minimise and close but loses move, resize and maximise
    if fullscreen {
        f.move_ = false;
        f.resize = false;
        f.maximize = false;
    }
    // a skip-taskbar window cannot be minimised: it would be lost
    if skip_taskbar {
        f.minimize = false;
    }
    f
}

/// The `_NET_WM_ALLOWED_ACTIONS` atoms for `f`, in the order mutter writes
/// them (`set_allowed_actions_hint`, x11/window-x11.c, measured on GNOME
/// 50.1's own Xwayland): move, resize, fullscreen, minimise, maximise on both
/// axes, change-desktop, close, above and below. STICK and SHADE are never wanted. The bridge cannot carry out
/// BELOW without the extension's `below` feature, nor CHANGE_DESKTOP without
/// `workspace`, so those two atoms are left out when it lacks them.
pub fn allowed_actions(
    f: Features,
    ext_has_below: bool,
    ext_has_workspace: bool,
) -> Vec<&'static str> {
    let mut v = Vec::new();
    if f.move_ {
        v.push("_NET_WM_ACTION_MOVE");
    }
    if f.resize {
        v.push("_NET_WM_ACTION_RESIZE");
    }
    if f.fullscreen {
        v.push("_NET_WM_ACTION_FULLSCREEN");
    }
    if f.minimize {
        v.push("_NET_WM_ACTION_MINIMIZE");
    }
    if f.maximize {
        v.push("_NET_WM_ACTION_MAXIMIZE_HORZ");
        v.push("_NET_WM_ACTION_MAXIMIZE_VERT");
    }
    if ext_has_workspace {
        v.push("_NET_WM_ACTION_CHANGE_DESKTOP");
    }
    if f.close {
        v.push("_NET_WM_ACTION_CLOSE");
    }
    v.push("_NET_WM_ACTION_ABOVE");
    if ext_has_below {
        v.push("_NET_WM_ACTION_BELOW");
    }
    v
}

/// The atoms of `_NET_WM_STATE` the window manager knows (mutter's
/// `atomnames.h` has these twelve, and neither `_STAYS_ON_TOP` nor
/// `_SHADED`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StateAtoms {
    pub modal: u32,
    pub skip_pager: u32,
    pub skip_taskbar: u32,
    pub max_horz: u32,
    pub max_vert: u32,
    pub fullscreen: u32,
    pub hidden: u32,
    pub above: u32,
    pub below: u32,
    pub attention: u32,
    pub sticky: u32,
    pub focused: u32,
}

/// The window manager's state of a window, field by field as mutter keeps it
/// for an X window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinState {
    /// The client asks to be modal (`priv->wm_state_modal`).
    pub modal: bool,
    /// The client asks to stay out of pagers and taskbars
    /// (`priv->wm_state_skip_pager`, `_skip_taskbar`).
    pub skip_pager: bool,
    pub skip_taskbar: bool,
    /// Maximised on each axis, and fullscreen (the compositor's state).
    pub max_horz: bool,
    pub max_vert: bool,
    pub fullscreen: bool,
    /// Not showing on its workspace (minimised). In [`initial`]: the client
    /// asks to start minimised (mutter's `minimize_after_placement`).
    pub hidden: bool,
    /// Keep-above and keep-below (`wm_state_above`, `wm_state_below`): the
    /// client's request, or the user's Always on Top on the desktop.
    pub above: bool,
    pub below: bool,
    /// Demands attention (`wm_state_demands_attention`): asked by the
    /// client, or set by the window manager for a refused activation; ends
    /// when the window gets the keyboard.
    pub attention: bool,
    /// On all workspaces by request (`on_all_workspaces_requested`).
    pub sticky: bool,
    /// Appears focused (`meta_window_appears_focused`): the compositor's
    /// xdg_toplevel `activated` state, which mutter sets from the same
    /// predicate for a Wayland window.
    pub focused: bool,
}

/// `_NET_WM_STATE` for `s`, in the order mutter writes it
/// (`meta_window_x11_set_net_wm_state`, x11/window-x11.c:2264-2333).
pub fn net_wm_state(s: &WinState, a: &StateAtoms) -> Vec<u32> {
    [
        (s.modal, a.modal),
        (s.skip_pager, a.skip_pager),
        (s.skip_taskbar, a.skip_taskbar),
        (s.max_horz, a.max_horz),
        (s.max_vert, a.max_vert),
        (s.fullscreen, a.fullscreen),
        (s.hidden, a.hidden),
        (s.above, a.above),
        (s.below, a.below),
        (s.attention, a.attention),
        (s.sticky, a.sticky),
        (s.focused, a.focused),
    ]
    .into_iter()
    .filter_map(|(on, atom)| on.then_some(atom))
    .collect()
}

/// The `_NET_WM_STATE_` names of what [`net_wm_state`] writes for `s`, in
/// the same order (for the log).
pub fn names(s: &WinState) -> Vec<&'static str> {
    const NAMES: [&str; 12] = [
        "MODAL",
        "SKIP_PAGER",
        "SKIP_TASKBAR",
        "MAXIMIZED_HORZ",
        "MAXIMIZED_VERT",
        "FULLSCREEN",
        "HIDDEN",
        "ABOVE",
        "BELOW",
        "DEMANDS_ATTENTION",
        "STICKY",
        "FOCUSED",
    ];
    let index = StateAtoms {
        modal: 0,
        skip_pager: 1,
        skip_taskbar: 2,
        max_horz: 3,
        max_vert: 4,
        fullscreen: 5,
        hidden: 6,
        above: 7,
        below: 8,
        attention: 9,
        sticky: 10,
        focused: 11,
    };
    net_wm_state(s, &index)
        .into_iter()
        .map(|i| NAMES[i as usize])
        .collect()
}

/// A client's pre-map `_NET_WM_STATE`, read once when the window is mapped,
/// as mutter reads it at manage time (`reload_net_wm_state` with `initial`,
/// x11/window-props.c:787-856): every atom it knows sets its flag, HIDDEN
/// asks to start minimised, and anything else (STAYS_ON_TOP, SHADED,
/// FOCUSED, unknown atoms) is dropped. The bridge then applies what it
/// carries out at map and publishes its own state in place of the property.
pub fn initial(atoms: &[u32], a: &StateAtoms) -> WinState {
    let mut s = WinState::default();
    for &atom in atoms {
        match atom {
            x if x == a.max_horz => s.max_horz = true,
            x if x == a.max_vert => s.max_vert = true,
            x if x == a.hidden => s.hidden = true,
            x if x == a.modal => s.modal = true,
            x if x == a.skip_taskbar => s.skip_taskbar = true,
            x if x == a.skip_pager => s.skip_pager = true,
            x if x == a.fullscreen => s.fullscreen = true,
            x if x == a.above => s.above = true,
            x if x == a.below => s.below = true,
            x if x == a.attention => s.attention = true,
            x if x == a.sticky => s.sticky = true,
            _ => {}
        }
    }
    s
}

/// What the bridge asks the compositor for at map, from the client's pre-map
/// state ([`initial`]): mutter applies a pre-map maximise and fullscreen at
/// manage time (window-props.c:819-855) and minimises a pre-map HIDDEN window
/// after placement (`minimize_after_placement`, constraints.c:660-666).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtMap {
    /// `xdg_toplevel.set_maximized` before the first commit: both axes were
    /// asked (xdg-shell maximises both; one axis is not carried out at map).
    pub maximize: bool,
    /// `xdg_toplevel.set_fullscreen` before the first commit.
    pub fullscreen: bool,
    /// `xdg_toplevel.set_minimized` once the first frame is up (as
    /// `WM_HINTS` IconicState is).
    pub minimize: bool,
}

/// What to ask the compositor for at map (see [`AtMap`]). xdg-shell allows
/// `set_maximized` and `set_fullscreen` before the initial commit, so the
/// first configure already carries the state and the window never shows a
/// normal-sized frame; a minimise needs a mapped window, so it waits for the
/// first frame.
pub fn at_map(pre_map: &WinState) -> AtMap {
    AtMap {
        maximize: pre_map.max_horz && pre_map.max_vert,
        fullscreen: pre_map.fullscreen,
        minimize: pre_map.hidden,
    }
}

/// The window manager's state when the window is mapped, from the client's
/// pre-map state ([`initial`]). What the client declared stands: modal,
/// keep-above, attention, and the requests nothing carries out yet. A
/// pre-map maximise (both axes) and fullscreen are asked of the compositor
/// before the first commit ([`at_map`]) and taken as accepted, as mutter has
/// them at manage and as a fullscreen request after map is ([`request`]'s
/// callers set it at once): the client never reads its own maximise back as
/// undone, and SDL 2, which maps a fullscreen window with the atom, changes
/// the X mode, and only then asks, has the atom the bridge's mode emulation
/// looks for. The compositor's configures then answer them
/// ([`configured`]). A maximise on one axis is not carried out, and a
/// minimise is the compositor's to report: the window opens normal-sized on
/// that axis, shown, and unfocused until the desktop focuses it.
pub fn mapped(pre_map: WinState) -> WinState {
    let max = at_map(&pre_map).maximize;
    WinState {
        max_horz: max,
        max_vert: max,
        hidden: false,
        focused: false,
        ..pre_map
    }
}

/// The window manager's state ([`mapped`]) and ICCCM `WM_STATE` at map, with
/// the window extension's `hidden` feature. A window that asked for HIDDEN
/// before map is minimised after placement, as mutter manages it Iconic from
/// the start (window-props.c:826-827): it is Iconic and `_NET_WM_STATE_HIDDEN`
/// from the map on, before the desktop's first report. Without the feature
/// the bridge cannot learn a restore, so the window stays Normal (today's
/// behaviour, as if it had not asked).
pub fn managed(pre_map: WinState, hidden: bool) -> (WinState, Icccm) {
    let mut s = mapped(pre_map);
    let hidden = hidden && pre_map.hidden;
    s.hidden = hidden;
    (s, if hidden { Icccm::Iconic } else { Icccm::Normal })
}

/// A state asked of the compositor before the window's first commit
/// ([`at_map`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    Maximize,
    Fullscreen,
}

/// The compositor's answers still to come to what was asked at map
/// ([`at_map`]). xdg-shell answers each state request with a configure of
/// its own ("the compositor will respond by emitting a configure event"),
/// in the order of the requests: mutter 50.1 answers `set_maximized` and
/// `set_fullscreen` before the first commit with two configures, maximised
/// at the work area's size, then maximised and fullscreen at the monitor's.
/// So an asked state is an accepted request until a configure carries it,
/// or until its own configure does not ([`configured`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Answers {
    /// The requests whose own configure has not come yet, oldest first (the
    /// bridge asks `set_maximized` before `set_fullscreen`), each with
    /// whether its answer still decides the state: false once the client
    /// asked for that state itself ([`Answers::superseded`]).
    due: [Option<(Asked, bool)>; 2],
}

impl Answers {
    /// The answers to come for what was asked at map, in the order it is
    /// asked.
    pub fn new(asks: AtMap) -> Answers {
        let mut due = [None, None];
        let asked = [
            (asks.maximize, Asked::Maximize),
            (asks.fullscreen, Asked::Fullscreen),
        ];
        for (slot, a) in due
            .iter_mut()
            .zip(asked.into_iter().filter(|(on, _)| *on).map(|(_, a)| a))
        {
            *slot = Some((a, true));
        }
        Answers { due }
    }

    /// The client asked for fullscreen or a maximise itself (`asks`, from
    /// [`request`]) while what was asked at map is still to be answered:
    /// that state is the client's request's from now on, not the at-map
    /// answer's. Its at-map configure still comes and is still counted, so
    /// the configures after it are matched to their own requests.
    pub fn superseded(&mut self, asks: &Asks) {
        for (a, decides) in self.due.iter_mut().flatten() {
            match a {
                Asked::Maximize if asks.maximize.is_some() => *decides = false,
                Asked::Fullscreen if asks.fullscreen.is_some() => *decides = false,
                _ => {}
            }
        }
    }

    fn has(&self, entry: (Asked, bool)) -> bool {
        self.due.contains(&Some(entry))
    }

    fn remove(&mut self, a: Asked) {
        if let Some(i) = self.due.iter().position(|d| d.is_some_and(|(x, _)| x == a)) {
            self.due[i] = None;
            self.due[i..].rotate_left(1);
        }
    }
}

/// One xdg_toplevel configure, as [`configured`] takes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Configure {
    /// The compositor's state changed with it (maximised, fullscreen or
    /// tiled, against its configure before).
    pub changed: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    /// The compositor sent it before it read a fullscreen request of the
    /// client's, which the window manager took at once: it says the
    /// fullscreen state from before that request. The bridge knows it by a
    /// `wl_display.sync` sent right before each such request (requests are
    /// handled and events delivered in order), not by guessing which
    /// configure answers what.
    pub before_request: bool,
}

/// Takes the compositor's maximised and fullscreen state from one
/// xdg_toplevel configure (`c`) into `s`, and returns what asked at map it
/// did not carry out (for the log). xdg-shell maximises both axes.
/// - A state asked at map ([`Answers`]) stays the accepted request until
///   a configure carries it (carried out), or until its own configure (the
///   oldest request's still due) does not (not carried out: it leaves the
///   property).
/// - The rest follows the compositor when its state changed: a request
///   after map is accepted at once (fullscreen, as mutter's handler sets it
///   at once), and a configure sent before the compositor read it does not
///   undo it ([`Configure::before_request`]), whatever else that configure
///   changes (a maximise answered meanwhile: the window stays fullscreen in
///   the property, as on mutter, where it never leaves it).
/// - A state the client asked for itself while its at-map answer was due
///   ([`Answers::superseded`]): a maximise is the compositor's from its
///   at-map configure on (the maximise accepted at map is answered, and a
///   maximise request waits for the compositor); a fullscreen request took
///   effect at once, and the configures up to its at-map one predate it, so
///   they do not undo it.
pub fn configured(s: &mut WinState, answers: &mut Answers, c: Configure) -> AtMap {
    let Configure {
        changed,
        maximized,
        fullscreen,
        before_request,
    } = c;
    let mut refused = AtMap::default();
    let decides_max = answers.has((Asked::Maximize, true));
    let decides_full = answers.has((Asked::Fullscreen, true));
    let full_held = answers.has((Asked::Fullscreen, false));
    // the request this configure answers
    let front = answers.due[0];
    // carried out, whichever request this configure answers
    if decides_max && maximized {
        (s.max_horz, s.max_vert) = (true, true);
        answers.remove(Asked::Maximize);
    }
    if decides_full && fullscreen {
        s.fullscreen = true;
        answers.remove(Asked::Fullscreen);
    }
    if let Some((a, decides)) = front
        && answers.due[0] == front
    {
        answers.remove(a);
        match (a, decides) {
            // its own configure did not carry it out
            (Asked::Maximize, true) => {
                (s.max_horz, s.max_vert) = (false, false);
                refused.maximize = true;
            }
            (Asked::Fullscreen, true) => {
                s.fullscreen = false;
                refused.fullscreen = true;
            }
            (Asked::Maximize, false) => (s.max_horz, s.max_vert) = (maximized, maximized),
            (Asked::Fullscreen, false) => {}
        }
    }
    if changed {
        if !decides_max {
            (s.max_horz, s.max_vert) = (maximized, maximized);
        }
        if !decides_full && !full_held && !before_request {
            s.fullscreen = fullscreen;
        }
    }
    refused
}

/// ICCCM's window states (4.1.3.1, `WM_STATE`'s first field) that the
/// bridge writes: Withdrawn (0), Normal (1) and, with the window extension's
/// `hidden` feature, Iconic (3) while the desktop has the window minimised or
/// on another workspace (winstate audit W7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icccm {
    Withdrawn,
    Normal,
    Iconic,
}

/// `_NET_WM_WINDOW_OPACITY` as the 8-bit opacity mutter applies, from the
/// CARDINAL the client wrote (`None`: the property is absent): mutter's
/// `(guint8)(v * 255.0 / 0xffffffff)` at manage and on every change, for
/// override-redirect windows too, and 255 (opaque) when the property is not
/// there (window-props.c).
pub fn opacity_u8(value: Option<u32>) -> u8 {
    value.map_or(255, |v| (f64::from(v) * 255.0 / f64::from(u32::MAX)) as u8)
}

/// ICCCM `WM_STATE` for `state`, as mutter writes it
/// (`set_wm_state_on_xwindow`, x11/window-x11.c:3662-3680): the state, then
/// the icon window, None (mutter has no icon windows). Type `WM_STATE`,
/// format 32. The window manager writes Normal when it manages a window
/// (core/window.c:1447), Iconic while the window is not showing on the
/// active workspace, and Withdrawn when the client withdraws it
/// (window-x11.c:621, after deleting the state it keeps).
pub fn wm_state(state: Icccm) -> [u32; 2] {
    let v = match state {
        Icccm::Withdrawn => 0,
        Icccm::Normal => 1,
        Icccm::Iconic => 3,
    };
    [v, 0]
}

/// What a `_NET_WM_STATE` client message asks for that the compositor
/// carries out (xdg_toplevel requests), besides the state the window
/// manager sets itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Asks {
    /// Fullscreen on or off.
    pub fullscreen: Option<bool>,
    /// Maximise or restore.
    pub maximize: Option<Maximize>,
    /// The window is to demand attention: mutter calls
    /// `meta_window_set_demands_attention`, which decides afresh at each
    /// request (it sets the flag only for a window that is covered), so the
    /// desktop is told again even when the state already has it.
    pub attention: bool,
    /// The on-all-workspaces request: on or off, as mutter's STICKY handler
    /// makes it (TOGGLE tests the current request).
    pub sticky: Option<bool>,
}

/// A maximise request: on or off, on the axes it names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Maximize {
    pub on: bool,
    pub horz: bool,
    pub vert: bool,
}

/// EWMH's `_NET_WM_STATE` actions (mutter's core/display-private.h:57-59);
/// `_NET_WM_STATE_REMOVE` is 0, and mutter removes for any action but these.
pub const ADD: u32 = 1;
pub const TOGGLE: u32 = 2;

/// A client's `_NET_WM_STATE` message after map (`action`, then the one or
/// two atoms it names), applied to `s` as mutter's client-message handler
/// does (x11/window-x11.c:3271-3430), in its order. Each "make" is
/// `action == ADD || (action == TOGGLE && !current)`, so an unknown action
/// removes. A request for an atom mutter does not handle changes nothing:
/// HIDDEN (no branch: EWMH leaves minimising to `WM_CHANGE_STATE`), FOCUSED
/// (the window manager's own), STAYS_ON_TOP and SHADED (not mutter's atoms).
///
/// Fullscreen and maximise are the compositor's to carry out, so they come
/// back as [`Asks`]; `s` then follows the compositor's configure. The rest
/// is set in `s` at once. The fullscreen and maximise functions mutter
/// checks first (`has_fullscreen_func`, `has_maximize_func`) are not
/// applied here: every request is forwarded.
pub fn request(s: &mut WinState, action: u32, first: u32, second: u32, a: &StateAtoms) -> Asks {
    let names = |atom: u32| atom != 0 && (first == atom || second == atom);
    let make = |current: bool| action == ADD || (action == TOGGLE && !current);
    let mut asks = Asks::default();
    if names(a.fullscreen) {
        asks.fullscreen = Some(make(s.fullscreen));
    }
    if names(a.max_horz) || names(a.max_vert) {
        // the toggle tests the horizontal axis (window-x11.c:3328-3331)
        asks.maximize = Some(Maximize {
            on: make(s.max_horz),
            horz: names(a.max_horz),
            vert: names(a.max_vert),
        });
    }
    if names(a.modal) {
        s.modal = make(s.modal);
    }
    if names(a.skip_pager) {
        s.skip_pager = make(s.skip_pager);
    }
    if names(a.skip_taskbar) {
        s.skip_taskbar = make(s.skip_taskbar);
    }
    if names(a.above) {
        // mutter's toggle tests demands-attention, not above
        // (window-x11.c:3391-3392): a toggle makes a window above unless it
        // demands attention. mutter tests its own flag, which it sets only
        // for a covered window; `s.attention` is what was asked (the desktop
        // reports no attention yet), so for a window in full view that
        // asked for attention the toggle removes keep-above where mutter's
        // adds it
        s.above = make(s.attention);
    }
    if names(a.below) {
        s.below = make(s.below);
    }
    if names(a.attention) {
        s.attention = make(s.attention);
        asks.attention = s.attention;
    }
    if names(a.sticky) {
        s.sticky = make(s.sticky);
        asks.sticky = Some(s.sticky);
    }
    asks
}

/// Which flags the desktop carries out for a window now. A flag outside it
/// is kept in [`WinState`] (the client's request stands) but not published:
/// a window manager without that feature does not set it. A task that
/// carries out another flag adds it here, together with its
/// `_NET_SUPPORTED` row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Carried {
    /// Keep-above was told to the desktop (the extension's `SetAbove`).
    pub above: bool,
    /// Keep-below was told to the desktop (the extension's `SetBelow`).
    pub below: bool,
    /// Demands-attention was told to the desktop (`SetDemandsAttention`).
    /// This is the request, not the desktop's decision: mutter sets the flag
    /// only for a window that is covered, minimised or on another workspace,
    /// and the desktop does not report it yet, so for a window in full view
    /// the property says DEMANDS_ATTENTION where mutter's would not.
    pub attention: bool,
    /// Skip-taskbar was told to the desktop (`SetSkipTaskbar`, or the initial
    /// state). Its value is the bridge's computation of mutter's rules, which
    /// include what the window type forces: the desktop's is the same.
    pub skip_taskbar: bool,
    /// `_NET_WM_STATE_HIDDEN` follows the desktop's report (the window
    /// extension's `hidden` feature): the window is minimised, on another
    /// workspace, or the desktop is showing it hidden.
    pub hidden: bool,
    /// `_NET_WM_STATE_STICKY` follows on_all_workspaces_requested (the
    /// window extension's `sticky` feature).
    pub sticky: bool,
}

impl WinState {
    /// The state as published, for what the desktop carries out (`c`):
    /// modal, maximised, fullscreen and focused always (xdg-shell and
    /// xdg_dialog_v1 carry them, or the compositor reports them; a modal
    /// asked for after map stays the client's declaration, as in mutter,
    /// although only a window modal at map is shown as a modal dialog);
    /// keep-above, keep-below, attention (see [`Carried::attention`]),
    /// skip-taskbar, hidden and sticky as told; skip-pager not yet (the
    /// shell reads no skip-pager).
    pub fn published(&self, c: Carried) -> WinState {
        WinState {
            skip_pager: false,
            skip_taskbar: self.skip_taskbar && c.skip_taskbar,
            hidden: self.hidden && c.hidden,
            below: self.below && c.below,
            sticky: self.sticky && c.sticky,
            above: self.above && c.above,
            attention: self.attention && c.attention,
            ..*self
        }
    }
}

/// The state a shown toplevel's `_NET_WM_STATE` says (`publish_state`):
/// [`WinState::published`] for what the desktop carries out (`c`), with E2's
/// effective skips: the hints plus what the window type forces
/// (`skip_taskbar`, once the desktop was told it) and skip-pager, which is
/// native-equivalent because GNOME Shell reads only skip-taskbar.
pub fn published_with_skips(
    wm: &WinState,
    c: Carried,
    skip_taskbar: bool,
    skip_pager: bool,
) -> WinState {
    WinState {
        skip_taskbar: skip_taskbar && c.skip_taskbar,
        skip_pager,
        ..wm.published(c)
    }
}

/// The property as the bridge last wrote it on one window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Property {
    last: Option<Vec<u32>>,
    /// Every value written, in order (the tests read the property's whole
    /// timeline: a value written and replaced within one turn is a write
    /// the client saw).
    #[cfg(test)]
    pub written: Vec<Vec<u32>>,
}

impl Property {
    /// What to write for the state's atoms `v`, if anything: always the
    /// first time, even with no atom, because that write replaces the
    /// client's pre-map value (mutter writes the property at manage time,
    /// core/window.c:1447-1448); then only when it changes. A client's own
    /// write in between is not a change: the window manager's state is.
    pub fn write(&mut self, v: Vec<u32>) -> Option<Vec<u32>> {
        if self.last.as_ref() == Some(&v) {
            return None;
        }
        self.last = Some(v.clone());
        #[cfg(test)]
        self.written.push(v.clone());
        Some(v)
    }
}

/// What mutter does with `WM_NORMAL_HINTS` at manage: `meta_window_set_normal_hints`
/// (core/window.c) settles the client's hints, and the initial load
/// recalculates the window's features only when `hints_have_changed`
/// (x11/window-props.c) finds them different from the defaults the window was
/// constructed with (`meta_window_set_normal_hints (window, NULL)`: no
/// position or size flags, minimum 1x1, no maximum, increments 1, base size
/// 0x0, aspect 1/MAXINT to MAXINT/1, gravity NorthWest). `v` is the property
/// as 32-bit values (ICCCM's 18); a value shorter than the old 15 is no hint
/// (mutter ignores it), and the base size and the gravity count only from 18
/// on. The sizes are the client's (mutter divides them by the monitor scale
/// for an Xwayland that scales its clients: not modelled, scale 1 is exact).
pub fn normal_hints_recalc(v: &[u32]) -> bool {
    const US_POSITION: u32 = 1 << 0;
    const US_SIZE: u32 = 1 << 1;
    const P_POSITION: u32 = 1 << 2;
    const P_SIZE: u32 = 1 << 3;
    const P_MIN: u32 = 1 << 4;
    const P_MAX: u32 = 1 << 5;
    const P_INC: u32 = 1 << 6;
    const P_ASPECT: u32 = 1 << 7;
    const P_BASE: u32 = 1 << 8;
    const P_GRAVITY: u32 = 1 << 9;
    if v.len() < 15 {
        return false;
    }
    let mut flags =
        v[0] & (US_POSITION | US_SIZE | P_POSITION | P_SIZE | P_MIN | P_MAX | P_INC | P_ASPECT);
    if v.len() >= 18 {
        flags |= v[0] & (P_BASE | P_GRAVITY);
    }
    // (an int in mutter: a CARD32 above INT_MAX wraps)
    let at = |n: usize| i64::from(v.get(n).copied().unwrap_or(0) as i32);
    let max = i64::from(i32::MAX);
    // base, then minimum (which defaults to the base), maximum, increments,
    // aspect and gravity, each as `meta_window_set_normal_hints` fills in
    let (basew, baseh) = if flags & P_BASE != 0 {
        (at(15), at(16))
    } else if flags & P_MIN != 0 {
        (at(5), at(6))
    } else {
        (0, 0)
    };
    let (mut minw, mut minh) = if flags & P_MIN != 0 {
        (at(5), at(6))
    } else {
        (basew, baseh)
    };
    let (mut maxw, mut maxh) = if flags & P_MAX != 0 {
        (at(7), at(8))
    } else {
        (max, max)
    };
    let (mut winc, mut hinc) = if flags & P_INC != 0 {
        (at(9), at(10))
    } else {
        (1, 1)
    };
    let mut aspect = if flags & P_ASPECT != 0 {
        [at(11), at(12), at(13), at(14)]
    } else {
        [1, max, max, 1]
    };
    let gravity = if flags & P_GRAVITY != 0 { at(17) } else { 1 };
    // the sanity checks
    for n in [
        &mut minw, &mut minh, &mut maxw, &mut maxh, &mut winc, &mut hinc,
    ] {
        *n = (*n).max(1);
    }
    aspect[1] = aspect[1].max(1);
    aspect[3] = aspect[3].max(1);
    // minimum and maximum agree with the base and the increment (an int again)
    let int = |n: i64| i64::from(n as i32);
    if (minw - basew) % winc != 0 {
        minw = int(basew + ((minw - basew) / winc + 1) * winc);
    }
    if maxw != max && (maxw - basew) % winc != 0 {
        maxw = int(basew + ((maxw - basew) / winc) * winc);
    }
    if (minh - baseh) % hinc != 0 {
        minh = int(baseh + ((minh - baseh) / hinc + 1) * hinc);
    }
    if maxh != max && (maxh - baseh) % hinc != 0 {
        maxh = int(baseh + ((maxh - baseh) / hinc) * hinc);
    }
    // the minimum wins over the maximum
    maxw = maxw.max(minw);
    maxh = maxh.max(minh);
    // an aspect range that is empty or that the sizes cannot reach is dropped
    let minr = aspect[0] as f64 / aspect[1] as f64;
    let maxr = aspect[2] as f64 / aspect[3] as f64;
    if minr > maxr {
        aspect = [1, max, max, 1];
    } else {
        if minh > 0 && minr > maxw as f64 / minh as f64 {
            aspect[0] = 1;
            aspect[1] = max;
        }
        if maxr < minw as f64 / maxh as f64 {
            aspect[2] = max;
            aspect[3] = 1;
        }
    }
    // `hints_have_changed` against the defaults: a position or size flag the
    // construction did not have, or any settled value that is not the default
    // (basew and baseh come last: the minimum took the base)
    flags & (US_POSITION | US_SIZE | P_POSITION | P_SIZE) != 0
        || (minw, minh) != (1, 1)
        || (maxw, maxh) != (max, max)
        || (winc, hinc) != (1, 1)
        || aspect != [1, max, max, 1]
        || (basew, baseh) != (0, 0)
        || gravity != 1
}

/// Whether mutter's `meta_window_recalc_features` runs while it constructs an
/// X window, which is when it writes `_NET_WM_ALLOWED_ACTIONS` whatever the
/// features are (core/window.c: `window->constructing`). The initial load of
/// the window's properties (`meta_window_load_initial_properties`) runs it for
/// `WM_NORMAL_HINTS` that differ from the defaults ([`normal_hints_recalc`]),
/// for a `_NET_WM_STATE` and a `_MOTIF_WM_HINTS` that are present (their
/// reloads recalculate unconditionally), and for a window type other than
/// NORMAL (the construction starts with NORMAL, and a type that changes
/// recalculates). A window none of these touch is written no hint until one
/// of its functions changes.
pub fn construction_recalc(
    normal_hints: &[u32],
    motif_present: bool,
    net_wm_state_present: bool,
    kind: Type,
) -> bool {
    normal_hints_recalc(normal_hints)
        || motif_present
        || net_wm_state_present
        || kind != Type::Normal
}

/// The window features mutter compares between two runs of
/// `meta_window_recalc_features` to decide whether to write
/// `_NET_WM_ALLOWED_ACTIONS` again: close, minimise, move, resize and
/// always-sticky (core/window.c). A change of maximise or fullscreen alone
/// writes nothing, so the hint can name an action the window has lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Recalc {
    close: bool,
    minimize: bool,
    move_: bool,
    resize: bool,
    sticky: bool,
}

impl Recalc {
    /// What a window holds before its first recalculation: every function
    /// (`meta_window_constructed`), not sticky.
    const START: Recalc = Recalc {
        close: true,
        minimize: true,
        move_: true,
        resize: true,
        sticky: false,
    };

    fn of(f: Features, kind: Type) -> Recalc {
        Recalc {
            close: f.close,
            minimize: f.minimize,
            move_: f.move_,
            resize: f.resize,
            // DESKTOP and DOCK windows are always sticky
            sticky: matches!(kind, Type::Desktop | Type::Dock),
        }
    }
}

/// `_NET_WM_ALLOWED_ACTIONS` on one window: when mutter writes it and what it
/// holds. mutter writes it at the end of a run of `recalc_features`, while
/// the window is constructed and afterwards only when close, minimise, move,
/// resize or always-sticky differs from the previous run
/// (core/window.c:6057-6067): a window with every action and no property that
/// recalculates it at manage has no hint at all, and a change of maximise or
/// fullscreen alone leaves the hint as it was.
#[derive(Clone, Debug, Default)]
pub struct AllowedHint {
    /// The list as last written (what the property holds).
    list: Property,
    /// The window's features at mutter's last run.
    last: Option<Recalc>,
    /// Whether the window is still being constructed: its first run writes.
    constructing: bool,
    /// The features of the run that wrote the hint last: the hint names these
    /// actions until mutter writes it again. `None`: never written.
    written: Option<Features>,
}

impl AllowedHint {
    /// A window being constructed; `constructing` is
    /// [`construction_recalc`].
    pub fn new(constructing: bool) -> AllowedHint {
        AllowedHint {
            constructing,
            ..AllowedHint::default()
        }
    }

    /// A run of mutter's `recalc_features` on the window, now with features
    /// `f` and type `kind`: records it, and whether mutter writes the hint
    /// with `f`'s actions.
    pub fn recalc(&mut self, f: Features, kind: Type) -> bool {
        let now = Recalc::of(f, kind);
        let write =
            std::mem::take(&mut self.constructing) || now != self.last.unwrap_or(Recalc::START);
        self.last = Some(now);
        if write {
            self.written = Some(f);
        }
        write
    }

    /// The features the hint names, `None` while mutter has written none.
    pub fn features(&self) -> Option<Features> {
        self.written
    }

    /// The list `v` as the property takes it: what to write, if anything
    /// (nothing when the property already holds it).
    pub fn write(&mut self, v: Vec<u32>) -> Option<Vec<u32>> {
        self.list.write(v)
    }
}

/// How long a maximise axis the bridge asked the desktop for stays the
/// window manager's against the desktop's reports that do not carry it
/// ([`AskedAxes`]).
pub const AXES_ASKED_FOR: Duration = Duration::from_millis(500);

/// E10 (the window extension's `maximize-axes`): the maximise axes the
/// bridge asked the desktop for, `SetMaximized` after map or
/// `SetInitialState`'s `maximize_axes` before it, that no report of the
/// desktop has carried yet. mutter's `_NET_WM_STATE` handler sets the axes
/// in its own state when it handles the request (`maximize_internal`,
/// window.c:2830-2882), so the window manager's state has them from the
/// request on (what the next TOGGLE tests; the property says them with their
/// size: `reverse/told.rs`); from then on the desktop's reports (the `Changed` bits
/// MAX_HORZ and MAX_VERT, mutter's own state) say the axes. A report the
/// extension flushed before it handled the request (in flight when the
/// client asked: it reads the window's state at its idle flush) still has
/// the old axes, and must not undo the request: an asked axis stays as
/// asked until a report carries it. Bounded: an axis no report carried
/// within [`AXES_ASKED_FOR`] of the request (of the first frame for one
/// asked before map, whose first report comes with its first show) is the
/// last report's again, so a refusal still lands. A request that did not
/// reach the desktop (`SetMaximized` overtook the window's tag and was
/// answered NoSuchWindow, winstate audit C2) is held, with no bound, until
/// it is told again ([`AskedAxes::wait`], [`AskedAxes::retold`]). It also
/// counts the `SetMaximized` calls whose answer has not come
/// ([`AskedAxes::told`], [`AskedAxes::answered`]) and numbers the Wayland
/// roundtrips sent after one ([`AskedAxes::fence`]): the extension carries a
/// call out before it answers it, and mutter sends the configures for it then
/// (meta-window-wayland.c:209), so a roundtrip sent once no call is left is
/// behind every configure the calls made ([`AskedAxes::fenced`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AskedAxes {
    /// The asked value of each axis not carried yet: horizontal, vertical.
    asked: [Option<bool>; 2],
    /// Where the bound runs from; `None` while a request before map waits
    /// for the window's first frame.
    since: Option<Instant>,
    /// The axes of the desktop's last report (horizontal, vertical).
    reported: Option<[bool; 2]>,
    /// A request did not reach the desktop: the asked axes wait, unbounded,
    /// to be told again.
    held: bool,
    /// They were told again once (a second NoSuchWindow is not retold).
    retold: bool,
    /// `SetMaximized` calls told whose answer (success or failure) has not
    /// come yet.
    calls: u32,
    /// The number of the last roundtrip sent once no call was left.
    fence: u32,
}

impl AskedAxes {
    /// The bridge asked for these axes (`None`: that axis is not named) at
    /// `since` (`None`: before map, the bound starts at the first frame).
    pub fn ask(&mut self, horz: Option<bool>, vert: Option<bool>, since: Option<Instant>) {
        // (a request held for retelling stays held: this one goes after it)
        if !self.pending() {
            self.held = false;
        }
        for (slot, v) in self.asked.iter_mut().zip([horz, vert]) {
            if v.is_some() {
                *slot = v;
            }
        }
        self.since = since;
    }

    /// The axes of the desktop's last report (horizontal, vertical).
    pub fn reported(&self) -> Option<(bool, bool)> {
        self.reported.map(|[h, v]| (h, v))
    }

    /// Whether an asked axis waits for a report that carries it.
    pub fn pending(&self) -> bool {
        self.asked.iter().any(Option::is_some)
    }

    /// The request did not reach the desktop (NoSuchWindow): the asked
    /// axes stay as asked, with no bound, until [`AskedAxes::retold`].
    pub fn wait(&mut self) {
        self.held = true;
    }

    /// Whether asked axes wait to be told again ([`AskedAxes::wait`]).
    pub fn held(&self) -> bool {
        self.held && self.pending()
    }

    /// Whether they were told again already.
    pub fn was_retold(&self) -> bool {
        self.retold
    }

    /// They are told again at `now`: the asked value of each axis
    /// (horizontal, vertical; `None`: not asked), and the bound runs from
    /// here.
    pub fn retold(&mut self, now: Instant) -> [Option<bool>; 2] {
        self.held = false;
        self.retold = true;
        self.since = Some(now);
        self.asked
    }

    /// The window's first frame went out: the bound of a request before map
    /// starts.
    pub fn shown(&mut self, now: Instant) {
        if self.pending() && self.since.is_none() {
            self.since = Some(now);
        }
    }

    /// When the asked axes are given up (for the main loop's poll timeout).
    pub fn deadline(&self) -> Option<Instant> {
        if self.pending() && !self.held {
            Some(self.since? + AXES_ASKED_FOR)
        } else {
            None
        }
    }

    fn over(&self, now: Instant) -> bool {
        !self.held
            && self
                .since
                .is_some_and(|t| now.saturating_duration_since(t) >= AXES_ASKED_FOR)
    }

    /// The desktop's report of the axes (`reported`: horizontal, vertical)
    /// at `now`: the axes the window manager has from it. An asked axis the
    /// report carries is done; one it does not carry stays as asked, until
    /// the bound passes.
    pub fn report(&mut self, reported: [bool; 2], now: Instant) -> [bool; 2] {
        self.reported = Some(reported);
        if self.over(now) {
            self.asked = [None, None];
        }
        let mut out = reported;
        for (asked, (out, r)) in self.asked.iter_mut().zip(out.iter_mut().zip(reported)) {
            match *asked {
                Some(a) if a == r => *asked = None,
                Some(a) => *out = a,
                None => {}
            }
        }
        if !self.pending() {
            self.held = false;
        }
        out
    }

    /// The bound passed at `now` with an asked axis still not carried: it is
    /// given up, and the axes are the desktop's last report's (`None`:
    /// nothing changes, no report came yet or the bound has not passed).
    pub fn expire(&mut self, now: Instant) -> Option<[bool; 2]> {
        if !self.pending() || !self.over(now) {
            return None;
        }
        self.asked = [None, None];
        self.reported
    }

    /// The request failed (the extension answered with an error): the
    /// asked axes are given up, and the axes are the last report's.
    pub fn failed(&mut self) -> Option<[bool; 2]> {
        let was = self.pending();
        self.asked = [None, None];
        self.held = false;
        was.then_some(self.reported).flatten()
    }

    /// A `SetMaximized` call for the window went to the extension.
    pub fn told(&mut self) {
        self.calls += 1;
    }

    /// The answer to one came (or it failed): whether none is left now.
    pub fn answered(&mut self) -> bool {
        self.calls = self.calls.saturating_sub(1);
        self.calls == 0
    }

    /// Whether a `SetMaximized` call is still unanswered.
    pub fn unanswered(&self) -> bool {
        self.calls > 0
    }

    /// A Wayland roundtrip is sent after the answers: its number.
    pub fn fence(&mut self) -> u32 {
        self.fence = self.fence.wrapping_add(1);
        self.fence
    }

    /// Whether roundtrip `n` is the last one sent and no call was told
    /// since: every configure of every call came before its `done` (a later
    /// call's configures can come after an earlier roundtrip's `done`, also
    /// when its answer was read first).
    pub fn fenced(&self, n: u32) -> bool {
        n == self.fence && self.calls == 0
    }

    /// `axes` (horizontal, vertical) with the asked axes as asked: what a
    /// configure leaves them at while a request waits for its report.
    pub fn keep_asked(&self, axes: [bool; 2]) -> [bool; 2] {
        let mut out = axes;
        for (o, a) in out.iter_mut().zip(self.asked) {
            if let Some(a) = a {
                *o = a;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asked_axes_wait_for_a_report_that_carries_them() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut a = AskedAxes::default();
        // ADD VERT on a normal window
        a.ask(None, Some(true), Some(at(0)));
        assert!(a.pending());
        assert_eq!(a.deadline(), Some(at(500)));
        // a report the extension flushed before it handled the request
        assert_eq!(
            a.report([false, false], at(2)),
            [false, true],
            "stale: kept"
        );
        assert!(a.pending());
        // the report that carries it: done
        assert_eq!(a.report([false, true], at(4)), [false, true]);
        assert!(!a.pending());
        // later reports are the desktop's (the user unmaximised it)
        assert_eq!(a.report([false, false], at(9)), [false, false]);
        // REMOVE HORZ of two: only the named axis is held
        a.ask(Some(false), None, Some(at(10)));
        assert_eq!(a.report([true, true], at(11)), [false, true]);
        assert_eq!(a.report([false, true], at(12)), [false, true]);
        assert!(!a.pending());
    }

    #[test]
    fn an_asked_axis_no_report_carries_is_given_up_at_the_bound() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut a = AskedAxes::default();
        assert_eq!(a.report([false, false], at(0)), [false, false]);
        a.ask(Some(true), None, Some(at(10)));
        assert_eq!(a.expire(at(509)), None, "before the bound");
        // a refusal: no report carries it; at the bound the last report's axes
        assert_eq!(a.expire(at(510)), Some([false, false]));
        assert!(!a.pending());
        assert_eq!(a.expire(at(600)), None, "once");
        // a report after the bound is taken as it is
        a.ask(Some(true), None, Some(at(700)));
        assert_eq!(a.report([false, false], at(1200)), [false, false]);
        assert!(!a.pending());
    }

    #[test]
    fn axes_asked_before_map_wait_for_the_first_frame_before_their_bound() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut a = AskedAxes::default();
        a.ask(None, Some(true), None);
        assert_eq!(a.deadline(), None, "no bound before the first frame");
        assert_eq!(a.expire(at(5000)), None);
        // a configure meanwhile keeps the asked axis
        assert_eq!(a.keep_asked([false, false]), [false, true]);
        a.shown(at(5000));
        assert_eq!(a.deadline(), Some(at(5500)));
        assert_eq!(a.report([false, true], at(5010)), [false, true]);
        assert!(!a.pending());
        assert_eq!(a.keep_asked([false, false]), [false, false], "nothing held");
        // a failed request gives the asked axes up for the last report's
        a.ask(Some(true), None, Some(at(6000)));
        assert_eq!(a.failed(), Some([false, true]));
        assert!(!a.pending());
        assert_eq!(a.failed(), None, "nothing was asked");
    }

    #[test]
    fn asked_axes_that_did_not_reach_the_desktop_wait_unbounded_to_be_told_again() {
        // E10, verifier F2: a SetMaximized answered NoSuchWindow (it overtook
        // the window's tag) keeps its axes, with no bound, until it is told
        // again; the bound then runs from the retelling
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut a = AskedAxes::default();
        a.ask(None, Some(true), Some(at(0)));
        a.wait();
        assert!(a.held());
        assert_eq!(a.deadline(), None, "no bound while held");
        assert_eq!(a.expire(at(5000)), None, "not given up");
        // a report taken before it is told again does not undo it
        assert_eq!(a.report([false, false], at(5000)), [false, true]);
        assert!(a.held());
        assert!(!a.was_retold());
        assert_eq!(a.retold(at(6000)), [None, Some(true)]);
        assert!(!a.held());
        assert!(a.was_retold());
        assert_eq!(a.deadline(), Some(at(6500)));
        assert_eq!(a.report([false, true], at(6010)), [false, true]);
        assert!(!a.pending());
        // a later request is bounded again
        a.ask(Some(true), None, Some(at(7000)));
        assert_eq!(a.deadline(), Some(at(7500)));
    }

    #[test]
    fn a_fence_holds_only_once_every_call_is_answered_and_only_the_last_one() {
        // E10: the first frame of a window asked to maximise before it waits
        // for the extension's answers and one roundtrip after them; an
        // earlier roundtrip, or one sent while a call is out, is not the
        // fence (a call told after it has its configures after its done)
        let mut a = AskedAxes::default();
        a.told();
        a.told();
        assert!(!a.answered(), "one call left");
        assert!(a.answered(), "none left");
        let first = a.fence();
        assert!(a.fenced(first));
        // another call goes out and is answered before the first roundtrip's
        // done is read: only the new roundtrip is the fence
        a.told();
        assert!(!a.fenced(first), "a call is out");
        assert!(a.answered());
        let second = a.fence();
        assert!(!a.fenced(first), "not the last roundtrip");
        assert!(a.fenced(second));
        // an answer with no call out (a reply after a reset) does not wrap
        assert!(a.answered());
        assert!(a.fenced(second));
    }

    /// Distinct atoms, numbered as mutter writes them (1 = MODAL .. 12 =
    /// FOCUSED); 13 and 14 stand for STAYS_ON_TOP and SHADED.
    const A: StateAtoms = StateAtoms {
        modal: 1,
        skip_pager: 2,
        skip_taskbar: 3,
        max_horz: 4,
        max_vert: 5,
        fullscreen: 6,
        hidden: 7,
        above: 8,
        below: 9,
        attention: 10,
        sticky: 11,
        focused: 12,
    };
    const STAYS_ON_TOP: u32 = 13;
    const SHADED: u32 = 14;
    /// `_NET_WM_STATE_REMOVE`
    const REMOVE: u32 = 0;

    /// Bit i of `bits` sets the i-th flag in mutter's order.
    fn state(bits: u16) -> WinState {
        let b = |i: u16| bits & (1 << i) != 0;
        WinState {
            modal: b(0),
            skip_pager: b(1),
            skip_taskbar: b(2),
            max_horz: b(3),
            max_vert: b(4),
            fullscreen: b(5),
            hidden: b(6),
            above: b(7),
            below: b(8),
            attention: b(9),
            sticky: b(10),
            focused: b(11),
        }
    }

    #[test]
    fn net_wm_state_is_written_in_mutters_order() {
        // meta_window_x11_set_net_wm_state, x11/window-x11.c (mutter 50.1):
        // MODAL :2273, SKIP_PAGER :2278, SKIP_TASKBAR :2283,
        // MAXIMIZED_HORZ :2288, MAXIMIZED_VERT :2293, FULLSCREEN :2298,
        // HIDDEN :2303, ABOVE :2308, BELOW :2313, DEMANDS_ATTENTION :2318,
        // STICKY :2323, FOCUSED :2328 -- one atom per set flag, in this
        // order, for every one of the 4096 combinations
        let order = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        for bits in 0u16..(1 << 12) {
            let want: Vec<u32> = (0..12)
                .filter(|i| bits & (1 << i) != 0)
                .map(|i| order[i])
                .collect();
            assert_eq!(net_wm_state(&state(bits), &A), want, "{bits:#b}");
        }
        assert!(net_wm_state(&WinState::default(), &A).is_empty());
    }

    #[test]
    fn the_logged_names_are_the_written_atoms() {
        assert!(names(&WinState::default()).is_empty());
        assert_eq!(
            names(&state(0xfff)),
            [
                "MODAL",
                "SKIP_PAGER",
                "SKIP_TASKBAR",
                "MAXIMIZED_HORZ",
                "MAXIMIZED_VERT",
                "FULLSCREEN",
                "HIDDEN",
                "ABOVE",
                "BELOW",
                "DEMANDS_ATTENTION",
                "STICKY",
                "FOCUSED"
            ]
        );
        assert_eq!(
            names(&state(0b1000_0011_1000)),
            ["MAXIMIZED_HORZ", "MAXIMIZED_VERT", "FULLSCREEN", "FOCUSED"]
        );
    }

    #[test]
    fn the_pre_map_property_is_read_as_mutter_reads_it_at_manage() {
        // reload_net_wm_state, x11/window-props.c (mutter 50.1), initial:
        // MAXIMIZED_HORZ :822, MAXIMIZED_VERT :824, HIDDEN :826
        // (minimize_after_placement), MODAL :828, SKIP_TASKBAR :830,
        // SKIP_PAGER :832, FULLSCREEN :834, ABOVE :839, BELOW :841,
        // DEMANDS_ATTENTION :843, STICKY :845; anything else is dropped
        let one = |atom: u32| initial(&[atom], &A);
        assert_eq!(
            one(4),
            WinState {
                max_horz: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(5),
            WinState {
                max_vert: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(7),
            WinState {
                hidden: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(1),
            WinState {
                modal: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(3),
            WinState {
                skip_taskbar: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(2),
            WinState {
                skip_pager: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(6),
            WinState {
                fullscreen: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(8),
            WinState {
                above: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(9),
            WinState {
                below: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(10),
            WinState {
                attention: true,
                ..Default::default()
            }
        );
        assert_eq!(
            one(11),
            WinState {
                sticky: true,
                ..Default::default()
            }
        );
        // FOCUSED is the window manager's (mutter reads no FOCUSED),
        // STAYS_ON_TOP and SHADED are not mutter's atoms (atomnames.h),
        // 0 and unknown atoms mean nothing
        for atom in [12, STAYS_ON_TOP, SHADED, 0, 999] {
            assert_eq!(one(atom), WinState::default(), "atom {atom}");
        }
        // Qt's keep-above writes both: ABOVE is what counts
        assert_eq!(
            initial(&[STAYS_ON_TOP, 8], &A),
            WinState {
                above: true,
                ..Default::default()
            }
        );
        // GTK 3's gtk_window_maximize() before show, with a repeat
        assert_eq!(
            initial(&[5, 4, 5], &A),
            WinState {
                max_horz: true,
                max_vert: true,
                ..Default::default()
            }
        );
        assert_eq!(initial(&[], &A), WinState::default());
    }

    #[test]
    fn client_messages_after_map_are_applied_as_mutters_handler() {
        // the x11/window-x11.c client-message handler (mutter 50.1)
        let no = |s: WinState, action, first, second| {
            let mut t = s;
            let asks = request(&mut t, action, first, second, &A);
            (t, asks)
        };
        let base = WinState::default();
        // MODAL :3355-3360, SKIP_PAGER :3366-3371, SKIP_TASKBAR :3377-3382,
        // BELOW :3398-3403, DEMANDS_ATTENTION :3409-3413, STICKY :3419-3423:
        // add, remove and toggle on the flag itself (the SKIP_* toggles test
        // mutter's effective window->skip_*, which also has the skips its
        // window type forces; the bridge keeps the request alone while it
        // publishes neither)
        type Field = fn(&mut WinState) -> &mut bool;
        let fields: [(u32, Field); 6] = [
            (1, |s| &mut s.modal),
            (2, |s| &mut s.skip_pager),
            (3, |s| &mut s.skip_taskbar),
            (9, |s| &mut s.below),
            (10, |s| &mut s.attention),
            (11, |s| &mut s.sticky),
        ];
        for (atom, field) in fields {
            for start in [false, true] {
                let mut s = base;
                *field(&mut s) = start;
                for (action, want) in [(ADD, true), (REMOVE, false), (TOGGLE, !start), (7, false)] {
                    let (mut t, asks) = no(s, action, atom, 0);
                    assert_eq!(
                        *field(&mut t),
                        want,
                        "atom {atom} from {start} action {action}"
                    );
                    // DEMANDS_ATTENTION: mutter's meta_window_set_demands_attention
                    // for every "make" (it decides afresh: told again)
                    let attention = atom == 10 && want;
                    let sticky = (atom == 11).then_some(want);
                    assert_eq!(
                        asks,
                        Asks {
                            attention,
                            sticky,
                            ..Asks::default()
                        },
                        "atom {atom} from {start} action {action}"
                    );
                    // nothing else changed
                    *field(&mut t) = start;
                    assert_eq!(t, s, "atom {atom} action {action}");
                }
            }
        }
        // ABOVE :3388-3395: a toggle tests demands-attention, not above
        for (above, attention, want) in [
            (false, false, true),
            (true, false, true),
            (false, true, false),
            (true, true, false),
        ] {
            let s = WinState {
                above,
                attention,
                ..base
            };
            assert_eq!(
                no(s, TOGGLE, 8, 0).0.above,
                want,
                "above {above} attention {attention}"
            );
            assert!(no(s, ADD, 8, 0).0.above);
            assert!(!no(s, REMOVE, 8, 0).0.above);
        }
        // the atom may be the second one; ABOVE reads attention before the
        // same message's DEMANDS_ATTENTION part applies (:3388 before :3409)
        let (t, asks) = no(base, TOGGLE, 10, 8);
        assert!(t.above && t.attention && asks.attention);
        // asked again while the state has it: asked again
        let att = WinState {
            attention: true,
            ..base
        };
        assert!(no(att, ADD, 10, 0).1.attention);
        assert!(!no(att, TOGGLE, 10, 0).1.attention, "a toggle removes it");
        // FULLSCREEN :3306-3318: the compositor's; the toggle tests it
        assert_eq!(no(base, ADD, 6, 0).1.fullscreen, Some(true));
        assert_eq!(no(base, TOGGLE, 0, 6).1.fullscreen, Some(true));
        let fs = WinState {
            fullscreen: true,
            ..base
        };
        assert_eq!(no(fs, TOGGLE, 6, 0).1.fullscreen, Some(false));
        assert_eq!(
            no(fs, REMOVE, 6, 0),
            (
                fs,
                Asks {
                    fullscreen: Some(false),
                    maximize: None,
                    attention: false,
                    sticky: None
                }
            )
        );
        // MAXIMIZED_* :3320-3353: the axes named; a toggle tests the
        // horizontal axis only
        let max = |on, horz, vert| Some(Maximize { on, horz, vert });
        assert_eq!(no(base, ADD, 5, 4).1.maximize, max(true, true, true));
        assert_eq!(no(base, ADD, 5, 0).1.maximize, max(true, false, true));
        let vert = WinState {
            max_vert: true,
            ..base
        };
        assert_eq!(no(vert, TOGGLE, 4, 5).1.maximize, max(true, true, true));
        let horz = WinState {
            max_horz: true,
            ..base
        };
        assert_eq!(no(horz, TOGGLE, 5, 0).1.maximize, max(false, false, true));
        assert_eq!(no(horz, REMOVE, 4, 5).1.maximize, max(false, true, true));
        // HIDDEN has no branch (EWMH: minimising is WM_CHANGE_STATE's);
        // FOCUSED is the window manager's; STAYS_ON_TOP and SHADED are not
        // mutter's atoms; 0 names nothing
        let all = state(0xfff);
        for atom in [7, 12, STAYS_ON_TOP, SHADED, 0] {
            for action in [ADD, REMOVE, TOGGLE] {
                assert_eq!(
                    no(base, action, atom, 0),
                    (base, Asks::default()),
                    "{atom} {action}"
                );
                assert_eq!(
                    no(all, action, atom, 0),
                    (all, Asks::default()),
                    "{atom} {action}"
                );
            }
        }
        // two atoms in one message: both apply
        let (t, _) = no(base, ADD, 3, 2);
        assert!(t.skip_taskbar && t.skip_pager);
    }

    #[test]
    fn the_property_is_replaced_at_map_and_rewritten_only_on_change() {
        let mut p = Property::default();
        // at map: written even when nothing is set, over the client's
        // pre-map atoms
        assert_eq!(p.write(vec![]), Some(vec![]));
        // the same state again (a client's own write of the property in
        // between is no reason): nothing to write
        assert_eq!(p.write(vec![]), None);
        // the state changes: the whole property, in order
        assert_eq!(p.write(vec![8, 12]), Some(vec![8, 12]));
        assert_eq!(p.write(vec![8, 12]), None);
        assert_eq!(p.write(vec![12]), Some(vec![12]));
        assert_eq!(p.write(vec![]), Some(vec![]));
    }

    #[test]
    fn only_what_the_desktop_carries_out_is_published() {
        let all = state(0xfff);
        // nothing told: modal, maximised, fullscreen and focused only
        assert_eq!(
            net_wm_state(&all.published(Carried::default()), &A),
            vec![1, 4, 5, 6, 12]
        );
        assert_eq!(
            net_wm_state(
                &all.published(Carried {
                    above: true,
                    below: false,
                    attention: true,
                    skip_taskbar: false,
                    hidden: false,
                    sticky: false
                }),
                &A
            ),
            vec![1, 4, 5, 6, 8, 10, 12]
        );
        assert_eq!(
            net_wm_state(
                &all.published(Carried {
                    above: true,
                    below: false,
                    attention: false,
                    skip_taskbar: false,
                    hidden: false,
                    sticky: false
                }),
                &A
            ),
            vec![1, 4, 5, 6, 8, 12]
        );
        // skip-taskbar as told: mutter's order puts it after SKIP_PAGER
        assert_eq!(
            net_wm_state(
                &all.published(Carried {
                    above: true,
                    below: false,
                    attention: true,
                    skip_taskbar: true,
                    hidden: false,
                    sticky: false
                }),
                &A
            ),
            vec![1, 3, 4, 5, 6, 8, 10, 12]
        );
        // hidden follows the desktop's report only when the extension has
        // the feature (a HIDDEN request is ignored, D12)
        let hidden = WinState {
            hidden: true,
            ..all
        };
        assert_eq!(
            net_wm_state(
                &hidden.published(Carried {
                    hidden: true,
                    ..Carried::default()
                }),
                &A
            ),
            vec![1, 4, 5, 6, 7, 12]
        );
        assert!(!net_wm_state(&hidden.published(Carried::default()), &A).contains(&7));
        // told but not wished: not published
        let none = WinState::default();
        assert!(
            net_wm_state(
                &none.published(Carried {
                    above: true,
                    below: false,
                    attention: true,
                    skip_taskbar: true,
                    hidden: false,
                    sticky: false
                }),
                &A
            )
            .is_empty()
        );
        // the requests stay in the state, for when they are carried out
        let p = all.published(Carried::default());
        assert!(all.skip_taskbar && all.below && all.sticky && !p.skip_taskbar && !p.below);
    }

    #[test]
    fn keep_below_is_published_only_when_the_desktop_was_told_it() {
        let below = WinState {
            below: true,
            ..WinState::default()
        };
        assert_eq!(
            net_wm_state(
                &below.published(Carried {
                    below: true,
                    ..Carried::default()
                }),
                &A
            ),
            vec![9]
        );
        assert!(net_wm_state(&below.published(Carried::default()), &A).is_empty());
        // both: mutter's order has ABOVE before BELOW (ABOVE wins its layer,
        // the extension's rule)
        let both = WinState {
            above: true,
            ..below
        };
        assert_eq!(
            net_wm_state(
                &both.published(Carried {
                    above: true,
                    below: true,
                    ..Carried::default()
                }),
                &A
            ),
            vec![8, 9]
        );
    }

    #[test]
    fn the_type_is_mutters_x_recalculation() {
        // meta_window_x11_recalc_window_type (x11/window-x11.c, mutter 50.1):
        // modal -> MODAL_DIALOG; no type mutter knows + transient -> DIALOG;
        // anything else as declared
        for declared in [
            Type::Normal,
            Type::Desktop,
            Type::Dock,
            Type::Dialog,
            Type::ModalDialog,
            Type::Toolbar,
            Type::Menu,
            Type::Utility,
            Type::Splashscreen,
        ] {
            assert_eq!(recalc_type(Some(declared), true, false), Type::ModalDialog);
            assert_eq!(recalc_type(Some(declared), true, true), Type::ModalDialog);
            assert_eq!(
                recalc_type(Some(declared), false, true),
                declared,
                "a declared {declared:?} is not turned into a dialog"
            );
            assert_eq!(recalc_type(Some(declared), false, false), declared);
        }
        assert_eq!(recalc_type(None, false, true), Type::Dialog);
        assert_eq!(recalc_type(None, false, false), Type::Normal);
        assert_eq!(recalc_type(None, true, true), Type::ModalDialog);
        assert_eq!(recalc_type(None, true, false), Type::ModalDialog);
    }

    #[test]
    fn sticky_is_published_only_when_the_desktop_carries_the_request() {
        let sticky = WinState {
            sticky: true,
            ..WinState::default()
        };
        assert_eq!(
            net_wm_state(&sticky.published(Carried::default()), &A),
            Vec::<u32>::new(),
            "nothing on the desktop carries it"
        );
        assert_eq!(
            net_wm_state(
                &sticky.published(Carried {
                    sticky: true,
                    ..Carried::default()
                }),
                &A
            ),
            vec![11],
            "the requested sticky is _NET_WM_STATE_STICKY"
        );
    }

    #[test]
    fn only_the_types_the_desktop_is_told_are_sent() {
        // SetInitialState's `type`: UTILITY 1, TOOLBAR 2, SPLASHSCREEN 3
        assert_eq!(initial_type(Type::Utility), 1);
        assert_eq!(initial_type(Type::Toolbar), 2);
        assert_eq!(initial_type(Type::Splashscreen), 3);
        // NORMAL is no key, and dialogs are xdg_wm_dialog's (the extension
        // still accepts 4 DIALOG); the other types are override-redirect or
        // not shown as toplevels
        for kind in [
            Type::Normal,
            Type::Desktop,
            Type::Dock,
            Type::Dialog,
            Type::ModalDialog,
            Type::Menu,
        ] {
            assert_eq!(initial_type(kind), 0, "{kind:?}");
        }
    }

    #[test]
    fn skip_hints_are_the_client_s_plus_what_the_type_forces() {
        // core/window.c:5838-5878 (mutter 50.1): DESKTOP, DOCK, TOOLBAR,
        // MENU, UTILITY and SPLASHSCREEN always skip both; a DIALOG or
        // MODAL_DIALOG skips the taskbar only when it has a transient parent;
        // NORMAL skips only what the client asked.
        const SKIPS_BOTH: &[Type] = &[
            Type::Desktop,
            Type::Dock,
            Type::Toolbar,
            Type::Menu,
            Type::Utility,
            Type::Splashscreen,
        ];
        for kind in [
            Type::Normal,
            Type::Desktop,
            Type::Dock,
            Type::Dialog,
            Type::ModalDialog,
            Type::Toolbar,
            Type::Menu,
            Type::Utility,
            Type::Splashscreen,
        ] {
            let always = SKIPS_BOTH.contains(&kind);
            for transient_for in [false, true] {
                let dialog = matches!(kind, Type::Dialog | Type::ModalDialog) && transient_for;
                for (hint_taskbar, hint_pager) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    assert_eq!(
                        skip_hints(kind, transient_for, hint_taskbar, hint_pager),
                        (hint_taskbar || always || dialog, hint_pager || always),
                        "{kind:?} transient {transient_for} hints {hint_taskbar},{hint_pager}"
                    );
                }
            }
        }
    }

    #[test]
    fn show_desktop_hides_all_but_desktop_components_asked_as_mutter_asks() {
        // E9b, core/window.c (mutter 50.1): is_desktop_or_dock_foreach on the
        // window, then meta_window_foreach_ancestor over its transient
        // parents, which overwrites the window's own answer (it stops at the
        // first component). Skip-taskbar plays no part for an X window.
        const ALL: &[Type] = &[
            Type::Normal,
            Type::Desktop,
            Type::Dock,
            Type::Dialog,
            Type::ModalDialog,
            Type::Toolbar,
            Type::Menu,
            Type::Utility,
            Type::Splashscreen,
        ];
        let component = |k: Type| matches!(k, Type::Desktop | Type::Dock);
        for &kind in ALL {
            // no transient parent: the window's own type
            assert_eq!(show_desktop_hides(kind, &[]), !component(kind), "{kind:?}");
            for &parent in ALL {
                // a parent: its type, not the window's
                assert_eq!(
                    show_desktop_hides(kind, &[parent]),
                    !component(parent),
                    "{kind:?} of a {parent:?}"
                );
                // a component anywhere up the chain keeps it
                for &grand in ALL {
                    assert_eq!(
                        show_desktop_hides(kind, &[parent, grand]),
                        !(component(parent) || component(grand)),
                        "{kind:?} of a {parent:?} of a {grand:?}"
                    );
                }
            }
        }
        // the cases by name: a palette, a splash screen and a skip-taskbar
        // window hide; a panel and its settings dialog stay; a dock that is a
        // transient of a plain window hides with it
        assert!(show_desktop_hides(Type::Utility, &[]));
        assert!(show_desktop_hides(Type::Splashscreen, &[]));
        assert!(show_desktop_hides(Type::Normal, &[]));
        assert!(!show_desktop_hides(Type::Dock, &[]));
        assert!(!show_desktop_hides(Type::Dialog, &[Type::Dock]));
        assert!(show_desktop_hides(Type::Dock, &[Type::Normal]));
    }

    /// The action atoms `features` allows, written out independently of
    /// `allowed_actions`, for the rule table.
    fn expected_actions(f: Features, below: bool, workspace: bool) -> Vec<&'static str> {
        let mut v = Vec::new();
        for (on, names) in [
            (f.move_, &["_NET_WM_ACTION_MOVE"][..]),
            (f.resize, &["_NET_WM_ACTION_RESIZE"][..]),
            (f.fullscreen, &["_NET_WM_ACTION_FULLSCREEN"][..]),
            (f.minimize, &["_NET_WM_ACTION_MINIMIZE"][..]),
            (
                f.maximize,
                &[
                    "_NET_WM_ACTION_MAXIMIZE_HORZ",
                    "_NET_WM_ACTION_MAXIMIZE_VERT",
                ][..],
            ),
        ] {
            if on {
                v.extend_from_slice(names);
            }
        }
        if workspace {
            v.push("_NET_WM_ACTION_CHANGE_DESKTOP");
        }
        if f.close {
            v.push("_NET_WM_ACTION_CLOSE");
        }
        v.push("_NET_WM_ACTION_ABOVE");
        if below {
            v.push("_NET_WM_ACTION_BELOW");
        }
        v
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn features_are_mutters_recalc_features_and_their_actions() {
        // Measured on GNOME 50.1's own Xwayland (2026-10-30): the same client
        // mapped on GNOME's Xwayland (R) and the property xprop reads there.
        // Every row names the inputs, the features it leaves, and the actions
        // of those features. The measurement corrected the round-1 rules:
        // Motif's resize bit changes nothing, one fixed axis changes nothing,
        // a fixed size in both axes also loses fullscreen, TOOLBAR loses every
        // function, MENU loses maximise and fullscreen, and a fullscreen
        // window loses move, resize and maximise. (A SPLASH window loses
        // every function too, measured by v_allowedactions on 2026-11-10 with
        // the real _NET_WM_WINDOW_TYPE_SPLASH: round 2 of S4 measured a
        // SPLASHSCREEN atom mutter does not know, a plain NORMAL window.)
        // CHANGE_DESKTOP also comes before CLOSE in mutter's order.
        let area = (1280, 720);
        let none = (0, 0);
        let all = Features::default();
        let no_max = Features {
            maximize: false,
            ..all
        };
        let no_min_close = Features {
            close: false,
            minimize: false,
            ..all
        };
        let only_move_close = Features {
            close: true,
            minimize: false,
            maximize: false,
            move_: true,
            resize: true,
            fullscreen: true,
        };
        let only_close = Features {
            close: true,
            minimize: false,
            maximize: false,
            move_: false,
            resize: true,
            fullscreen: true,
        };
        let only_resize = Features {
            close: false,
            minimize: false,
            maximize: false,
            move_: false,
            resize: true,
            fullscreen: true,
        };
        let fixed_both = Features {
            maximize: false,
            resize: false,
            fullscreen: false,
            ..all
        };
        let no_functions = Features {
            close: false,
            minimize: false,
            maximize: false,
            move_: false,
            resize: false,
            fullscreen: false,
        };
        let keep_three = Features {
            minimize: false,
            maximize: false,
            fullscreen: false,
            ..all
        };
        let skip = Features {
            minimize: false,
            ..all
        };
        let full = Features {
            move_: false,
            resize: false,
            maximize: false,
            ..all
        };
        let mwm_all = 1 | MWM_FUNC_ALL;
        let mwm_remove_max = mwm_all | MWM_FUNC_MAXIMIZE;
        let mwm_remove_min_close = mwm_all | MWM_FUNC_MINIMIZE | MWM_FUNC_CLOSE;
        let mwm_remove_resize = mwm_all | MWM_FUNC_RESIZE;
        let mwm_only_move_close = MWM_FUNC_MOVE | MWM_FUNC_CLOSE;
        let mwm_only_close = MWM_FUNC_CLOSE;
        let mwm_only_resize = MWM_FUNC_RESIZE;
        let cases: &[(
            &str,
            Vec<u32>,
            (i32, i32),
            (i32, i32),
            (i32, i32),
            Type,
            bool,
            bool,
            Features,
        )] = &[
            (
                "NORMAL, nothing declared",
                vec![],
                none,
                none,
                area,
                Type::Normal,
                false,
                false,
                all,
            ),
            (
                "Motif ALL + remove maximize",
                vec![1, mwm_remove_max],
                none,
                none,
                area,
                Type::Normal,
                false,
                false,
                no_max,
            ),
            (
                "Motif ALL + remove minimize and close",
                vec![1, mwm_remove_min_close],
                none,
                none,
                area,
                Type::Normal,
                false,
                false,
                no_min_close,
            ),
            (
                "Motif only move and close are listed",
                vec![1, mwm_only_move_close],
                none,
                none,
                area,
                Type::Normal,
                false,
                false,
                only_move_close,
            ),
            (
                "Motif only close is listed",
                vec![1, mwm_only_close],
                none,
                none,
                area,
                Type::Normal,
                false,
                false,
                only_close,
            ),
            (
                "Motif only resize is listed: resize and fullscreen stay",
                vec![1, mwm_only_resize],
                none,
                none,
                area,
                Type::Normal,
                false,
                false,
                only_resize,
            ),
            (
                "Motif ALL + remove resize: resize stays",
                vec![1, mwm_remove_resize],
                none,
                none,
                area,
                Type::Normal,
                false,
                false,
                all,
            ),
            (
                "Motif functions absent (decorations only)",
                vec![2, 0, 1],
                none,
                none,
                area,
                Type::Normal,
                false,
                false,
                all,
            ),
            (
                "fixed size in both axes",
                vec![],
                (300, 200),
                (300, 200),
                area,
                Type::Normal,
                false,
                false,
                fixed_both,
            ),
            (
                "fixed width only: nothing is taken away",
                vec![],
                (300, 100),
                (300, 400),
                area,
                Type::Normal,
                false,
                false,
                all,
            ),
            (
                "fixed height only: nothing is taken away",
                vec![],
                (100, 200),
                (400, 200),
                area,
                Type::Normal,
                false,
                false,
                all,
            ),
            (
                "minimum wider than the work area",
                vec![],
                (1400, 100),
                none,
                area,
                Type::Normal,
                false,
                false,
                no_max,
            ),
            (
                "minimum taller than the work area",
                vec![],
                (100, 900),
                none,
                area,
                Type::Normal,
                false,
                false,
                no_max,
            ),
            (
                "minimum exactly the work area: still maximisable",
                vec![],
                (1280, 720),
                none,
                area,
                Type::Normal,
                false,
                false,
                all,
            ),
            (
                "DESKTOP",
                vec![],
                none,
                none,
                area,
                Type::Desktop,
                false,
                false,
                no_functions,
            ),
            (
                "DOCK",
                vec![],
                none,
                none,
                area,
                Type::Dock,
                false,
                false,
                no_functions,
            ),
            (
                "SPLASH takes every function, as TOOLBAR does",
                vec![],
                none,
                none,
                area,
                Type::Splashscreen,
                false,
                false,
                no_functions,
            ),
            (
                "DIALOG",
                vec![],
                none,
                none,
                area,
                Type::Dialog,
                false,
                false,
                keep_three,
            ),
            (
                "MODAL_DIALOG",
                vec![],
                none,
                none,
                area,
                Type::ModalDialog,
                false,
                false,
                keep_three,
            ),
            (
                "UTILITY",
                vec![],
                none,
                none,
                area,
                Type::Utility,
                false,
                false,
                keep_three,
            ),
            (
                "TOOLBAR loses every function",
                vec![],
                none,
                none,
                area,
                Type::Toolbar,
                false,
                false,
                no_functions,
            ),
            (
                "MENU: no minimise, maximise or fullscreen",
                vec![],
                none,
                none,
                area,
                Type::Menu,
                false,
                false,
                keep_three,
            ),
            (
                "skip-taskbar",
                vec![],
                none,
                none,
                area,
                Type::Normal,
                true,
                false,
                skip,
            ),
            (
                "fullscreen: no move, resize or maximise",
                vec![],
                none,
                none,
                area,
                Type::Normal,
                false,
                true,
                full,
            ),
            (
                "fixed size and skip-taskbar together",
                vec![],
                (300, 200),
                (300, 200),
                area,
                Type::Normal,
                true,
                false,
                Features {
                    minimize: false,
                    ..fixed_both
                },
            ),
        ];
        assert!(cases.len() >= 20);
        for (name, motif, min, max, work, kind, skip, fullscreen, want) in cases {
            let got = features(motif, *min, *max, *work, *kind, *skip, *fullscreen);
            assert_eq!(got, *want, "{name}: features");
            assert_eq!(
                allowed_actions(got, true, true),
                expected_actions(*want, true, true),
                "{name}: actions"
            );
            assert_eq!(
                allowed_actions(got, false, false),
                expected_actions(*want, false, false),
                "{name}: actions without the extension features"
            );
        }
    }

    #[test]
    fn the_extension_features_drop_below_and_change_desktop() {
        let all = Features::default();
        let with = allowed_actions(all, true, true);
        assert_eq!(
            with,
            [
                "_NET_WM_ACTION_MOVE",
                "_NET_WM_ACTION_RESIZE",
                "_NET_WM_ACTION_FULLSCREEN",
                "_NET_WM_ACTION_MINIMIZE",
                "_NET_WM_ACTION_MAXIMIZE_HORZ",
                "_NET_WM_ACTION_MAXIMIZE_VERT",
                "_NET_WM_ACTION_CHANGE_DESKTOP",
                "_NET_WM_ACTION_CLOSE",
                "_NET_WM_ACTION_ABOVE",
                "_NET_WM_ACTION_BELOW",
            ]
        );
        // no `below`: BELOW goes; no `workspace`: CHANGE_DESKTOP goes; the
        // other atoms keep their places
        assert_eq!(
            allowed_actions(all, false, true),
            [
                "_NET_WM_ACTION_MOVE",
                "_NET_WM_ACTION_RESIZE",
                "_NET_WM_ACTION_FULLSCREEN",
                "_NET_WM_ACTION_MINIMIZE",
                "_NET_WM_ACTION_MAXIMIZE_HORZ",
                "_NET_WM_ACTION_MAXIMIZE_VERT",
                "_NET_WM_ACTION_CHANGE_DESKTOP",
                "_NET_WM_ACTION_CLOSE",
                "_NET_WM_ACTION_ABOVE",
            ]
        );
        assert_eq!(
            allowed_actions(all, true, false),
            [
                "_NET_WM_ACTION_MOVE",
                "_NET_WM_ACTION_RESIZE",
                "_NET_WM_ACTION_FULLSCREEN",
                "_NET_WM_ACTION_MINIMIZE",
                "_NET_WM_ACTION_MAXIMIZE_HORZ",
                "_NET_WM_ACTION_MAXIMIZE_VERT",
                "_NET_WM_ACTION_CLOSE",
                "_NET_WM_ACTION_ABOVE",
                "_NET_WM_ACTION_BELOW",
            ]
        );
        assert_eq!(
            allowed_actions(all, false, false),
            [
                "_NET_WM_ACTION_MOVE",
                "_NET_WM_ACTION_RESIZE",
                "_NET_WM_ACTION_FULLSCREEN",
                "_NET_WM_ACTION_MINIMIZE",
                "_NET_WM_ACTION_MAXIMIZE_HORZ",
                "_NET_WM_ACTION_MAXIMIZE_VERT",
                "_NET_WM_ACTION_CLOSE",
                "_NET_WM_ACTION_ABOVE",
            ]
        );
        // never STICK or SHADE
        assert!(
            !with
                .iter()
                .any(|a| a.contains("STICK") || a.contains("SHADE"))
        );
    }

    #[test]
    fn a_pre_map_maximise_and_fullscreen_are_asked_before_the_first_commit() {
        // mutter applies them at manage (window-props.c:819-855): the
        // bridge asks the compositor before the window's first commit
        let ask = |atoms: &[u32]| at_map(&initial(atoms, &A));
        // GTK 3's gtk_window_maximize() and Qt's showMaximized() before
        // show write both axes
        assert_eq!(
            ask(&[4, 5]),
            AtMap {
                maximize: true,
                ..AtMap::default()
            }
        );
        // one axis: mutter maximises that axis alone, xdg-shell both; not
        // carried out at map (the window extension's, W9c)
        assert_eq!(ask(&[4]), AtMap::default());
        assert_eq!(ask(&[5]), AtMap::default());
        // SDL 2's fullscreen game
        assert_eq!(
            ask(&[6]),
            AtMap {
                fullscreen: true,
                ..AtMap::default()
            }
        );
        // HIDDEN: minimised after placement (minimize_after_placement)
        assert_eq!(
            ask(&[7]),
            AtMap {
                minimize: true,
                ..AtMap::default()
            }
        );
        // all three: maximised under the fullscreen, as mutter keeps both
        assert_eq!(
            ask(&[5, 6, 7, 4]),
            AtMap {
                maximize: true,
                fullscreen: true,
                minimize: true
            }
        );
        // nothing the compositor carries out: nothing asked
        for atom in [1, 2, 3, 8, 9, 10, 11, 12, STAYS_ON_TOP, SHADED, 0] {
            assert_eq!(ask(&[atom]), AtMap::default(), "atom {atom}");
        }
        assert_eq!(ask(&[]), AtMap::default());
    }

    #[test]
    fn a_maximised_before_show_window_reads_maximised_from_the_map_on() {
        // asked before the first commit and taken as accepted, as mutter's
        // property has it from manage on: the first write keeps both axes,
        // so GTK 3 and Qt never read their own maximise as undone
        let shown = mapped(initial(&[4, 5], &A));
        assert!(shown.max_horz && shown.max_vert);
        let mut p = Property::default();
        assert_eq!(
            p.write(net_wm_state(&shown.published(Carried::default()), &A)),
            Some(vec![4, 5])
        );
        // one axis is not carried out: the window opens normal-sized, and
        // the property says so
        for atoms in [[4], [5]] {
            let shown = mapped(initial(&atoms, &A));
            assert!(!shown.max_horz && !shown.max_vert, "{atoms:?}");
            assert_eq!(
                net_wm_state(&shown.published(Carried::default()), &A),
                Vec::<u32>::new()
            );
        }
    }

    /// `configured` for a window: `seen` is the bridge's record of the
    /// compositor's state (maximised, fullscreen) before each configure,
    /// as reverse keeps it, so `changed` is what reverse passes.
    struct Configures {
        s: WinState,
        answers: Answers,
        seen: (bool, bool),
        /// Fullscreen requests the compositor has not read yet.
        unread: u32,
    }

    impl Configures {
        fn at_map(atoms: &[u32]) -> Configures {
            let pre_map = initial(atoms, &A);
            Configures {
                s: mapped(pre_map),
                answers: Answers::new(at_map(&pre_map)),
                seen: (false, false),
                unread: 0,
            }
        }

        /// One configure (maximised, fullscreen): what it refused.
        fn configure(&mut self, maximized: bool, fullscreen: bool) -> AtMap {
            let changed = self.seen != (maximized, fullscreen);
            self.seen = (maximized, fullscreen);
            configured(
                &mut self.s,
                &mut self.answers,
                Configure {
                    changed,
                    maximized,
                    fullscreen,
                    before_request: self.unread > 0,
                },
            )
        }

        /// The client's own `_NET_WM_STATE` request, as clientmsg applies it
        /// (a fullscreen request is accepted at once), each configure from
        /// here on coming after the compositor read it.
        fn request(&mut self, action: u32, first: u32) {
            let asks = request(&mut self.s, action, first, 0, &A);
            if let Some(on) = asks.fullscreen {
                self.s.fullscreen = on;
            }
            self.answers.superseded(&asks);
        }

        /// The same request, which the compositor has not read yet: the
        /// configures until [`Self::read`] were sent before it
        /// (`Configure::before_request`).
        fn request_unread(&mut self, action: u32, first: u32) {
            self.request(action, first);
            self.unread += 1;
        }

        /// The compositor read the oldest request not read yet (the bridge's
        /// sync before it is done).
        fn read(&mut self) {
            self.unread -= 1;
        }

        fn state(&self) -> (bool, bool, bool) {
            (self.s.max_horz, self.s.max_vert, self.s.fullscreen)
        }
    }

    const NONE: AtMap = AtMap {
        maximize: false,
        fullscreen: false,
        minimize: false,
    };

    #[test]
    fn each_state_asked_at_map_is_answered_by_its_own_configure() {
        // mutter 50.1 answers set_maximized + set_fullscreen before the
        // first commit with (1280x688, maximized), then (1280x720,
        // maximized + fullscreen): the first answers the maximise only, so
        // the fullscreen stays the accepted request (no flap of the
        // property, no "not carried out")
        let mut c = Configures::at_map(&[4, 5, 6]);
        assert_eq!(c.state(), (true, true, true));
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, true));
        assert_ne!(c.answers, Answers::default());
        assert_eq!(c.configure(true, true), NONE);
        assert_eq!(c.state(), (true, true, true));
        assert_eq!(c.answers, Answers::default());
        // later configures follow the compositor: it leaves fullscreen
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, false));

        // a compositor that answers both with one configure
        let mut c = Configures::at_map(&[4, 5, 6]);
        assert_eq!(c.configure(true, true), NONE);
        assert_eq!(c.answers, Answers::default());
        assert_eq!(c.configure(true, true), NONE);
        assert_eq!(c.state(), (true, true, true));

        // one that maximises but does not make it fullscreen: the
        // fullscreen's own configure says so, and it leaves the property
        let mut c = Configures::at_map(&[4, 5, 6]);
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(
            c.configure(true, false),
            AtMap {
                fullscreen: true,
                ..NONE
            }
        );
        assert_eq!(c.state(), (true, true, false));

        // one that makes it fullscreen but does not maximise it: the
        // maximise's own configure (the first) says so
        let mut c = Configures::at_map(&[4, 5, 6]);
        assert_eq!(
            c.configure(false, true),
            AtMap {
                maximize: true,
                ..NONE
            }
        );
        assert_eq!(c.state(), (false, false, true));
        assert_eq!(c.answers, Answers::default());

        // one that carries out neither
        let mut c = Configures::at_map(&[4, 5, 6]);
        assert_eq!(
            c.configure(false, false),
            AtMap {
                maximize: true,
                ..NONE
            }
        );
        assert_eq!(c.state(), (false, false, true));
        assert_eq!(
            c.configure(false, false),
            AtMap {
                fullscreen: true,
                ..NONE
            }
        );
        assert_eq!(c.state(), (false, false, false));
        assert!(net_wm_state(&c.s.published(Carried::default()), &A).is_empty());

        // one state asked: its configure is the first
        let mut c = Configures::at_map(&[4, 5]);
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, false));
        let mut c = Configures::at_map(&[6]);
        assert_eq!(
            c.configure(false, false),
            AtMap {
                fullscreen: true,
                ..NONE
            }
        );
        assert_eq!(c.state(), (false, false, false));

        // nothing asked, and the desktop maximises the window by itself (a
        // window as large as the work area): the property says so
        let mut c = Configures::at_map(&[]);
        assert_eq!(c.answers, Answers::default());
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, false));

        // the rest of the state is the window manager's, never the
        // configure's
        let mut c = Configures::at_map(&[1, 8, 10, 11, 4, 5, 6]);
        let before = c.s;
        c.configure(true, false);
        c.configure(true, true);
        assert_eq!(
            c.s,
            WinState {
                max_horz: true,
                max_vert: true,
                fullscreen: true,
                ..before
            }
        );
    }

    #[test]
    fn a_configure_that_predates_a_fullscreen_request_does_not_undo_it() {
        // no state at map: the client asks for fullscreen right after the
        // map, before the compositor's first configure, which predates the
        // request (accepted at once, as mutter accepts it)
        let mut c = Configures::at_map(&[]);
        c.request(ADD, 6);
        assert!(c.s.fullscreen);
        assert_eq!(c.configure(false, false), NONE);
        assert!(c.s.fullscreen);
        assert_eq!(c.configure(false, true), NONE);
        assert!(c.s.fullscreen);
        // a later configure that changes the compositor's state is taken
        assert_eq!(c.configure(false, false), NONE);
        assert!(!c.s.fullscreen);
    }

    #[test]
    fn a_fullscreen_request_holds_against_every_configure_sent_before_it_was_read() {
        // S3 review 2 S-A: maximised before map (GTK 3's gtk_window_maximize()
        // before show), fullscreen asked right after the map, in the same
        // flush. mutter answers the at-map maximise, (1280x688, maximized),
        // before it reads the request, then the request, (1280x720,
        // maximized + fullscreen). Native: FULLSCREEN never leaves the
        // property once it is in
        let mut c = Configures::at_map(&[4, 5]);
        c.request_unread(ADD, 6);
        assert_eq!(c.state(), (true, true, true));
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(
            c.state(),
            (true, true, true),
            "the maximise's answer predates it"
        );
        c.read();
        assert_eq!(c.configure(true, true), NONE);
        assert_eq!(c.state(), (true, true, true));
        assert_eq!(c.answers, Answers::default());
        // later configures are the compositor's: it leaves fullscreen
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, false));
        // without the mark, that first configure changed the maximised state
        // and took fullscreen away for one write (what S-A measured)
        let mut c = Configures::at_map(&[4, 5]);
        c.request(ADD, 6);
        c.configure(true, false);
        assert_eq!(c.state(), (true, true, false), "the flap the mark prevents");

        // the run-time case (`rtmf`): a normal window asks for a maximise and
        // a fullscreen back to back; the maximise is answered first
        let mut c = Configures::at_map(&[]);
        assert_eq!(c.configure(false, false), NONE);
        c.request(ADD, 4);
        assert_eq!(
            c.state(),
            (false, false, false),
            "a maximise waits for the compositor"
        );
        c.request_unread(ADD, 6);
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, true));
        c.read();
        assert_eq!(c.configure(true, true), NONE);
        assert_eq!(c.state(), (true, true, true));

        // leaving fullscreen: a configure sent before the request was read
        // (a restore the desktop made meanwhile) does not bring FULLSCREEN
        // back
        let mut c = Configures::at_map(&[]);
        c.configure(true, true);
        assert_eq!(c.state(), (true, true, true));
        c.request_unread(0, 6);
        assert_eq!(c.state(), (true, true, false));
        assert_eq!(c.configure(false, true), NONE);
        assert_eq!(c.state(), (false, false, false));
        c.read();
        assert_eq!(c.configure(false, false), NONE);
        assert_eq!(c.state(), (false, false, false));

        // two requests not read yet (in and out again): held until both are
        let mut c = Configures::at_map(&[4, 5]);
        c.request_unread(ADD, 6);
        c.request_unread(0, 6);
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, false));
        c.read();
        c.read();
        // the compositor's own changes after that are taken
        assert_eq!(c.configure(true, true), NONE);
        assert_eq!(c.state(), (true, true, true));
    }

    #[test]
    fn a_clients_own_request_before_the_answer_supersedes_what_was_asked_at_map() {
        // Wine: a window shown maximised (pre-map MAXIMIZED_*) whose app
        // restores its placement right after the map. The bridge sends
        // set_maximized, commit, unset_maximized in one flush; mutter
        // answers (1280x688, maximized), then (0x0, none)
        let mut c = Configures::at_map(&[4, 5]);
        c.request(0, 4);
        // a maximise request waits for the compositor: still the accepted
        // maximise of the map
        assert_eq!(c.state(), (true, true, false));
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, false));
        assert_eq!(c.answers, Answers::default());
        assert_eq!(c.configure(false, false), NONE);
        assert_eq!(c.state(), (false, false, false));
        // a compositor that answers both with one configure: the maximise
        // accepted at map is answered by it (not "not carried out", not
        // left in the property)
        let mut c = Configures::at_map(&[4, 5]);
        c.request(0, 4);
        assert_eq!(c.configure(false, false), NONE);
        assert_eq!(c.state(), (false, false, false));

        // a pre-map fullscreen the client leaves right after the map: the
        // request took effect at once, and the at-map configure, which
        // predates it, does not bring the fullscreen back into the property
        let mut c = Configures::at_map(&[6]);
        c.request(0, 6);
        assert!(!c.s.fullscreen);
        assert_eq!(c.configure(false, true), NONE);
        assert!(!c.s.fullscreen);
        assert_eq!(c.configure(false, false), NONE);
        assert!(!c.s.fullscreen);
        // ... nor when its maximise was asked too: every configure up to
        // the fullscreen's own at-map one predates the request (mutter:
        // maximised, maximised + fullscreen, then the answer to the
        // client's request)
        let mut c = Configures::at_map(&[4, 5, 6]);
        c.request(0, 6);
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, false));
        assert_eq!(c.configure(true, true), NONE);
        assert_eq!(c.state(), (true, true, false));
        assert_eq!(c.answers, Answers::default());
        assert_eq!(c.configure(true, false), NONE);
        assert_eq!(c.state(), (true, true, false));
        // and the compositor's own changes after that are taken
        assert_eq!(c.configure(true, true), NONE);
        assert_eq!(c.state(), (true, true, true));

        // SDL 2: a pre-map fullscreen window asks for fullscreen again
        // after the map: fullscreen throughout
        let mut c = Configures::at_map(&[6]);
        c.request(ADD, 6);
        assert!(c.s.fullscreen);
        assert_eq!(c.configure(false, true), NONE);
        assert!(c.s.fullscreen);
        assert_eq!(c.configure(false, true), NONE);
        assert!(c.s.fullscreen);

        // only the state the client named is its own: the maximise asked
        // at map is still answered by its configure (here: not carried out)
        let mut c = Configures::at_map(&[4, 5, 6]);
        c.request(ADD, 6);
        assert_eq!(
            c.configure(false, true),
            AtMap {
                maximize: true,
                ..NONE
            }
        );
        assert_eq!(c.state(), (false, false, true));

        // a request of another kind supersedes nothing
        let mut c = Configures::at_map(&[4, 5]);
        c.request(ADD, 8);
        assert_eq!(
            c.configure(false, false),
            AtMap {
                maximize: true,
                ..NONE
            }
        );
        // and nothing asked at map: nothing to supersede
        let mut a = Answers::new(NONE);
        a.superseded(&Asks {
            fullscreen: Some(true),
            maximize: Some(Maximize::default()),
            attention: false,
            sticky: None,
        });
        assert_eq!(a, Answers::default());
    }

    #[test]
    fn the_answers_come_in_the_order_the_bridge_asks() {
        // set_maximized, then set_fullscreen (show's order)
        assert_eq!(
            Answers::new(AtMap {
                maximize: true,
                fullscreen: true,
                minimize: true
            })
            .due,
            [
                Some((Asked::Maximize, true)),
                Some((Asked::Fullscreen, true))
            ]
        );
        assert_eq!(
            Answers::new(AtMap {
                fullscreen: true,
                ..NONE
            })
            .due,
            [Some((Asked::Fullscreen, true)), None]
        );
        // a minimise is asked after the first frame: no configure answers it
        assert_eq!(
            Answers::new(AtMap {
                minimize: true,
                ..NONE
            }),
            Answers::default()
        );
    }

    #[test]
    fn the_state_at_map_keeps_what_the_client_declared() {
        // every pre-map atom mutter reads, plus FOCUSED (the client's guess)
        let all = initial(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12], &A);
        let m = mapped(all);
        // declared, kept: modal, skip-*, keep-above/below, attention, sticky
        assert!(m.modal && m.skip_pager && m.skip_taskbar && m.above && m.below);
        assert!(m.attention && m.sticky);
        // asked of the compositor before the first commit, and taken as
        // accepted until the compositor answers: maximised (both axes) and
        // fullscreen (SDL 2's fullscreen games change the X mode before they
        // ask)
        assert!(m.max_horz && m.max_vert && m.fullscreen);
        // the compositor's to report: shown (a pre-map HIDDEN is minimised
        // after the first frame), not focused
        assert!(!m.hidden && !m.focused);
        assert_eq!(mapped(WinState::default()), WinState::default());
    }

    #[test]
    fn a_pre_map_hidden_window_is_iconic_from_the_map() {
        // mutter minimises a window that asked for HIDDEN before map after
        // placement, so it is Iconic with HIDDEN from manage (window-props.c:826-827)
        let (s, icccm) = managed(initial(&[7], &A), true);
        assert!(s.hidden);
        assert_eq!(icccm, Icccm::Iconic);
        assert_eq!(wm_state(icccm), [3, 0]);
        let carried = Carried {
            hidden: true,
            ..Carried::default()
        };
        assert_eq!(net_wm_state(&s.published(carried), &A), vec![7]);
        // without the extension's `hidden` feature: Normal, and no HIDDEN
        let (s, icccm) = managed(initial(&[7], &A), false);
        assert!(!s.hidden);
        assert_eq!(icccm, Icccm::Normal);
        assert_eq!(wm_state(icccm), [1, 0]);
        assert!(net_wm_state(&s.published(carried), &A).is_empty());
        // a window that did not ask: Normal, no HIDDEN
        let (s, icccm) = managed(initial(&[], &A), true);
        assert!(!s.hidden);
        assert_eq!(icccm, Icccm::Normal);
        assert!(net_wm_state(&s.published(carried), &A).is_empty());
    }

    #[test]
    fn opacity_is_converted_as_mutter_converts_it() {
        // window-props.c (mutter 50.1): (guint8)(v * 255.0 / 0xffffffff);
        // absent is opaque
        assert_eq!(opacity_u8(None), 255);
        assert_eq!(opacity_u8(Some(0)), 0);
        assert_eq!(opacity_u8(Some(1)), 0);
        assert_eq!(opacity_u8(Some(0x7fff_ffff)), 127);
        assert_eq!(opacity_u8(Some(0xffff_fffe)), 254);
        assert_eq!(opacity_u8(Some(0xffff_ffff)), 255);
        // half and a byte's tenths are the rounded-down 8-bit values
        assert_eq!(opacity_u8(Some(0x8080_8080)), 128);
        assert_eq!(opacity_u8(Some(0x1999_9999)), 25);
    }

    #[test]
    fn wm_state_is_written_as_mutter_writes_it() {
        // ICCCM 4.1.3.1: WithdrawnState 0, NormalState 1, then the icon
        // window, None (set_wm_state_on_xwindow, x11/window-x11.c:3662-3680)
        assert_eq!(wm_state(Icccm::Normal), [1, 0]);
        assert_eq!(wm_state(Icccm::Iconic), [3, 0]);
        assert_eq!(wm_state(Icccm::Withdrawn), [0, 0]);
    }

    /// WM_NORMAL_HINTS as the 18 values a client writes: flags, position,
    /// size, minimum, maximum, increments, aspect (min x/y, max x/y), base,
    /// gravity.
    fn hints18(
        flags: u32,
        pos_size: [u32; 4],
        min: [u32; 2],
        max: [u32; 2],
        inc: [u32; 2],
        base: [u32; 2],
        gravity: u32,
    ) -> Vec<u32> {
        let mut v = vec![flags];
        v.extend(pos_size);
        v.extend(min);
        v.extend(max);
        v.extend(inc);
        v.extend([0, 0, 0, 0]);
        v.extend(base);
        v.push(gravity);
        v
    }

    #[test]
    fn mutter_recalculates_at_manage_only_for_normal_hints_that_differ_from_its_defaults() {
        // `hints_have_changed` (x11/window-props.c) between the hints a window
        // is constructed with and the client's, as `meta_window_set_normal_hints`
        // settles them; every row's R behaviour is in run_actions.sh's probes
        const P_SIZE: u32 = 1 << 3;
        const P_MIN: u32 = 1 << 4;
        const P_MAX: u32 = 1 << 5;
        const P_INC: u32 = 1 << 6;
        const P_ASPECT: u32 = 1 << 7;
        const P_BASE: u32 = 1 << 8;
        const P_GRAVITY: u32 = 1 << 9;
        let z2 = [0, 0];
        let z4 = [0, 0, 0, 0];
        let h =
            |flags, min, max, inc, base, gravity| hints18(flags, z4, min, max, inc, base, gravity);
        let maxint = 0x7fff_ffff;
        let cases: Vec<(&str, Vec<u32>, bool)> = vec![
            ("no property", vec![], false),
            ("fewer than the 15 old values", vec![P_MIN; 14], false),
            ("no flag", h(0, z2, z2, z2, z2, 0), false),
            // (the base follows a minimum that has none, so the base moves)
            (
                "a minimum of 1x1 alone",
                h(P_MIN, [1, 1], z2, z2, z2, 0),
                true,
            ),
            (
                "a minimum of 1x1 and a base of 0x0",
                h(P_MIN | P_BASE, [1, 1], z2, z2, [0, 0], 0),
                false,
            ),
            (
                "a minimum of 0x0 (settled to 1x1)",
                h(P_MIN, z2, z2, z2, z2, 0),
                false,
            ),
            (
                "a minimum of 200x100",
                h(P_MIN, [200, 100], z2, z2, z2, 0),
                true,
            ),
            (
                "a minimum of 220x0 (the width differs)",
                h(P_MIN, [220, 0], z2, z2, z2, 0),
                true,
            ),
            (
                "a base of 0x0 and NorthWest",
                h(P_BASE | P_GRAVITY, z2, z2, z2, z2, 1),
                false,
            ),
            (
                "a base of 10x10 (and so a minimum)",
                h(P_BASE, z2, z2, z2, [10, 10], 0),
                true,
            ),
            ("StaticGravity", h(P_GRAVITY, z2, z2, z2, z2, 10), true),
            (
                "gravity 0 (ForgetGravity, not NorthWest)",
                h(P_GRAVITY, z2, z2, z2, z2, 0),
                true,
            ),
            ("increments of 1x1", h(P_INC, z2, z2, [1, 1], z2, 0), false),
            (
                "increments of 0x0 (settled to 1x1)",
                h(P_INC, z2, z2, z2, z2, 0),
                false,
            ),
            ("increments of 8x8", h(P_INC, z2, z2, [8, 8], z2, 0), true),
            (
                "a maximum of INT_MAX",
                h(P_MAX, z2, [maxint, maxint], z2, z2, 0),
                false,
            ),
            (
                "a maximum of 800x600",
                h(P_MAX, z2, [800, 600], z2, z2, 0),
                true,
            ),
            (
                "min = max: a fixed size",
                h(P_MIN | P_MAX, [240, 120], [240, 120], z2, z2, 0),
                true,
            ),
            (
                "increments with a minimum",
                h(P_MIN | P_INC, [10, 10], z2, [8, 8], z2, 0),
                true,
            ),
            (
                "PSize alone",
                hints18(P_SIZE, [0, 0, 240, 120], z2, z2, z2, z2, 0),
                true,
            ),
            (
                "USPosition alone",
                hints18(1, [40, 40, 0, 0], z2, z2, z2, z2, 0),
                true,
            ),
            (
                "USSize alone",
                hints18(2, [0, 0, 240, 120], z2, z2, z2, z2, 0),
                true,
            ),
            (
                "PPosition alone",
                hints18(4, [40, 40, 0, 0], z2, z2, z2, z2, 0),
                true,
            ),
        ];
        for (name, v, want) in cases {
            assert_eq!(normal_hints_recalc(&v), want, "{name}: {v:?}");
        }
        // base size and gravity are read only from the 18 values on: the same
        // flags on 15 values change nothing
        let mut short = h(P_BASE | P_GRAVITY, z2, z2, z2, [10, 10], 10);
        short.truncate(15);
        assert!(
            !normal_hints_recalc(&short),
            "base and gravity of a short value"
        );
        // an aspect range
        let mut aspect = h(P_ASPECT, z2, z2, z2, z2, 0);
        aspect[11..15].copy_from_slice(&[4, 3, 4, 3]);
        assert!(normal_hints_recalc(&aspect), "aspect 4/3");
        aspect[11..15].copy_from_slice(&[1, maxint, maxint, 1]);
        assert!(!normal_hints_recalc(&aspect), "mutter's own aspect default");
        aspect[11..15].copy_from_slice(&[2, 1, 1, 1]);
        assert!(
            !normal_hints_recalc(&aspect),
            "a min above the max is dropped"
        );
    }

    #[test]
    fn the_construction_writes_the_hint_for_what_recalculates_the_features() {
        let plain = hints18(0, [0; 4], [0; 2], [0; 2], [0; 2], [0; 2], 0);
        let big_min = hints18(1 << 4, [0; 4], [200, 100], [0; 2], [0; 2], [0; 2], 0);
        for (name, hints, motif, state, kind, want) in [
            ("a plain window", &[][..], false, false, Type::Normal, false),
            (
                "hints that are mutter's defaults",
                &plain[..],
                false,
                false,
                Type::Normal,
                false,
            ),
            (
                "hints that are not",
                &big_min[..],
                false,
                false,
                Type::Normal,
                true,
            ),
            (
                "a Motif property, whatever it says",
                &[][..],
                true,
                false,
                Type::Normal,
                true,
            ),
            (
                "a _NET_WM_STATE, even an empty one",
                &[][..],
                false,
                true,
                Type::Normal,
                true,
            ),
            ("a DIALOG", &[][..], false, false, Type::Dialog, true),
            ("a SPLASH", &[][..], false, false, Type::Splashscreen, true),
            ("a UTILITY", &[][..], false, false, Type::Utility, true),
            ("a DOCK", &[][..], false, false, Type::Dock, true),
        ] {
            assert_eq!(
                construction_recalc(hints, motif, state, kind),
                want,
                "{name}"
            );
        }
    }

    #[test]
    fn the_hint_is_written_when_the_window_is_constructed_and_when_four_functions_change() {
        let all = Features::default();
        let list = |h: &AllowedHint| h.features().map(|f| allowed_actions(f, true, true));
        // (1) nothing recalculates it at manage: no hint, and a change of
        // maximise or fullscreen alone writes none
        let mut plain = AllowedHint::new(false);
        assert!(!plain.recalc(all, Type::Normal), "the first run, no input");
        assert!(!plain.recalc(
            Features {
                maximize: false,
                ..all
            },
            Type::Normal
        ));
        assert!(!plain.recalc(
            Features {
                fullscreen: false,
                ..all
            },
            Type::Normal
        ));
        assert_eq!(plain.features(), None);
        // close, minimise, move or resize changing writes it, with what the
        // run found: maximise too
        let no_close = Features {
            close: false,
            maximize: false,
            ..all
        };
        assert!(plain.recalc(no_close, Type::Normal), "close changed");
        assert_eq!(plain.features(), Some(no_close));
        assert!(
            !plain.recalc(no_close, Type::Normal),
            "nothing changed since"
        );
        assert!(
            plain.recalc(all, Type::Normal),
            "close is back: the full list again"
        );
        assert_eq!(list(&plain), Some(allowed_actions(all, true, true)));
        for (name, f) in [
            (
                "minimise",
                Features {
                    minimize: false,
                    ..all
                },
            ),
            (
                "move",
                Features {
                    move_: false,
                    ..all
                },
            ),
            (
                "resize",
                Features {
                    resize: false,
                    ..all
                },
            ),
        ] {
            let mut w = AllowedHint::new(false);
            assert!(w.recalc(f, Type::Normal), "{name}");
        }
        // sticky is the fifth input: a DOCK or DESKTOP is always sticky
        let mut dock = AllowedHint::new(false);
        assert!(dock.recalc(all, Type::Dock));
        // (2) constructed with a recalculating property: the first run writes
        // even when every action is allowed, and then only changes do
        let mut hinted = AllowedHint::new(true);
        assert!(hinted.recalc(all, Type::Normal), "construction");
        assert_eq!(list(&hinted), Some(allowed_actions(all, true, true)));
        assert!(!hinted.recalc(all, Type::Normal));
        // (3) a hint that was written keeps naming maximise after the window
        // lost it, until close, minimise, move or resize changes
        let no_max = Features {
            maximize: false,
            ..all
        };
        assert!(!hinted.recalc(no_max, Type::Normal), "maximise alone");
        assert_eq!(
            hinted.features(),
            Some(all),
            "the hint still names maximise"
        );
        assert!(hinted.recalc(
            Features {
                minimize: false,
                ..no_max
            },
            Type::Normal
        ));
        assert_eq!(
            hinted.features(),
            Some(Features {
                minimize: false,
                ..no_max
            }),
            "and now it does not"
        );
        // the property takes a list once
        let mut h = AllowedHint::new(true);
        assert!(h.write(vec![1, 2]).is_some());
        assert_eq!(h.write(vec![1, 2]), None);
        assert_eq!(h.write(vec![1]), Some(vec![1]));
    }
}
